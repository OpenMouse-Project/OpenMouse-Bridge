use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::{
    applications::{self, ApplicationInfo},
    config::{self, ApplicationProfile, BridgeConfig, GameConfig, LocalApplication},
    devices::{self, DeviceStore, KnownDevice},
    drivers::{self, NativeStatus},
    games::GameDetector,
    macro_library::{self, MacroPayload},
    platform,
};

fn normalized_name(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_registered_game(application: &ApplicationInfo, games: &[GameConfig]) -> bool {
    let application_name = normalized_name(&application.name);
    let executable = application.executable.to_ascii_lowercase();
    let executable_stem = executable.strip_suffix(".exe").unwrap_or(&executable);
    games.iter().any(|game| {
        normalized_name(&game.name) == application_name
            || normalized_name(&game.name) == normalized_name(executable_stem)
            || game
                .executables
                .iter()
                .any(|registered| registered.eq_ignore_ascii_case(&application.executable))
    })
}

/// The running applications that are registered games. Profile matching only
/// looks at these; the unfiltered list feeds the game-request picker.
#[cfg(test)]
fn registered_applications(
    running: &[ApplicationInfo],
    games: &[GameConfig],
) -> Vec<ApplicationInfo> {
    running
        .iter()
        .filter(|application| is_registered_game(application, games))
        .cloned()
        .collect()
}

fn profile_applications(
    running: &[ApplicationInfo],
    games: &[GameConfig],
    local_applications: &[LocalApplication],
) -> Vec<ApplicationInfo> {
    running
        .iter()
        .filter(|application| {
            is_registered_game(application, games)
                || local_applications.iter().any(|target| {
                    crate::games::matches_target(
                        &target.path,
                        &target.executable,
                        &application.path,
                        &application.executable,
                    )
                })
        })
        .cloned()
        .collect()
}

/// Drops cached icons for applications that are no longer running, so the
/// cache stays the size of the running list instead of every app ever seen.
/// Icons of saved local applications stay, since they are served whether or
/// not the application is running.
fn prune_application_icons(
    icons: &mut HashMap<String, Option<Vec<u8>>>,
    running: &[ApplicationInfo],
    local_applications: &[LocalApplication],
) {
    icons.retain(|icon_id, _| {
        running
            .iter()
            .any(|application| &application.icon_id == icon_id)
            || local_applications
                .iter()
                .any(|target| &applications::icon_id(&target.path) == icon_id)
    });
}

/// How often Bridge reads mouse batteries itself, so low-battery alerts work
/// without the control panel open. Each read spawns the native-hid helper.
const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How often the HID bus is listed to see which mice are plugged in. One scan
/// is about 5 ms and opens no device, so this costs well under 0.1% of a core.
/// How long one battery poll may run before it is abandoned. A poll covers
/// every remembered mouse at up to the helper's own timeout each, so this is
/// well past any healthy poll.
const BATTERY_POLL_TIMEOUT: Duration = BATTERY_POLL_INTERVAL;
const DEVICE_SCAN_INTERVAL: Duration = Duration::from_secs(5);

/// How often an asleep mouse is read again, so it shows as connected soon
/// after it wakes: its receiver stays plugged in, so the bus scan cannot tell.
const ASLEEP_RECHECK: Duration = Duration::from_secs(60);

/// A reading this old is shown as stale: more than two missed polls.
const BATTERY_STALE_AFTER: Duration = Duration::from_secs(12 * 60);

/// A reading this old belongs to a mouse that is gone, not just asleep: it is
/// dropped from the list instead of lingering as a ghost device.
const BATTERY_EVICT_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// Battery readings held at once. Far above any real desk of mice; the oldest
/// goes when a new device would pass it, so `PUT /v1/battery` with made-up
/// ids cannot grow memory without bound.
const MAX_BATTERY_ENTRIES: usize = 64;

/// The longest device id, name or switch mode a control panel may report.
const MAX_BATTERY_TEXT_BYTES: usize = 256;

/// How many samples of each device's percent history are kept for the tray
/// tooltip's time-remaining estimate.
const BATTERY_HISTORY_SAMPLES: usize = 48;

/// Percent samples older than this no longer count toward a trend, so a
/// mouse's days-old readings never poison the estimate.
const BATTERY_TREND_WINDOW: Duration = Duration::from_secs(6 * 60 * 60);

/// A trend needs at least this much history before an estimate is worth
/// showing: two samples 5 minutes apart are mostly quantization noise.
const BATTERY_MIN_TREND_SPAN: Duration = Duration::from_secs(30 * 60);

/// The smallest drift (percent per minute) that counts as a trend, about 1%
/// per 3 hours - the pace a mouse battery actually moves at.
const BATTERY_TREND_EPSILON: f64 = 0.005;

/// Estimates beyond this are noise for a mouse battery, not a plan.
const BATTERY_MAX_ESTIMATE_MINUTES: u32 = 48 * 60;

/// Drops battery entries that can no longer describe a live mouse: anything
/// past `BATTERY_EVICT_AFTER`, and anything outside the saved profiles that
/// has also gone stale (a renamed or removed device, or an id a client pushed
/// once and never again).
fn prune_batteries(battery: &mut HashMap<String, BatteryState>, known: &[(String, String)]) {
    battery.retain(|device_id, entry| {
        let age = entry.updated_at.elapsed();
        age < BATTERY_EVICT_AFTER
            && (age < BATTERY_STALE_AFTER
                || known.iter().any(|(id, name)| {
                    id == device_id || is_former_shark_name(name, &entry.device_name)
                }))
    });
}

/// The distinct devices named by the saved profiles, as `(id, name)`.
fn profile_devices(config: &BridgeConfig) -> Vec<(String, String)> {
    let mut devices: Vec<(String, String)> = Vec::new();
    for profile in config.default_profile.iter().chain(&config.profiles) {
        if !devices.iter().any(|(id, _)| id == &profile.device.id) {
            devices.push((profile.device.id.clone(), profile.device.name.clone()));
        }
    }
    devices
}

/// The profile that applies right now: one for the application in front, else
/// one for a game that is still running, so alt-tabbing out of a game keeps
/// its profile until the game closes, else the configured default profile.
/// Shared by the snapshot and the monitor.
#[cfg(test)]
fn active_profile_for(
    config: &BridgeConfig,
    applications: &[ApplicationInfo],
    active_games: &[String],
) -> Option<ApplicationProfile> {
    resolve_profile(config, applications, active_games, &[])
}

#[cfg(test)]
fn resolve_profile(
    config: &BridgeConfig,
    applications: &[ApplicationInfo],
    active_games: &[String],
    processes: &[crate::games::RunningProcess],
) -> Option<ApplicationProfile> {
    resolve_profile_retaining(config, applications, active_games, processes, None)
}

fn resolve_profile_retaining(
    config: &BridgeConfig,
    applications: &[ApplicationInfo],
    active_games: &[String],
    processes: &[crate::games::RunningProcess],
    current: Option<&ApplicationProfile>,
) -> Option<ApplicationProfile> {
    // The catalog plus the user's custom games, so a custom game's profile activates too.
    let tracked_games = config.tracked_games();
    let eligible = |profile: &&ApplicationProfile| {
        if !profile.enabled {
            return false;
        }
        if let Some(id) = &profile.application.local_id {
            return config
                .local_applications
                .iter()
                .find(|target| &target.id == id)
                .is_some_and(|target| {
                    if target.path.is_empty() {
                        return false;
                    }
                    match target.effective_activation() {
                        config::LocalApplicationActivation::Running => {
                            processes.iter().any(|process| {
                                crate::games::matches_target(
                                    &target.path,
                                    &target.executable,
                                    &process.path,
                                    &process.executable,
                                )
                            })
                        }
                        config::LocalApplicationActivation::Focused => {
                            applications.iter().any(|application| {
                                application.foreground
                                    && crate::games::matches_target(
                                        &target.path,
                                        &target.executable,
                                        &application.path,
                                        &application.executable,
                                    )
                            })
                        }
                    }
                });
        }
        let application = &profile.application;
        let focused = applications.iter().any(|running| {
            running.foreground
                && if !application.path.is_empty() {
                    crate::games::matches_target(
                        &application.path,
                        &application.executable,
                        &running.path,
                        &running.executable,
                    )
                } else if !application.executable.is_empty() {
                    application
                        .executable
                        .eq_ignore_ascii_case(&running.executable)
                } else {
                    !application.name.is_empty()
                        && application.name.eq_ignore_ascii_case(&running.name)
                }
        });
        if application.activation == Some(config::LocalApplicationActivation::Focused) {
            return focused
                || applications.iter().any(|running| {
                    running.foreground
                        && tracked_games.iter().any(|game| {
                            profile_matches_game(profile, game)
                                && game.executables.iter().any(|executable| {
                                    executable.eq_ignore_ascii_case(&running.executable)
                                })
                        })
                });
        }
        focused
            || tracked_games.iter().any(|game| {
                active_games.contains(&game.name)
                    && if application.path.is_empty() {
                        profile_matches_game(profile, game)
                    } else {
                        processes.iter().any(|process| {
                            crate::games::matches_target(
                                &application.path,
                                &application.executable,
                                &process.path,
                                &process.executable,
                            ) && game.executables.iter().any(|executable| {
                                executable.eq_ignore_ascii_case(&process.executable)
                            })
                        })
                    }
            })
    };
    let retained = current.and_then(|current| {
        config.profiles.iter().filter(eligible).find(|profile| {
            profile.application_key() == current.application_key()
                && profile.device.id == current.device.id
        })
    });
    retained
        .or_else(|| config.profiles.iter().find(eligible))
        .cloned()
        .or_else(|| {
            config
                .default_profile
                .clone()
                .filter(|profile| profile.enabled)
        })
}

fn profile_matches_game(profile: &ApplicationProfile, game: &GameConfig) -> bool {
    let application = &profile.application;
    if !application.path.is_empty() || application.local_id.is_some() {
        return false;
    }
    (!application.name.is_empty()
        && normalized_name(&application.name) == normalized_name(&game.name))
        || (!application.executable.is_empty()
            && game
                .executables
                .iter()
                .any(|executable| executable.eq_ignore_ascii_case(&application.executable)))
}

/// A stable identity for a profile, used to detect switches.
fn profile_key(profile: &ApplicationProfile) -> String {
    let application = if let Some(id) = &profile.application.local_id {
        id.clone()
    } else if profile.application.path.is_empty() {
        format!("preset:{}", profile.application.name.to_ascii_lowercase())
    } else {
        format!("path:{}", crate::games::path_key(&profile.application.path))
    };
    format!("{}:{}{}", application.len(), application, profile.device.id)
}

const MAX_IMAGE_BYTES: usize = 512 * 1024;

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    crate::remote_image::image_type(bytes).filter(|kind| *kind != "image/gif")
}

fn game_image_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("custom-game-images")
}

fn game_image_file(dir: &Path, name: &str) -> PathBuf {
    // FNV-1a: stable across runs, unlike the standard hasher.
    let hash = name
        .to_ascii_lowercase()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    dir.join(format!("{hash:016x}.img"))
}

fn prune_game_images(dir: &Path, keep: &[&str]) {
    let wanted: HashSet<PathBuf> = keep.iter().map(|name| game_image_file(dir, name)).collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "img") && !wanted.contains(&path) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The profile `key` names as it is in the config now, and whether it is the
/// default profile. A profile keeps its key while its settings are edited, so
/// the copy Bridge applied earlier can be out of date.
fn current_profile<'a>(
    config: &'a BridgeConfig,
    key: &str,
) -> Option<(&'a ApplicationProfile, bool)> {
    // Only an enabled profile is ever the active one, so a disabled copy of the same game is not it.
    config
        .profiles
        .iter()
        .find(|profile| profile.enabled && profile_key(profile) == key)
        .map(|profile| (profile, false))
        .or_else(|| {
            config
                .default_profile
                .as_ref()
                .filter(|profile| profile_key(profile) == key)
                .map(|profile| (profile, true))
        })
}

/// Something worth telling the user about, already worded: a title such as the
/// game's name and a short detail line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub detail: String,
}

/// Receives notices instead of the platform notification, e.g. the desktop
/// app's on-screen overlay.
pub type NoticeListener = Arc<dyn Fn(Notice) + Send + Sync>;

/// How pushing a profile to the mouse over native HID went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApplyOutcome {
    Applied,
    NoDriver,
    Failed,
}

/// The settings a profile sets, e.g. "1600 DPI · 1000 Hz".
fn settings_summary(profile: &ApplicationProfile) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(dpi) = profile.settings.dpi {
        parts.push(format!("{dpi} DPI"));
    }
    if let Some(rate) = profile.settings.polling_rate_hz {
        parts.push(format!("{rate} Hz"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn with_settings(lead: String, profile: &ApplicationProfile) -> String {
    match settings_summary(profile) {
        Some(settings) => format!("{lead} · {settings}"),
        None => lead,
    }
}

/// Words a switch from `previous` to `current`. Returns `None` when nothing
/// the user cares about changed (e.g. default to default).
///
/// When the control panel is connected it applies the profile itself, so a
/// native apply that could not reach the mouse is not worth mentioning then.
fn switch_message(
    previous: Option<&ApplicationProfile>,
    current: Option<&ApplicationProfile>,
    default: Option<&ApplicationProfile>,
    outcome: Option<ApplyOutcome>,
    panel_connected: bool,
) -> Option<Notice> {
    let is_default = |profile: &ApplicationProfile| default == Some(profile);
    let left = previous.filter(|profile| !is_default(profile));
    let mut switch = match current {
        Some(profile) if !is_default(profile) => Notice {
            title: profile.application.name.clone(),
            detail: with_settings("Profile on".into(), profile),
        },
        Some(profile) => Notice {
            title: "Default profile".into(),
            detail: with_settings(format!("{} closed", left?.application.name), profile),
        },
        None => Notice {
            title: format!("{} closed", left?.application.name),
            detail: "Profile off".into(),
        },
    };
    if !panel_connected {
        match outcome {
            Some(ApplyOutcome::Failed) => {
                switch.detail = if current.is_none() {
                    "Couldn't restore original mouse settings - check Bridge status".into()
                } else {
                    "Couldn't reach the mouse - open OpenMouse to apply".into()
                };
            }
            Some(ApplyOutcome::NoDriver) => {
                switch.detail = "Bridge can't drive this mouse - open OpenMouse to apply".into();
            }
            _ => {}
        }
    }
    Some(switch)
}

/// What one native automation pass did, as published to the status snapshot.
enum NativePass {
    /// The pass reached the hardware; `error` replaces the published outcome.
    Ran {
        error: Option<String>,
        pending: usize,
    },
    /// The control panel held the HID session, so nothing was sent and the
    /// previous outcome stays published.
    Deferred { pending: usize },
}

type PanelListener = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct BridgeService {
    inner: Arc<RwLock<BridgeState>>,
    config_path: Arc<PathBuf>,
    macro_library: Arc<std::sync::Mutex<PathBuf>>,
    notice_listener: Arc<std::sync::Mutex<Option<NoticeListener>>>,
    show_panel: Arc<std::sync::Mutex<Option<PanelListener>>>,
    buttons: Arc<crate::buttons::ButtonListener>,
    native_automation: Arc<std::sync::Mutex<crate::drivers::automation::NativeAutomation>>,
    // Set while a battery poll runs, so two never overlap.
    battery_polling: Arc<AtomicBool>,
}

/// Whether Home should offer this version's notes: Bridge has run before
/// (the first-run hint was shown), this version's notes have not been seen,
/// and the built-in changelog has some.
fn whats_new_pending(config: &BridgeConfig) -> bool {
    let version = env!("CARGO_PKG_VERSION");
    config.tray_hint_shown
        && config.whats_new_seen.as_deref() != Some(version)
        && crate::changelog::notes_for(version).is_some()
}

/// A control panel is connected when it holds a HID WebSocket session or
/// handshook within the last few seconds.
fn panel_connected(state: &BridgeState) -> bool {
    crate::hid::client_session_active()
        || state
            .last_client_heartbeat
            .is_some_and(|heartbeat| heartbeat.elapsed() < Duration::from_secs(20))
}

struct BridgeState {
    config: BridgeConfig,
    active_games: Vec<String>,
    processes: Vec<crate::games::RunningProcess>,
    applications: Vec<ApplicationInfo>,
    // Every visible application, registered game or not - what a control
    // panel offers when someone requests a new game or app be added.
    running_applications: Vec<ApplicationInfo>,
    application_icons: HashMap<String, Option<Vec<u8>>>,
    battery: HashMap<String, BatteryState>,
    // Every mouse seen so far, kept in devices.json across restarts.
    known: DeviceStore,
    // The mice on the HID bus at the last scan; `None` until the first scan.
    detected: Option<Vec<drivers::DetectedMouse>>,
    // Remembered mice whose receiver is plugged in but whose last native read
    // went unanswered: asleep, switched off or out of range.
    asleep: HashSet<String>,
    // Active-profile tracking for switch notifications.
    active_profile_key: Option<String>,
    applied_profile: Option<ApplicationProfile>,
    native_automation_error: Option<String>,
    pending_native_restores: usize,
    profile_seeded: bool,
    started_at: Instant,
    last_client_heartbeat: Option<Instant>,
    unnamed_shark_since: Option<Instant>,
    /// Who currently drives the mouse: Bridge in onboard memory mode or the
    /// web panel in live mode. Tracked by the mode monitor.
    device_mode: DeviceMode,
}

/// Who currently drives the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceMode {
    /// Bridge drives the mouse itself: the active profile's stored settings
    /// live in the onboard memory and the battery is read natively.
    Onboard,
    /// The OpenMouse web panel holds the HID session and drives the mouse.
    Live,
}

impl DeviceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Onboard => "onboard",
            Self::Live => "live",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatteryReading {
    pub device_id: String,
    pub device_name: String,
    pub percent: u8,
    #[serde(default)]
    pub charging: bool,
    /// The settings currently in the mouse's onboard memory, when the
    /// reader could see them - native reads report them; a control panel's
    /// `PUT /v1/battery` may not.
    #[serde(default)]
    pub dpi: Option<u32>,
    #[serde(default)]
    pub polling_rate_hz: Option<u32>,
    #[serde(default)]
    pub switch_mode: Option<String>,
    /// The device on the bus the reading came through (`KnownDevice::via`).
    /// Bridge fills it in; a request body cannot set it.
    #[serde(skip)]
    pub via: Option<String>,
    /// Bridge read the mouse itself, rather than a control panel reporting it.
    #[serde(skip)]
    pub native: bool,
}

struct BatteryState {
    last_alert: Option<Instant>,
    device_name: String,
    percent: u8,
    charging: bool,
    dpi: Option<u32>,
    polling_rate_hz: Option<u32>,
    switch_mode: Option<String>,
    updated_at: Instant,
    // Recent (reading time, percent) samples, oldest first, for the tray
    // tooltip's time-remaining estimate.
    history: VecDeque<(Instant, u8)>,
}

/// Estimates the minutes left until the battery is empty (discharging) or
/// full (charging) from the percent history: the level's drift across the
/// samples inside the trend window. `None` while there is no confident
/// trend yet - too little history, or the level is holding still.
fn estimate_minutes_remaining(
    history: &VecDeque<(Instant, u8)>,
    percent: u8,
    charging: bool,
) -> Option<u32> {
    let now = Instant::now();
    let recent = |at: &Instant| now.duration_since(*at) <= BATTERY_TREND_WINDOW;
    let (first_at, first_percent) = history.iter().find(|(at, _)| recent(at))?;
    let (last_at, last_percent) = history.iter().rev().find(|(at, _)| recent(at))?;
    if last_at <= first_at {
        return None;
    }
    let span = last_at.duration_since(*first_at);
    if span < BATTERY_MIN_TREND_SPAN {
        return None;
    }
    let span_minutes = span.as_secs_f64() / 60.0;
    let rate = f64::from(*last_percent as i16 - *first_percent as i16) / span_minutes;
    let raw_minutes = if charging {
        (rate > BATTERY_TREND_EPSILON).then(|| f64::from(100 - percent) / rate)?
    } else {
        (rate < -BATTERY_TREND_EPSILON).then(|| f64::from(percent) / -rate)?
    };
    // Round to 5-minute granularity so the estimate holds still instead of
    // jittering every snapshot.
    let minutes = (raw_minutes / 5.0).round() as u32 * 5;
    (minutes > 0 && minutes <= BATTERY_MAX_ESTIMATE_MINUTES).then_some(minutes)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceBattery {
    pub device_id: String,
    pub device_name: String,
    pub percent: u8,
    pub charging: bool,
    pub stale: bool,
    /// Minutes until the battery is empty (discharging) or full (charging),
    /// from the recent trend; `None` while there is no confident estimate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes_remaining: Option<u32>,
    /// The settings currently in the mouse's onboard memory, from the most
    /// recent native status read; `None` when unreadable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dpi: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polling_rate_hz: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_mode: Option<String>,
}

/// A mouse the control panel currently holds open over native HID, most
/// recently opened first. Unlike the battery list - which accumulates every
/// device that ever reported a charge level - this reflects the live HID
/// session, so the status view can follow device switches (including wired
/// mice that never report battery).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveDevice {
    pub key: String,
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameActivity {
    pub name: String,
    pub active: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeSnapshot {
    pub version: &'static str,
    pub platform: &'static str,
    pub linux_distribution: Option<String>,
    pub uptime_seconds: u64,
    pub active_games: Vec<String>,
    pub games: Vec<GameActivity>,
    pub tracked_game_count: usize,
    pub battery_threshold_percent: u8,
    pub tray_battery_style: String,
    pub hybrid_mode: bool,
    /// Who drives the mouse right now: `"onboard"` (Bridge applies the
    /// stored settings and reads the battery) or `"live"` (the web panel
    /// holds the HID session).
    pub device_mode: String,
    pub autostart_enabled: bool,
    pub automatic_updates: bool,
    pub notification_sound: bool,
    pub notification_volume: u8,
    pub foreground_application: Option<ApplicationInfo>,
    pub active_profile: Option<ApplicationProfile>,
    pub active_profile_is_default: bool,
    pub native_automation_error: Option<String>,
    pub pending_native_restores: usize,
    pub visible_application_count: usize,
    pub profile_count: usize,
    pub client_connected: bool,
    pub active_devices: Vec<ActiveDevice>,
    pub batteries: Vec<DeviceBattery>,
    /// Every mouse Bridge has seen, connected or not, newest first. Unlike
    /// `batteries` this survives restarts and includes mice with no battery
    /// reader.
    pub known_devices: Vec<KnownDeviceStatus>,
    /// Linux: `/dev/hidraw*` nodes of supported USB mice this user cannot
    /// open, because the udev rule is missing. Empty elsewhere.
    pub blocked_hid_devices: Vec<String>,
    /// Bridge was updated and the user has not seen this version's notes yet.
    pub whats_new: bool,
}

/// A remembered mouse as the status view shows it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownDeviceStatus {
    pub id: String,
    pub name: String,
    /// `state` is `Connected`.
    pub connected: bool,
    pub state: KnownDeviceState,
    pub last_seen_seconds_ago: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charging: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dpi: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polling_rate_hz: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub switch_mode: Option<String>,
}

/// Whether a remembered mouse can be reached right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum KnownDeviceState {
    /// Its receiver (or the mouse itself) is plugged in, and it answers or
    /// nothing says otherwise.
    Connected,
    /// Its receiver is plugged in, but the mouse did not answer the last read.
    Asleep,
    /// Neither the mouse nor its receiver is plugged in.
    Disconnected,
}

/// The state of a remembered mouse. A mouse linked to a receiver is there
/// when the receiver is; an older entry without that link falls back to the
/// brand or model name matching something on the bus, other than a receiver
/// a linked mouse already comes through.
fn known_device_state(
    device: &KnownDevice,
    age: u64,
    detected: Option<&[drivers::DetectedMouse]>,
    claimed: &HashSet<&str>,
    asleep: bool,
) -> KnownDeviceState {
    let present = match detected {
        Some(detected) => detected.iter().any(|mouse| match &device.via {
            Some(via) => mouse.device_id == *via,
            None => {
                mouse.device_id == device.id
                    || (!claimed.contains(mouse.device_id.as_str())
                        && is_same_mouse(&device.id, &device.name, mouse))
            }
        }),
        // No scan yet (just started): fall back to how recent the last
        // sighting is.
        None => age < BATTERY_STALE_AFTER.as_secs(),
    };
    if !present {
        KnownDeviceState::Disconnected
    } else if asleep {
        KnownDeviceState::Asleep
    } else {
        KnownDeviceState::Connected
    }
}

/// Whether `device` is the receiver some other remembered mouse comes through.
fn is_receiver_of_another(known: &[KnownDevice], device: &KnownDevice) -> bool {
    known
        .iter()
        .any(|mouse| mouse.id != device.id && mouse.via.as_deref() == Some(device.id.as_str()))
}

/// The one device on the bus a control panel has open, which is where a
/// battery it reports came from. `None` when it has none or several open:
/// then the reading cannot be pinned to a receiver.
fn panel_transport(open: &[(u16, u16)], detected: &[drivers::DetectedMouse]) -> Option<String> {
    // A device the panel has open but the last scan missed could be where the
    // reading came from.
    let all_seen = open.iter().all(|(vendor_id, product_id)| {
        detected
            .iter()
            .any(|mouse| mouse.vendor_id == *vendor_id && mouse.product_id == *product_id)
    });
    if !all_seen {
        return None;
    }
    let mut ids = detected
        .iter()
        .filter(|mouse| open.contains(&(mouse.vendor_id, mouse.product_id)))
        .map(|mouse| mouse.device_id.as_str());
    let first = ids.next()?;
    ids.all(|id| id == first).then(|| first.to_owned())
}

impl BridgeService {
    pub fn new(config: BridgeConfig, config_path: PathBuf) -> Self {
        let known = DeviceStore::load(DeviceStore::path_for(&config_path));
        Self {
            inner: Arc::new(RwLock::new(BridgeState {
                config,
                active_games: Vec::new(),
                processes: Vec::new(),
                applications: Vec::new(),
                running_applications: Vec::new(),
                application_icons: HashMap::new(),
                battery: HashMap::new(),
                known,
                detected: None,
                asleep: HashSet::new(),
                active_profile_key: None,
                applied_profile: None,
                native_automation_error: None,
                pending_native_restores: 0,
                profile_seeded: false,
                started_at: Instant::now(),
                last_client_heartbeat: None,
                unnamed_shark_since: None,
                device_mode: DeviceMode::Onboard,
            })),
            macro_library: Arc::new(std::sync::Mutex::new(
                config_path.with_file_name(macro_library::FILE),
            )),
            config_path: Arc::new(config_path),
            notice_listener: Arc::default(),
            show_panel: Arc::default(),
            buttons: Arc::default(),
            native_automation: Arc::default(),
            battery_polling: Arc::default(),
        }
    }

    pub fn with_macro_library(mut self, path: PathBuf) -> Self {
        self.macro_library = Arc::new(std::sync::Mutex::new(path));
        self
    }

    /// Opens the tray panel. A second Bridge launch calls this over localhost
    /// when it finds the port already taken.
    pub fn on_show_panel(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self
            .show_panel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(listener));
    }

    pub fn request_show_panel(&self) {
        let listener = self
            .show_panel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    pub async fn acknowledge_tray_hint(&self) -> Result<()> {
        if self.inner.read().await.config.tray_hint_shown {
            return Ok(());
        }
        self.update_config(|config| {
            config.tray_hint_shown = true;
            // A first install has nothing new to announce.
            config.whats_new_seen = Some(env!("CARGO_PKG_VERSION").into());
            Ok(())
        })
        .await
    }

    /// Records that the user has seen, or dismissed, this version's notes.
    pub async fn acknowledge_whats_new(&self) -> Result<()> {
        if !whats_new_pending(&self.inner.read().await.config) {
            return Ok(());
        }
        self.update_config(|config| {
            config.whats_new_seen = Some(env!("CARGO_PKG_VERSION").into());
            Ok(())
        })
        .await
    }

    /// Sends profile switches and low-battery alerts to `listener` instead of
    /// showing a platform notification for them.
    pub fn on_notice(&self, listener: impl Fn(Notice) + Send + Sync + 'static) {
        *self
            .notice_listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(listener));
    }

    /// Hands `notice` to the listener, or shows it as a platform notification
    /// when there is none. Showing a notification can block (e.g. an unbundled
    /// macOS binary pops a chooser dialog), so that runs detached: never stall
    /// the caller, and never let a notification failure fail it.
    fn announce(&self, notice: Notice) {
        let listener = self
            .notice_listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match listener {
            Some(listener) => listener(notice),
            None => {
                std::thread::spawn(move || {
                    if let Err(error) = platform::notify(&notice.title, &notice.detail) {
                        tracing::warn!(%error, "Could not show the notification");
                    }
                });
            }
        }
    }

    pub async fn snapshot(&self) -> BridgeSnapshot {
        let state = self.inner.read().await;
        let client_connected = panel_connected(&state);
        let device_mode = state.device_mode;
        let foreground_application = state
            .applications
            .iter()
            .find(|application| application.foreground)
            .cloned();
        let tracked_games = state.config.tracked_games();
        let active_profile = resolve_profile_retaining(
            &state.config,
            &state.applications,
            &state.active_games,
            &state.processes,
            state.applied_profile.as_ref(),
        );
        let active_profile_is_default =
            active_profile.is_some() && active_profile == state.config.default_profile;
        let mut batteries = state
            .battery
            .iter()
            .filter(|(_, entry)| entry.updated_at.elapsed() < BATTERY_EVICT_AFTER)
            .map(|(device_id, entry)| {
                let stale = entry.updated_at.elapsed() >= BATTERY_STALE_AFTER;
                DeviceBattery {
                    device_id: device_id.clone(),
                    device_name: entry.device_name.clone(),
                    percent: entry.percent,
                    charging: entry.charging,
                    minutes_remaining: if stale {
                        None
                    } else {
                        estimate_minutes_remaining(&entry.history, entry.percent, entry.charging)
                    },
                    dpi: entry.dpi,
                    polling_rate_hz: entry.polling_rate_hz,
                    switch_mode: entry.switch_mode.clone(),
                    stale,
                }
            })
            .collect::<Vec<_>>();
        batteries.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        let now = devices::unix_now();
        let claimed: HashSet<&str> = state
            .known
            .devices()
            .iter()
            .filter_map(|device| device.via.as_deref())
            .collect();
        let mut known_devices = state
            .known
            .devices()
            .iter()
            // A receiver another mouse comes through is shown as that mouse.
            .filter(|device| !is_receiver_of_another(state.known.devices(), device))
            .map(|device| {
                let age = now.saturating_sub(device.last_seen);
                let state = known_device_state(
                    device,
                    age,
                    state.detected.as_deref(),
                    &claimed,
                    state.asleep.contains(&device.id),
                );
                KnownDeviceStatus {
                    id: device.id.clone(),
                    name: device.name.clone(),
                    connected: state == KnownDeviceState::Connected,
                    state,
                    last_seen_seconds_ago: age,
                    percent: device.percent,
                    charging: device.charging,
                    dpi: device.dpi,
                    polling_rate_hz: device.polling_rate_hz,
                    switch_mode: device.switch_mode.clone(),
                }
            })
            .collect::<Vec<_>>();
        known_devices.sort_by_key(|device| device.last_seen_seconds_ago);
        let active_devices = crate::hid::active_devices()
            .into_iter()
            .map(|device| ActiveDevice {
                key: device.key,
                name: device.name,
                vendor_id: device.vendor_id,
                product_id: device.product_id,
            })
            .collect::<Vec<_>>();
        BridgeSnapshot {
            version: crate::BRIDGE_VERSION,
            platform: platform::platform_name(),
            linux_distribution: platform::linux_distribution(),
            uptime_seconds: state.started_at.elapsed().as_secs(),
            active_games: state
                .active_games
                .iter()
                .filter_map(|active| {
                    state
                        .config
                        .local_applications
                        .iter()
                        .find(|target| &target.id == active)
                        .map(|target| target.name.clone())
                        .or_else(|| {
                            tracked_games
                                .iter()
                                .find(|game| &game.name == active)
                                .map(|game| game.name.clone())
                        })
                })
                .collect(),
            games: tracked_games
                .iter()
                .map(|game| GameActivity {
                    name: game.name.clone(),
                    active: state.active_games.iter().any(|active| active == &game.name),
                })
                .chain(
                    state
                        .config
                        .local_applications
                        .iter()
                        .filter(|target| target.kind == config::LocalApplicationKind::Game)
                        .map(|target| GameActivity {
                            name: target.name.clone(),
                            active: state.active_games.contains(&target.id),
                        }),
                )
                .collect(),
            tracked_game_count: tracked_games.len()
                + state
                    .config
                    .local_applications
                    .iter()
                    .filter(|target| target.kind == config::LocalApplicationKind::Game)
                    .count(),
            battery_threshold_percent: state.config.battery_threshold_percent,
            tray_battery_style: state.config.tray_battery_style.clone(),
            hybrid_mode: state.config.hybrid_mode,
            device_mode: device_mode.as_str().to_owned(),
            autostart_enabled: platform::autostart_enabled(),
            automatic_updates: state.config.automatic_updates,
            notification_sound: state.config.notification_sound,
            notification_volume: state.config.notification_volume,
            foreground_application,
            active_profile,
            active_profile_is_default,
            native_automation_error: state.native_automation_error.clone(),
            pending_native_restores: state.pending_native_restores,
            visible_application_count: state.applications.len(),
            profile_count: state.config.profiles.len(),
            client_connected,
            active_devices,
            batteries,
            known_devices,
            blocked_hid_devices: crate::hid_access::blocked_devices(),
            whats_new: whats_new_pending(&state.config),
        }
    }

    pub async fn record_client_heartbeat(&self) {
        self.inner.write().await.last_client_heartbeat = Some(Instant::now());
    }

    pub async fn config(&self) -> BridgeConfig {
        self.inner.read().await.config.clone()
    }

    pub async fn applications(&self) -> Vec<ApplicationInfo> {
        self.inner.read().await.applications.clone()
    }

    pub async fn running_applications(&self) -> Vec<ApplicationInfo> {
        self.inner.read().await.running_applications.clone()
    }

    /// Serves a cached icon, extracting a saved local application's icon from
    /// its path the first time it is asked for, even when it is not running.
    pub async fn application_icon(&self, icon_id: &str) -> Option<Vec<u8>> {
        let path = {
            let state = self.inner.read().await;
            if let Some(Some(icon)) = state.application_icons.get(icon_id) {
                return Some(icon.clone());
            }
            state
                .config
                .local_applications
                .iter()
                .find(|target| applications::icon_id(&target.path) == icon_id)?
                .path
                .clone()
        };
        let icon = tokio::task::spawn_blocking(move || applications::application_icon(&path))
            .await
            .ok()
            .flatten();
        // A failed extraction is not cached, so a path that comes back later gets
        // its icon. The saved list may have changed while the icon was read, so it
        // is cached only while a saved application still owns this id.
        if let Some(icon) = &icon {
            let mut state = self.inner.write().await;
            let owned = state
                .config
                .local_applications
                .iter()
                .any(|target| applications::icon_id(&target.path) == icon_id);
            if owned {
                state
                    .application_icons
                    .insert(icon_id.to_owned(), Some(icon.clone()));
            }
        }
        icon
    }

    pub async fn profiles(&self) -> Vec<ApplicationProfile> {
        self.inner.read().await.config.profiles.clone()
    }

    pub async fn games(&self) -> Vec<serde_json::Value> {
        let state = self.inner.read().await;
        let tracked = state.config.tracked_games();
        tracked.iter().map(|game| {
                let custom = !state.config.games.iter().any(|preset| preset.name == game.name);
                serde_json::json!({"name":game.name,"executables":game.executables,"source":if custom { "custom" } else { "preset" }})
            })
            .chain(state.config.local_applications.iter().map(|target| {
                let mut entry = serde_json::json!({"id":target.id,"name":target.name,"executables":[target.executable],"source":"local","path":target.path,"kind":target.kind});
                if let Some(activation) = target.activation { entry["activation"] = serde_json::json!(activation); }
                if let Some(path) = &target.bundle_path { entry["bundlePath"] = path.clone().into(); }
                if let Some(identifier) = &target.bundle_identifier { entry["bundleIdentifier"] = identifier.clone().into(); }
                entry
            })).collect()
    }

    pub async fn custom_games(&self) -> Vec<GameConfig> {
        self.inner.read().await.config.custom_games.clone()
    }

    pub async fn set_custom_games(&self, games: Vec<GameConfig>) -> Result<Vec<GameConfig>> {
        self.update_config(|config| {
            config.custom_games = games;
            Ok(())
        })
        .await?;
        let saved = self.custom_games().await;
        let names: Vec<&str> = saved.iter().map(|game| game.name.as_str()).collect();
        prune_game_images(&game_image_dir(&self.config_path), &names);
        Ok(saved)
    }

    pub async fn custom_game_image(&self, name: &str) -> Option<(Vec<u8>, &'static str)> {
        let bytes = tokio::fs::read(game_image_file(&game_image_dir(&self.config_path), name))
            .await
            .ok()?;
        let kind = image_type(&bytes)?;
        Some((bytes, kind))
    }

    pub async fn set_custom_game_image(&self, name: &str, image: &[u8]) -> Result<()> {
        let known = self
            .inner
            .read()
            .await
            .config
            .custom_games
            .iter()
            .any(|game| game.name.eq_ignore_ascii_case(name));
        anyhow::ensure!(known, "{name} is not a custom game");
        anyhow::ensure!(
            image_type(image).is_some(),
            "the image must be a PNG, JPEG or WebP of at most {MAX_IMAGE_BYTES} bytes"
        );
        let dir = game_image_dir(&self.config_path);
        tokio::fs::create_dir_all(&dir)
            .await
            .context("could not create the image folder")?;
        tokio::fs::write(game_image_file(&dir, name), image)
            .await
            .context("could not save the image")
    }

    pub async fn local_applications(&self) -> Vec<config::LocalApplication> {
        self.inner.read().await.config.local_applications.clone()
    }

    pub async fn default_profile(&self) -> Option<ApplicationProfile> {
        self.inner.read().await.config.default_profile.clone()
    }

    async fn update_config(
        &self,
        update: impl FnOnce(&mut BridgeConfig) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.inner.write().await;
        let mut next = state.config.clone();
        update(&mut next)?;
        next = next.normalized();
        for profile in next
            .profiles
            .iter_mut()
            .chain(next.default_profile.iter_mut())
        {
            crate::local_targets::canonicalize_profile(profile, &next.local_applications)?;
        }
        config::save(&self.config_path, &next)?;
        state.config = next;
        Ok(())
    }

    pub async fn replace_local_applications(
        &self,
        applications: Vec<config::LocalApplication>,
    ) -> Result<Vec<config::LocalApplication>> {
        let mut canonical = Vec::new();
        self.update_config(|config| {
            let applications = crate::local_targets::canonicalize_against(
                &applications,
                &config.local_applications,
            )?;
            canonical = applications.clone();
            config.profiles.retain(|profile| {
                profile
                    .application
                    .local_id
                    .as_ref()
                    .is_none_or(|id| applications.iter().any(|target| &target.id == id))
            });
            if config
                .default_profile
                .as_ref()
                .and_then(|profile| profile.application.local_id.as_ref())
                .is_some_and(|id| !applications.iter().any(|target| &target.id == id))
            {
                config.default_profile = None;
            }
            config.local_applications = applications;
            Ok(())
        })
        .await?;
        // A removed application's icon is not served any more.
        let mut guard = self.inner.write().await;
        let state = &mut *guard;
        prune_application_icons(
            &mut state.application_icons,
            &state.running_applications,
            &state.config.local_applications,
        );
        Ok(canonical)
    }

    pub async fn replace_profiles(&self, mut profiles: Vec<ApplicationProfile>) -> Result<()> {
        self.update_config(move |config| {
            for profile in &mut profiles {
                crate::local_targets::canonicalize_profile(profile, &config.local_applications)?;
            }
            config.profiles = profiles;
            Ok(())
        })
        .await
    }

    pub async fn set_default_profile(&self, mut profile: ApplicationProfile) -> Result<()> {
        self.update_config(move |config| {
            crate::local_targets::canonicalize_profile(&mut profile, &config.local_applications)?;
            config.default_profile = Some(profile);
            Ok(())
        })
        .await
    }

    fn macro_library(&self) -> std::sync::MutexGuard<'_, PathBuf> {
        self.macro_library
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn macros(&self) -> Result<macro_library::SharedList> {
        macro_library::list(&self.macro_library())
    }

    pub fn put_macro(&self, uid: &str, payload: &MacroPayload) -> Result<macro_library::Entry> {
        macro_library::put(&self.macro_library(), uid, payload)
    }

    pub fn remove_macro(&self, uid: &str) -> Result<()> {
        macro_library::remove(&self.macro_library(), uid)
    }

    /// Turns launch-at-login on the first time a release build runs; after
    /// that the user's choice stands. Debug builds never register themselves.
    pub async fn enable_autostart_once(&self) -> Result<()> {
        // A development build would point the login entry at target/.
        if cfg!(debug_assertions) {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        match platform::linux::repair_autostart() {
            Ok(true) => tracing::info!("pointed the login entry at this Bridge"),
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not check the login entry"),
        }
        if self.inner.read().await.config.autostart_configured {
            return Ok(());
        }
        platform::set_autostart(true)?;
        self.update_config(|config| {
            config.autostart_configured = true;
            Ok(())
        })
        .await
    }

    pub async fn set_battery_threshold(&self, percent: u8) -> Result<()> {
        self.update_config(|config| {
            config.battery_threshold_percent = percent;
            Ok(())
        })
        .await
    }

    pub async fn set_tray_battery_style(&self, style: &str) -> Result<()> {
        let config = {
            let mut state = self.inner.write().await;
            state.config.tray_battery_style = style.to_owned();
            state.config = state.config.clone().normalized();
            state.config.clone()
        };
        config::save(&self.config_path, &config)
    }

    pub async fn set_hybrid_mode(&self, enabled: bool) -> Result<()> {
        let config = {
            let mut state = self.inner.write().await;
            state.config.hybrid_mode = enabled;
            state.config.clone()
        };
        config::save(&self.config_path, &config)
    }

    pub async fn set_automatic_updates(&self, enabled: bool) -> Result<()> {
        self.update_config(|config| {
            config.automatic_updates = enabled;
            Ok(())
        })
        .await
    }

    pub async fn set_notification_sound(&self, enabled: bool) -> Result<()> {
        self.update_config(|config| {
            config.notification_sound = enabled;
            Ok(())
        })
        .await
    }

    pub async fn set_notification_volume(&self, percent: u8) -> Result<()> {
        self.update_config(|config| {
            config.notification_volume = percent;
            Ok(())
        })
        .await
    }

    /// Forgets a lingering battery entry so a dead device leaves the list.
    /// Returns whether an entry was removed.
    pub async fn forget_battery(&self, device_id: &str) -> bool {
        let mut state = self.inner.write().await;
        let live = state.battery.remove(device_id).is_some();
        let remembered = state.known.forget(device_id);
        if remembered {
            save_known(&mut state.known);
        }
        live || remembered
    }

    /// Records a battery a control panel reported (`PUT /v1/battery`), linked
    /// to the receiver the panel has open when that is a single device.
    pub async fn record_panel_battery(&self, mut reading: BatteryReading) -> Result<bool> {
        // A client names the device: keep what it can make Bridge hold small.
        if reading.device_id.trim().is_empty()
            || reading.device_id.len() > MAX_BATTERY_TEXT_BYTES
            || reading.device_name.len() > MAX_BATTERY_TEXT_BYTES
            || reading
                .switch_mode
                .as_ref()
                .is_some_and(|mode| mode.len() > MAX_BATTERY_TEXT_BYTES)
        {
            return Err(crate::local_targets::InvalidInput(format!(
                "deviceId must be set, and deviceId, deviceName and switchMode at most {MAX_BATTERY_TEXT_BYTES} bytes"
            ))
            .into());
        }
        let open: Vec<(u16, u16)> = crate::hid::active_devices()
            .iter()
            .map(|device| (device.vendor_id, device.product_id))
            .collect();
        reading.via = self
            .inner
            .read()
            .await
            .detected
            .as_deref()
            .and_then(|detected| panel_transport(&open, detected));
        reading.native = false;
        self.record_battery(reading).await
    }

    pub async fn record_battery(&self, reading: BatteryReading) -> Result<bool> {
        let percent = reading.percent.min(100);
        let mut reading = reading;
        reading.percent = percent;
        let alert = {
            let mut state = self.inner.write().await;
            let on_receiver = !is_bluetooth(&reading.device_id);
            let identified = on_receiver && !reading.native && reading.device_name == SHARK_R1;
            let mut sure = sure_sharks(state.known.devices(), &state.config);
            if identified || (on_receiver && is_sure_shark(&reading.device_name)) {
                sure.insert(reading.device_name.clone());
            }
            let unnamed =
                !reading.native && reading.device_name == UNIDENTIFIED_SHARK && !sure.is_empty();
            let name = if unnamed {
                let since = *state.unnamed_shark_since.get_or_insert_with(Instant::now);
                if since.elapsed() < SHARK_NAME_WAIT {
                    return Ok(false);
                }
                None
            } else if !on_receiver {
                None
            } else {
                if is_receiver_shark(&reading.device_name) {
                    state.unnamed_shark_since = None;
                }
                identified_shark(
                    state.known.devices(),
                    &sure,
                    &reading.device_name,
                    reading.native,
                )
            };
            if let Some(name) = name {
                reading.device_id = canonical_battery_identity(&reading.device_id, &name);
                reading.device_name = name;
            }
            let renamed = on_receiver
                && merge_former_sharks(&mut state, &sure, &reading.device_id, &reading.device_name);
            let threshold = state.config.battery_threshold_percent;
            let cooldown = Duration::from_secs(state.config.alert_cooldown_minutes * 60);
            let previous = state.battery.get(&reading.device_id);
            let previous_alert = previous.and_then(|entry| entry.last_alert);
            let should_alert = !reading.charging
                && reading.percent <= threshold
                && previous_alert.is_none_or(|last| last.elapsed() >= cooldown);
            let mut history = previous
                .map(|entry| entry.history.clone())
                .unwrap_or_default();
            history.push_back((Instant::now(), reading.percent));
            while history.len() > BATTERY_HISTORY_SAMPLES {
                history.pop_front();
            }
            // A control panel's `PUT /v1/battery` reports the charge level
            // only; keep the settings a previous native status read saw
            // instead of blanking them until the next native poll.
            let (previous_dpi, previous_rate, previous_mode) = previous
                .map(|entry| (entry.dpi, entry.polling_rate_hz, entry.switch_mode.clone()))
                .unwrap_or((None, None, None));
            if !state.battery.contains_key(&reading.device_id) {
                while state.battery.len() >= MAX_BATTERY_ENTRIES {
                    let Some(oldest) = state
                        .battery
                        .iter()
                        .min_by_key(|(_, entry)| entry.updated_at)
                        .map(|(id, _)| id.clone())
                    else {
                        break;
                    };
                    state.battery.remove(&oldest);
                }
            }
            state.battery.insert(
                reading.device_id.clone(),
                BatteryState {
                    last_alert: if should_alert {
                        Some(Instant::now())
                    } else {
                        previous_alert
                    },
                    device_name: reading.device_name.clone(),
                    percent: reading.percent,
                    charging: reading.charging,
                    dpi: reading.dpi.or(previous_dpi),
                    polling_rate_hz: reading.polling_rate_hz.or(previous_rate),
                    switch_mode: reading.switch_mode.or(previous_mode),
                    updated_at: Instant::now(),
                    history,
                },
            );
            let entry = &state.battery[&reading.device_id];
            let update = KnownDevice {
                id: reading.device_id.clone(),
                name: reading.device_name.clone(),
                last_seen: devices::unix_now(),
                percent: Some(entry.percent),
                charging: Some(entry.charging),
                dpi: entry.dpi,
                polling_rate_hz: entry.polling_rate_hz,
                switch_mode: entry.switch_mode.clone(),
                via: reading.via.clone(),
                native: reading.native,
                identified,
            };
            state.asleep.remove(&reading.device_id);
            // The receiver it came through is not a mouse of its own.
            // Only a row the scan added: a device that was ever read has a
            // reading of its own and is not just this mouse's receiver.
            let forgot_receiver = reading
                .via
                .as_ref()
                .filter(|via| **via != reading.device_id)
                .filter(|via| {
                    state
                        .known
                        .devices()
                        .iter()
                        .any(|device| device.id == **via && device.percent.is_none())
                })
                .is_some_and(|via| state.known.forget(via));
            // A reading names the mouse: drop a scan-shaped entry for it.
            let duplicates: Vec<String> = state
                .known
                .devices()
                .iter()
                .filter(|device| device.id != update.id && names_match(&device.name, &update.name))
                .map(|device| device.id.clone())
                .collect();
            for id in duplicates {
                state.known.forget(&id);
            }
            remember_known(&mut state.known, update);
            if forgot_receiver || renamed {
                save_known(&mut state.known);
            }
            should_alert
        };
        if alert {
            self.announce(Notice {
                title: "Mouse battery is low".into(),
                detail: format!(
                    "{} has {}% battery remaining",
                    reading.device_name, reading.percent
                ),
            });
        }
        Ok(alert)
    }

    /// Records a native read of a mouse that reports its settings but no
    /// battery: its row shows them and it counts as awake. The battery list,
    /// and so the tray and the low-battery alert, stay as they were.
    pub async fn record_native_settings(&self, mut update: KnownDevice) {
        let mut state = self.inner.write().await;
        let sure = sure_sharks(state.known.devices(), &state.config);
        let name = identified_shark(state.known.devices(), &sure, &update.name, true)
            .filter(|_| !is_bluetooth(&update.id));
        if let Some(name) = name {
            update.id = canonical_battery_identity(&update.id, &name);
            update.name = name;
        }
        let renamed = !is_bluetooth(&update.id)
            && merge_former_sharks(&mut state, &sure, &update.id, &update.name);
        state.asleep.remove(&update.id);
        remember_known(&mut state.known, update);
        if renamed {
            save_known(&mut state.known);
        }
    }

    /// Reads the battery of every mouse in the saved profiles on an interval
    /// and records it like a reading from the control panel, which raises the
    /// low-battery notification. Polling pauses while the control panel holds
    /// a HID session, so Bridge never talks to a mouse mid-session.
    pub fn start_battery_monitor(&self) {
        // The resume watch used to start with the first panel session, so a
        // Bridge nobody had opened the panel on never noticed it had slept.
        crate::hid::start_resume_watch();
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(BATTERY_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                poll_batteries(service.clone()).await;
            }
        });
        self.start_device_scanner();
    }

    /// Lists the HID bus every few seconds to keep the connected state of the
    /// remembered mice current, and reads a battery right away when a mouse
    /// appears instead of waiting for the next poll.
    fn start_device_scanner(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(DEVICE_SCAN_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut previous: Option<HashSet<String>> = None;
            let mut last_recheck = Instant::now();
            let mut resume_seen = crate::hid::resume_generation();
            loop {
                interval.tick().await;
                // After a suspend the mice re-enumerate and their readings
                // are stale, so read again instead of waiting for the timer.
                let resume_generation = crate::hid::resume_generation();
                let resumed = resume_generation != resume_seen;
                let detected = tokio::task::spawn_blocking(drivers::detect_mice)
                    .await
                    .unwrap_or_default();
                let ids: HashSet<String> = detected
                    .iter()
                    .map(|mouse| mouse.device_id.clone())
                    .collect();
                let (recheck, have_reading) = {
                    let mut state = service.inner.write().await;
                    remember_detected(&mut state.known, &detected);
                    // A mouse whose receiver left is disconnected, not asleep.
                    let BridgeState { known, asleep, .. } = &mut *state;
                    asleep.retain(|id| {
                        known.devices().iter().any(|device| {
                            device.id == *id
                                && device.via.as_ref().is_none_or(|via| ids.contains(via))
                        })
                    });
                    state.detected = Some(detected);
                    (
                        !state.asleep.is_empty() && last_recheck.elapsed() >= ASLEEP_RECHECK,
                        !state.battery.is_empty(),
                    )
                };
                // A read started now would be dropped by the running poll's
                // guard, so judge this scan after that poll ends: `previous`
                // stays put and the first scan sees the startup poll's result.
                if service.battery_polling.load(Ordering::Acquire) {
                    continue;
                }
                if scan_wants_read(previous.as_ref(), &ids, have_reading) || recheck || resumed {
                    resume_seen = resume_generation;
                    last_recheck = Instant::now();
                    tokio::spawn(poll_batteries(service.clone()));
                }
                previous = Some(ids);
            }
        });
    }

    /// Watches the connection state and flips between the two halves of
    /// hybrid mode: while the OpenMouse web panel is disconnected, Bridge
    /// drives the mouse in onboard memory mode (stored settings applied,
    /// battery read natively); the moment the panel connects it takes the
    /// mouse over live, and when it leaves, Bridge restores the stored
    /// settings and reads the battery right away.
    pub fn start_mode_monitor(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let mode = {
                    let state = service.inner.read().await;
                    if panel_connected(&state) {
                        DeviceMode::Live
                    } else {
                        DeviceMode::Onboard
                    }
                };
                let previous = {
                    let mut state = service.inner.write().await;
                    let previous = state.device_mode;
                    state.device_mode = mode;
                    previous
                };
                if previous == mode {
                    continue;
                }
                match mode {
                    DeviceMode::Live => {
                        tracing::info!("the web panel connected - it drives the mouse live now");
                    }
                    DeviceMode::Onboard => {
                        tracing::info!("the web panel disconnected - resuming onboard memory mode");
                        let hybrid = {
                            let mut state = service.inner.write().await;
                            state.unnamed_shark_since = None;
                            state.config.hybrid_mode
                        };
                        if !hybrid {
                            continue;
                        }
                        resume_onboard(&service).await;
                    }
                }
            }
        });
    }

    async fn reconcile_native_with(
        &self,
        operation: impl FnOnce(Option<ApplicationProfile>) -> NativePass + Send + 'static,
    ) -> Option<ApplyOutcome> {
        let mut state = self.inner.clone().write_owned().await;
        let selected = resolve_profile_retaining(
            &state.config,
            &state.applications,
            &state.active_games,
            &state.processes,
            state.applied_profile.as_ref(),
        );
        if selected.is_some() && selected != state.applied_profile {
            return None;
        }
        let desired = selected;
        let result = tokio::task::spawn_blocking(move || {
            let has_profile = desired.is_some();
            let (error, pending) = match operation(desired) {
                NativePass::Ran { error, pending } => (error, pending),
                NativePass::Deferred { pending } => {
                    // Nothing reached the mouse, so the last real outcome
                    // still stands.
                    state.pending_native_restores = pending;
                    return None;
                }
            };
            let outcome = match &error {
                Some(message) if crate::drivers::without_no_driver_errors(message).is_none() => {
                    Some(ApplyOutcome::NoDriver)
                }
                Some(_) => Some(ApplyOutcome::Failed),
                None if has_profile => Some(ApplyOutcome::Applied),
                None => None,
            };
            state.native_automation_error = error;
            state.pending_native_restores = pending;
            outcome
        })
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(%error, "Native automation worker failed without publishing a stale completion");
                Some(ApplyOutcome::Failed)
            }
        }
    }

    async fn reconcile_native(&self) -> Option<ApplyOutcome> {
        let automation = self.native_automation.clone();
        self.reconcile_native_with(move |desired| {
            let mut automation = automation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let result = crate::drivers::reconcile_automatic(&mut automation, desired.as_ref());
            let pending = automation.pending_restores_for(desired.as_ref());
            match result {
                Ok(crate::drivers::Reconciled::Deferred) => NativePass::Deferred { pending },
                Ok(crate::drivers::Reconciled::Done) => NativePass::Ran {
                    error: None,
                    pending,
                },
                Err(error) => NativePass::Ran {
                    error: Some(format!("{error:#}")),
                    pending,
                },
            }
        })
        .await
    }

    pub fn start_game_monitor(&self, extract_icons: Arc<AtomicBool>) {
        let service = self.clone();
        tokio::spawn(async move {
            let mut detector = GameDetector::default();
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let (games, local_applications) = {
                    let state = service.inner.read().await;
                    (
                        state.config.tracked_games(),
                        state.config.local_applications.clone(),
                    )
                };
                let mut active = detector.detect(&games);
                let processes = detector.running_processes();
                active.extend(crate::games::matches_local_games(
                    &local_applications,
                    &processes,
                ));
                let running = applications::visible_applications();
                let applications = profile_applications(&running, &games, &local_applications);
                // Icon extraction can be disabled by callers that never serve
                // the application's icon endpoint.
                let icons = if extract_icons.load(Ordering::Acquire) {
                    let missing_icons = {
                        let state = service.inner.read().await;
                        running
                            .iter()
                            .filter(|application| {
                                !state.application_icons.contains_key(&application.icon_id)
                            })
                            .map(|application| {
                                (application.icon_id.clone(), application.path.clone())
                            })
                            .collect::<Vec<_>>()
                    };
                    missing_icons
                        .into_iter()
                        .map(|(icon_id, path)| (icon_id, applications::application_icon(&path)))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                let mut state = service.inner.write().await;
                state.active_games = active;
                state.processes = processes;
                state.applications = applications;
                state.application_icons.extend(icons);
                let inner = &mut *state;
                prune_application_icons(
                    &mut inner.application_icons,
                    &running,
                    &inner.config.local_applications,
                );
                state.running_applications = running;

                // Detect a debounced active-profile switch, push the new
                // profile's DPI/polling rate to the mouse over native HID
                // when Bridge has a driver for it, and announce the switch
                // once the new profile has stayed active long enough.
                let current = resolve_profile_retaining(
                    &state.config,
                    &state.applications,
                    &state.active_games,
                    &state.processes,
                    state.applied_profile.as_ref(),
                );
                let current_key = current.as_ref().map(profile_key);
                // (new profile, the one it replaces, whether to announce it)
                let mut switch: Option<(
                    Option<ApplicationProfile>,
                    Option<ApplicationProfile>,
                    bool,
                )> = None;
                if !state.profile_seeded {
                    // Adopt the initial profile silently so startup is quiet,
                    // but still push it to the mouse - Bridge should reflect
                    // the right settings from a cold start, not only switches.
                    state.active_profile_key = current_key;
                    state.applied_profile = current.clone();
                    state.profile_seeded = true;
                    switch = Some((current, None, false));
                } else if current_key != state.active_profile_key
                    || current != state.applied_profile
                {
                    state.active_profile_key = current_key;
                    let previous = std::mem::replace(&mut state.applied_profile, current.clone());
                    switch = Some((current, previous, true));
                }
                let default = state.config.default_profile.clone();
                // Read from the config each time: editing the active profile's
                // keys does not change its key, so the applied copy goes stale.
                let desired_buttons = state
                    .active_profile_key
                    .as_deref()
                    .and_then(|key| current_profile(&state.config, key))
                    .and_then(|(profile, is_default)| {
                        crate::buttons::Assignments::from_profile(profile, is_default)
                    });
                drop(state);
                let panel_connected = crate::hid::client_session_active();
                service.buttons.update(desired_buttons);
                crate::buttons::triggers::update(default.as_ref());
                let outcome = service.reconcile_native().await;
                if let Some((current, previous, true)) = switch
                    && let Some(message) = switch_message(
                        previous.as_ref(),
                        current.as_ref(),
                        default.as_ref(),
                        outcome,
                        panel_connected,
                    )
                {
                    service.announce(message);
                }
            }
        });
    }
}

/// One battery-polling pass: covers every device named by the saved profiles
/// plus every mouse Bridge discovered on the HID bus whose brand no profile
/// already names, reads each mouse's battery natively (skipped while the web
/// panel holds the session - it reports the battery itself over
/// `PUT /v1/battery`) and records it. Used by the five-minute monitor and by
/// onboard-mode handovers.
/// Writes devices.json; a failure is logged and never stops Bridge.
fn save_known(known: &mut DeviceStore) {
    if let Err(error) = known.save() {
        tracing::warn!(%error, "could not save the remembered mice");
    }
}

fn remember_known(known: &mut DeviceStore, update: KnownDevice) {
    if known.remember(update) {
        save_known(known);
    }
}

/// The brand half of a `<brand>:<rest>` device id.
fn brand_of(id: &str) -> &str {
    id.split(':').next().unwrap_or_default()
}

/// Words that say nothing about which mouse it is.
const NAME_NOISE: &[&str] = &[
    "mouse",
    "wireless",
    "wired",
    "gaming",
    "usb",
    "receiver",
    "dongle",
    "ghz",
    "bluetooth",
    "hid",
    "device",
    "2",
    "4g",
    "24g",
];

fn name_words(name: &str) -> Vec<String> {
    name.split(|character: char| !character.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|word| !word.is_empty() && !NAME_NOISE.contains(&word.as_str()))
        .collect()
}

/// Whether two display names are the same mouse: the shorter one's meaningful
/// words, at least two of them, all appear in the longer. The bus scan reports
/// "R5 Ultra Mouse 2.4G" where the control panel says "Attack Shark R5 Ultra".
fn names_match(a: &str, b: &str) -> bool {
    let (a, b) = (name_words(a), name_words(b));
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    short.len() >= 2 && short.iter().all(|word| long.contains(word))
}

const UNIDENTIFIED_SHARK: &str = "Attack Shark mouse (2.4 GHz receiver)";
const SHARK_R1: &str = "Attack Shark R1";
const SHARK_NAME_WAIT: Duration = Duration::from_secs(2 * 60);

fn is_sure_shark(name: &str) -> bool {
    matches!(name, "Attack Shark X3" | "Attack Shark X6")
}

fn is_receiver_shark(name: &str) -> bool {
    name == UNIDENTIFIED_SHARK || name == SHARK_R1 || is_sure_shark(name)
}

fn is_bluetooth(device_id: &str) -> bool {
    device_id.split(':').next() == Some(drivers::BLUETOOTH_BRAND)
}

fn is_former_shark_name(old: &str, new: &str) -> bool {
    old != new
        && (new == SHARK_R1 || is_sure_shark(new))
        && (old == UNIDENTIFIED_SHARK || old == SHARK_R1)
}

fn sure_sharks(known: &[KnownDevice], config: &BridgeConfig) -> BTreeSet<String> {
    let known = known
        .iter()
        .filter(|device| {
            is_sure_shark(&device.name) || (device.identified && device.name == SHARK_R1)
        })
        .map(|device| device.name.clone());
    let profiled = profile_devices(config)
        .into_iter()
        .map(|(_, name)| name)
        .filter(|name| is_sure_shark(name));
    known.chain(profiled).collect()
}

fn known_setting(value: Option<u32>) -> Option<u32> {
    value.filter(|value| *value > 0)
}

fn join_batteries(newer: BatteryState, older: BatteryState) -> BatteryState {
    let mut history: Vec<_> = older.history.into_iter().chain(newer.history).collect();
    history.sort_by_key(|(at, _)| *at);
    let extra = history.len().saturating_sub(BATTERY_HISTORY_SAMPLES);
    BatteryState {
        last_alert: newer.last_alert.max(older.last_alert),
        dpi: known_setting(newer.dpi).or(older.dpi),
        polling_rate_hz: known_setting(newer.polling_rate_hz).or(older.polling_rate_hz),
        switch_mode: newer.switch_mode.or(older.switch_mode),
        history: history.into_iter().skip(extra).collect(),
        ..newer
    }
}

fn merge_former_sharks(
    state: &mut BridgeState,
    sure: &BTreeSet<String>,
    id: &str,
    name: &str,
) -> bool {
    if sure.len() != 1 || !sure.contains(name) {
        return false;
    }
    let former: Vec<KnownDevice> = state
        .known
        .devices()
        .iter()
        .filter(|device| {
            !device.identified
                && !is_bluetooth(&device.id)
                && is_former_shark_name(&device.name, name)
        })
        .cloned()
        .collect();
    for device in &former {
        state.known.forget(&device.id);
        let own = state.known.devices().iter().find(|own| own.id == id);
        let own = own.unwrap_or(device).clone();
        let (newer, older) = if device.last_seen > own.last_seen {
            (device.clone(), own)
        } else {
            (own, device.clone())
        };
        state.known.forget(id);
        state.known.remember(KnownDevice {
            id: id.to_owned(),
            name: name.to_owned(),
            last_seen: newer.last_seen,
            percent: newer.percent.or(older.percent),
            charging: newer.charging.or(older.charging),
            dpi: known_setting(newer.dpi).or(older.dpi),
            polling_rate_hz: known_setting(newer.polling_rate_hz).or(older.polling_rate_hz),
            switch_mode: newer.switch_mode.or(older.switch_mode),
            via: newer.via.or(older.via),
            native: newer.native || older.native,
            identified: newer.identified || older.identified,
        });
        if let Some(mut former) = state.battery.remove(&device.id) {
            former.device_name = name.to_owned();
            let kept = match state.battery.remove(id) {
                Some(own) if own.updated_at >= former.updated_at => join_batteries(own, former),
                Some(own) => join_batteries(former, own),
                None => former,
            };
            state.battery.insert(id.to_owned(), kept);
        }
    }
    !former.is_empty()
}

fn identified_shark(
    known: &[KnownDevice],
    sure: &BTreeSet<String>,
    name: &str,
    native: bool,
) -> Option<String> {
    if name != UNIDENTIFIED_SHARK && !(native && name == SHARK_R1) {
        return None;
    }
    if sure.is_empty() {
        return known
            .iter()
            .any(|device| device.name == SHARK_R1 && !is_bluetooth(&device.id))
            .then(|| SHARK_R1.to_owned());
    }
    (sure.len() == 1).then(|| sure.first().cloned()).flatten()
}

/// Whether a mouse found on the bus is the remembered `device`: the same id,
/// the same brand, or the same model name.
fn is_same_mouse(device_id: &str, device_name: &str, mouse: &drivers::DetectedMouse) -> bool {
    mouse.device_id == device_id
        || brand_of(&mouse.device_id) == brand_of(device_id)
        || names_match(device_name, &mouse.name)
}

/// Records the mice found on the HID bus, so one with no battery reader is
/// still listed. A brand that already has a remembered entry is that same mouse
/// under the id the control panel uses, so the sighting refreshes that entry
/// instead of adding a second row.
fn remember_detected(known: &mut DeviceStore, discovered: &[drivers::DetectedMouse]) {
    for mouse in discovered {
        // The receiver of a remembered mouse: seeing it says the receiver is
        // plugged in, not that the mouse is awake, and it is no mouse itself.
        if known
            .devices()
            .iter()
            .any(|device| device.via.as_deref() == Some(mouse.device_id.as_str()))
        {
            continue;
        }
        // A mouse already linked to a receiver is only that receiver's.
        let (id, name) = known
            .devices()
            .iter()
            .find(|device| {
                device.id != mouse.device_id
                    && device.via.is_none()
                    && is_same_mouse(&device.id, &device.name, mouse)
            })
            .map(|device| (device.id.clone(), device.name.clone()))
            .unwrap_or_else(|| (mouse.device_id.clone(), mouse.name.clone()));
        remember_known(
            known,
            KnownDevice {
                id,
                name,
                last_seen: devices::unix_now(),
                ..KnownDevice::default()
            },
        );
    }
}

/// Whether a device scan should read the batteries now: a mouse appeared on
/// the bus since the last scan, or, on the first scan, a mouse is on the bus
/// but the startup poll left no reading (#79).
fn scan_wants_read(
    previous: Option<&HashSet<String>>,
    ids: &HashSet<String>,
    have_reading: bool,
) -> bool {
    match previous {
        Some(before) => ids.iter().any(|id| !before.contains(id)),
        None => !have_reading && !ids.is_empty(),
    }
}

/// Clears the polling flag when a poll ends, even by panic.
struct PollGuard(Arc<AtomicBool>);

impl Drop for PollGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One battery poll at a time: a scan-triggered poll skips when the timed one
/// is already running, and the reverse.
async fn poll_batteries(service: BridgeService) {
    let flag = Arc::clone(&service.battery_polling);
    run_one_poll(&flag, BATTERY_POLL_TIMEOUT, poll_batteries_once(service)).await;
}

/// Runs `poll` unless one is already running, for at most `limit`. A read
/// that never returns would otherwise leave the flag set for the life of the
/// process and every later poll would skip silently. Dropping the poll here
/// clears the flag through the guard, so the next one runs.
async fn run_one_poll(
    flag: &Arc<AtomicBool>,
    limit: Duration,
    poll: impl std::future::Future<Output = ()>,
) {
    if flag.swap(true, Ordering::AcqRel) {
        return;
    }
    let _guard = PollGuard(Arc::clone(flag));
    if !finishes_within(limit, poll).await {
        tracing::warn!(
            timeout_secs = limit.as_secs(),
            "The battery poll did not finish in time and was abandoned"
        );
    }
}

/// Runs `poll` for at most `limit`; false when it was abandoned.
async fn finishes_within(limit: Duration, poll: impl std::future::Future<Output = ()>) -> bool {
    tokio::time::timeout(limit, poll).await.is_ok()
}

async fn poll_batteries_once(service: BridgeService) {
    let started = Instant::now();
    let mut recorded = 0usize;
    let mut failed = 0usize;
    poll_devices(&service, &mut recorded, &mut failed).await;
    tracing::info!(
        recorded,
        failed,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Battery poll finished"
    );
}

/// The blocking worker of a battery poll's discovery, and of its reads. A poll
/// that times out is dropped, but its worker keeps running on the blocking
/// pool; admitting another before it returns would add a thread per poll for
/// as long as a native call stays stuck.
static DISCOVERY_WORKER: AtomicBool = AtomicBool::new(false);
static STATUS_WORKER: AtomicBool = AtomicBool::new(false);

/// Clears its slot when the blocking worker exits, by return or by panic.
struct WorkerSlot(&'static AtomicBool);

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// `spawn_blocking(work)` unless the previous worker for `slot` is still
/// running. The slot is released when the worker finishes, not when whoever
/// awaited it gave up, so a stuck native call holds at most one thread.
fn spawn_exclusive<T: Send + 'static>(
    slot: &'static AtomicBool,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<tokio::task::JoinHandle<T>> {
    if slot.swap(true, Ordering::AcqRel) {
        return None;
    }
    let held = WorkerSlot(slot);
    Some(tokio::task::spawn_blocking(move || {
        let _held = held;
        work()
    }))
}

async fn poll_devices(service: &BridgeService, recorded: &mut usize, failed: &mut usize) {
    let service = service.clone();
    let profiled = profile_devices(&service.inner.read().await.config);
    let Some(discovery) = spawn_exclusive(&DISCOVERY_WORKER, drivers::detect_mice) else {
        tracing::warn!("A previous device discovery is still running; skipping this battery poll");
        *failed += 1;
        return;
    };
    let discovered = discovery.await.unwrap_or_default();
    let devices = merge_detected_mice(profiled, &discovered);
    {
        // Pruning the live readings is in-memory only, so it runs even while
        // the control panel holds a HID session and reads are paused.
        let mut state = service.inner.write().await;
        prune_batteries(&mut state.battery, &devices);
        remember_detected(&mut state.known, &discovered);
    }
    if crate::hid::client_session_active() {
        return;
    }
    for (device_id, device_name) in devices {
        let id = device_id.clone();
        let Some(read) = spawn_exclusive(&STATUS_WORKER, move || crate::drivers::read_status(&id))
        else {
            tracing::warn!(%device_id, "A previous battery read is still running; skipping the rest of this poll");
            *failed += 1;
            break;
        };
        let outcome = read.await;
        match outcome {
            Ok(Ok(Some(NativeStatus {
                battery: None,
                dpi,
                polling_rate_hz,
                switch_mode,
            }))) => {
                // Settings but no battery: the mouse answered, so its row
                // shows them, while the tray and the battery alerts have
                // nothing to go on.
                service
                    .record_native_settings(KnownDevice {
                        id: device_id.clone(),
                        name: device_name.clone(),
                        last_seen: devices::unix_now(),
                        percent: None,
                        charging: None,
                        dpi,
                        polling_rate_hz,
                        switch_mode,
                        via: read_through(&device_id, &discovered),
                        native: true,
                        identified: false,
                    })
                    .await;
                *recorded += 1;
            }
            Ok(Ok(Some(NativeStatus {
                battery: Some(battery),
                dpi,
                polling_rate_hz,
                switch_mode,
            }))) => {
                // The web panel reports batteries as `<brand>:<model>` (the
                // driver's own model name), while discovery ids use the HID
                // descriptor's tail (a LIGHTSPEED receiver reads
                // `Logitech:046d:c547`). Recording under the panel's name
                // for the same physical mouse keeps one entry instead of
                // duplicate rows; the discovery-shaped entry is dropped.
                let record_id = battery
                    .reported_name
                    .as_ref()
                    .map(|name| canonical_battery_identity(&device_id, name))
                    .unwrap_or_else(|| device_id.clone());
                if record_id != device_id && !keeps_shark_row(&service, &device_name).await {
                    let mut state = service.inner.write().await;
                    state.battery.remove(&device_id);
                    // The discovery-shaped entry was this same mouse.
                    if state.known.forget(&device_id) {
                        save_known(&mut state.known);
                    }
                }
                let record_name = battery.reported_name.unwrap_or(device_name);
                let reading = BatteryReading {
                    device_id: record_id,
                    device_name: record_name,
                    percent: battery.percent,
                    charging: battery.charging,
                    dpi,
                    polling_rate_hz,
                    switch_mode,
                    via: read_through(&device_id, &discovered),
                    native: true,
                };
                if let Err(error) = service.record_battery(reading).await {
                    tracing::warn!(%error, "Could not record the mouse battery");
                } else {
                    *recorded += 1;
                }
            }
            Ok(Ok(None)) => {
                tracing::debug!(%device_id, "No native battery or settings reader for this device");
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, %device_id, "Could not read the mouse battery");
                // A control panel took the mouse over mid-poll: the read was
                // never sent, so it says nothing about the mouse being awake.
                let deferred = error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock);
                if !deferred {
                    *failed += 1;
                    let through = read_through(&device_id, &discovered);
                    mark_unanswered(&service, &device_id, through.as_deref()).await;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "The battery reader stopped unexpectedly");
            }
        }
    }
}

async fn keeps_shark_row(service: &BridgeService, name: &str) -> bool {
    let state = service.inner.read().await;
    is_receiver_shark(name) && !sure_sharks(state.known.devices(), &state.config).is_empty()
}

/// The device on the bus a native read of `device_id` went through: the
/// sole discovered device of that brand. Readers select by brand even when
/// the requested id names a specific receiver, so multiple devices are ambiguous.
fn read_through(device_id: &str, discovered: &[drivers::DetectedMouse]) -> Option<String> {
    // A brand's reader opens whichever of its devices answers, so the link
    // is only certain when the brand has one device on the bus.
    let mut same_brand = discovered
        .iter()
        .filter(|mouse| brand_of(&mouse.device_id).eq_ignore_ascii_case(brand_of(device_id)));
    let only = same_brand.next()?;
    same_brand.next().is_none().then(|| only.device_id.clone())
}

/// A native read of `device_id` went unanswered: the mice it covers that
/// Bridge has read before are asleep. A mouse Bridge has never read is left
/// alone, since that failure more likely means no reader supports it. So is
/// everything while hidraw nodes are blocked, when no read can get through.
async fn mark_unanswered(service: &BridgeService, device_id: &str, through: Option<&str>) {
    let blocked = !tokio::task::spawn_blocking(crate::hid_access::blocked_devices)
        .await
        .unwrap_or_default()
        .is_empty();
    if blocked {
        return;
    }
    let mut state = service.inner.write().await;
    let unanswered = unanswered_mice(state.known.devices(), device_id, through);
    state.asleep.extend(unanswered);
}

/// The remembered mice a native read of `device_id` covers, among those
/// Bridge has read itself before: that mouse, or the mice that come through
/// the device the read went `through` (a profile's `<brand>:<model>` id is
/// read through its receiver).
fn unanswered_mice(known: &[KnownDevice], device_id: &str, through: Option<&str>) -> Vec<String> {
    known
        .iter()
        .filter(|device| {
            device.native
                && (device.id == device_id
                    || device
                        .via
                        .as_deref()
                        .is_some_and(|via| via == device_id || Some(via) == through))
        })
        .map(|device| device.id.clone())
        .collect()
}

/// The device id the web panel would use for the same physical mouse:
/// `<brand>:<model>`, from the driver's own `MouseStatus.name`.
fn canonical_battery_identity(device_id: &str, reported_name: &str) -> String {
    // A name that starts with a brand ("Attack Shark R5 Ultra") names the
    // brand the control panel files the mouse under, which can differ from the
    // discovery brand when brands share a vendor id.
    let brand = drivers::brand_in_name(reported_name)
        .unwrap_or_else(|| device_id.split(':').next().unwrap_or_default());
    format!("{brand}:{reported_name}")
}

/// The devices battery polling should cover: the saved profiles' devices plus
/// discovered mice whose brand no profile already names - discovery fills the
/// gap before the panel has ever saved a profile, without double-reporting a
/// mouse a profile already covers (profile and discovery ids for the same
/// physical mouse differ, so brand-level dedup keeps one battery entry).
fn merge_detected_mice(
    mut profiled: Vec<(String, String)>,
    detected: &[drivers::DetectedMouse],
) -> Vec<(String, String)> {
    for mouse in detected {
        let brand = mouse.device_id.split(':').next().unwrap_or_default();
        // Bluetooth ids carry each mouse's own address, so several of them
        // are distinct mice rather than one mouse under two ids.
        let already_covered = if brand == drivers::BLUETOOTH_BRAND {
            profiled.iter().any(|(id, _)| *id == mouse.device_id)
        } else {
            profiled.iter().any(|(id, _)| {
                id.split(':')
                    .next()
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(brand))
            })
        };
        if !already_covered {
            profiled.push((mouse.device_id.clone(), mouse.name.clone()));
        }
    }
    profiled
}

/// Enters onboard memory mode: pushes the stored settings to the mouse's
/// onboard memory (when a default profile exists - without one, the device
/// simply keeps the memory it already has) and reads the battery right away.
/// Shared by the startup seed and the panel-disconnect handover.
async fn resume_onboard(service: &BridgeService) {
    let profile = {
        let state = service.inner.read().await;
        resolve_profile_retaining(
            &state.config,
            &state.applications,
            &state.active_games,
            &state.processes,
            None,
        )
    };
    if let Some(profile) = profile {
        tracing::info!(
            profile = %profile.application.name,
            "applying the stored settings to the onboard memory"
        );
        std::thread::spawn(move || {
            apply_natively(&profile);
        });
    }
    tokio::spawn(poll_batteries(service.clone()));
}

fn apply_natively(profile: &ApplicationProfile) -> ApplyOutcome {
    match crate::drivers::apply_profile(profile) {
        Ok(true) => {
            tracing::info!(
                profile = %profile.application.name,
                device = %profile.device.name,
                "Applied the mouse profile natively"
            );
            ApplyOutcome::Applied
        }
        Ok(false) => {
            tracing::debug!(
                profile = %profile.application.name,
                device = %profile.device.name,
                "No native driver for this device; not applying natively"
            );
            ApplyOutcome::NoDriver
        }
        Err(error) => {
            tracing::warn!(
                %error,
                profile = %profile.application.name,
                device = %profile.device.name,
                "Could not apply the mouse profile natively"
            );
            ApplyOutcome::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_image::PNG_SIGNATURE;

    fn service(config: BridgeConfig) -> BridgeService {
        BridgeService::new(config, temp_config_path())
    }

    /// A config path in a fresh temp directory, so tests never write
    /// devices.json into the working directory.
    fn temp_config_path() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "openmouse-service-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("config.json")
    }

    fn test_profile(
        name: &str,
        path: &str,
        dpi: Option<u32>,
        hz: Option<u32>,
    ) -> ApplicationProfile {
        ApplicationProfile {
            application: config::ProfileApplication {
                name: name.into(),
                executable: format!("{name}.exe"),
                path: path.into(),
                local_id: None,
                activation: None,
                bundle_path: None,
                bundle_identifier: None,
            },
            device: config::ProfileDevice {
                id: "device".into(),
                name: "Mouse".into(),
            },
            settings: config::ProfileSettings {
                dpi,
                polling_rate_hz: hz,
                snapshot: None,
            },
            enabled: true,
        }
    }

    fn test_app(name: &str, path: &str, foreground: bool) -> ApplicationInfo {
        ApplicationInfo {
            name: name.into(),
            executable: format!("{name}.exe"),
            path: path.into(),
            foreground,
            icon_id: String::new(),
        }
    }

    /// The tray panel shows `native_automation_error` as "Native settings not
    /// applied: …". The game monitor reconciles every few seconds, so while
    /// the web panel holds the HID socket that must defer quietly rather than
    /// publish the ownership guard as a failure.
    #[test]
    fn open_panel_session_defers_native_reconcile_without_an_error() {
        // A plain test so the std lock is never held across an await.
        let _serial = crate::drivers::TEST_NATIVE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = crate::hid::hold_client_session();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = runtime.block_on(async {
            let bridge = service(BridgeConfig::default());
            assert_eq!(bridge.reconcile_native().await, None);
            bridge.snapshot().await
        });
        drop(session);
        assert_eq!(snapshot.native_automation_error, None);
        assert_eq!(snapshot.pending_native_restores, 0);
    }

    #[tokio::test]
    async fn a_second_worker_is_refused_until_the_first_one_exits() {
        static SLOT: AtomicBool = AtomicBool::new(false);
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let first = spawn_exclusive(&SLOT, move || {
            let _ = hold.recv();
            1
        })
        .expect("the slot starts free");
        // Whoever awaited the first worker may give up; the worker still runs.
        assert!(spawn_exclusive(&SLOT, || 2).is_none());
        release.send(()).unwrap();
        assert_eq!(first.await.unwrap(), 1);
        assert!(!SLOT.load(Ordering::Acquire));
        assert_eq!(spawn_exclusive(&SLOT, || 3).unwrap().await.unwrap(), 3);
    }

    #[tokio::test]
    async fn a_panicking_worker_still_frees_its_slot() {
        static SLOT: AtomicBool = AtomicBool::new(false);
        let worker = spawn_exclusive(&SLOT, || -> u8 { panic!("native call failed") }).unwrap();
        assert!(worker.await.is_err());
        assert!(!SLOT.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_poll_that_never_returns_is_abandoned_and_the_next_poll_runs() {
        let flag = Arc::new(AtomicBool::new(false));
        let limit = Duration::from_millis(50);
        run_one_poll(&flag, limit, std::future::pending()).await;
        assert!(
            !flag.load(Ordering::Acquire),
            "an abandoned poll must clear the flag"
        );

        let ran = Arc::new(AtomicBool::new(false));
        let marker = Arc::clone(&ran);
        run_one_poll(&flag, limit, async move {
            marker.store(true, Ordering::Release);
        })
        .await;
        assert!(ran.load(Ordering::Acquire), "the next poll must run");
        assert!(!flag.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_poll_is_skipped_while_another_is_running() {
        let flag = Arc::new(AtomicBool::new(true));
        let ran = Arc::new(AtomicBool::new(false));
        let marker = Arc::clone(&ran);
        run_one_poll(&flag, Duration::from_millis(50), async move {
            marker.store(true, Ordering::Release);
        })
        .await;
        assert!(!ran.load(Ordering::Acquire));
        // The running poll's flag is not the skipped poll's to clear.
        assert!(flag.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_poll_inside_the_limit_reports_that_it_finished() {
        assert!(finishes_within(Duration::from_secs(5), async {}).await);
        assert!(!finishes_within(Duration::from_millis(30), std::future::pending()).await);
    }

    #[tokio::test]
    async fn deferred_native_pass_keeps_the_last_real_outcome() {
        let bridge = service(BridgeConfig::default());
        bridge.inner.write().await.native_automation_error = Some("mouse asleep".into());
        assert_eq!(
            bridge
                .reconcile_native_with(|_| NativePass::Deferred { pending: 2 })
                .await,
            None
        );
        let state = bridge.inner.read().await;
        assert_eq!(
            state.native_automation_error.as_deref(),
            Some("mouse asleep")
        );
        assert_eq!(state.pending_native_restores, 2);
    }

    #[tokio::test]
    async fn failed_native_join_does_not_publish_unowned_stale_completion() {
        let bridge = service(BridgeConfig::default());
        bridge.inner.write().await.native_automation_error = Some("owned status".into());
        assert_eq!(
            bridge
                .reconcile_native_with(|_| panic!("inert worker failure"))
                .await,
            Some(ApplyOutcome::Failed)
        );
        assert_eq!(
            bridge.inner.read().await.native_automation_error.as_deref(),
            Some("owned status")
        );
    }

    #[tokio::test]
    async fn native_worker_retains_serialization_after_waiter_cancellation() {
        let bridge = service(BridgeConfig::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let running = bridge.clone();
        let waiter = tokio::spawn(async move {
            running
                .reconcile_native_with(move |_| {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    NativePass::Ran {
                        error: Some("retained completion".into()),
                        pending: 1,
                    }
                })
                .await
        });
        started_rx.await.unwrap();
        waiter.abort();
        let _ = waiter.await;
        assert!(bridge.inner.try_write().is_err());
        release_tx.send(()).unwrap();
        let state = tokio::time::timeout(Duration::from_secs(5), bridge.inner.write())
            .await
            .unwrap();
        assert_eq!(
            state.native_automation_error.as_deref(),
            Some("retained completion")
        );
        assert_eq!(state.pending_native_restores, 1);
    }

    #[tokio::test]
    async fn native_pending_handoff_keeps_original_baseline_without_old_writes() {
        let old = test_profile("Old", "/old", Some(1600), None);
        let next = test_profile("Next", "/next", Some(3200), None);
        let bridge = service(BridgeConfig {
            profiles: vec![old.clone(), next],
            ..BridgeConfig::default()
        });
        {
            let mut state = bridge.inner.write().await;
            state.applied_profile = Some(old);
            state.applications = vec![test_app("Next", "/next", true)];
        }
        assert_eq!(bridge.reconcile_native_with(|_| panic!("pending handoff must retain journal without applying/restoring until arbitration settles")).await, None);
    }

    #[tokio::test]
    async fn native_selection_rechecks_disabled_profile_before_hardware() {
        let game = test_profile("Game", "/game", Some(1600), None);
        let bridge = service(BridgeConfig {
            profiles: vec![game.clone()],
            ..BridgeConfig::default()
        });
        {
            let mut state = bridge.inner.write().await;
            state.applied_profile = Some(game);
            state.applications = vec![test_app("Game", "/game", true)];
            state.config.profiles[0].enabled = false;
        }
        bridge
            .reconcile_native_with(|desired| {
                assert!(
                    desired.is_none(),
                    "disabled profile must never reach the native writer"
                );
                NativePass::Ran {
                    error: None,
                    pending: 0,
                }
            })
            .await;
    }

    #[tokio::test]
    async fn native_reconcile_serializes_configuration_and_reports_truthful_failure() {
        let game = test_profile("Game", "/game", Some(1600), None);
        let bridge = service(BridgeConfig {
            profiles: vec![game.clone()],
            ..BridgeConfig::default()
        });
        {
            let mut state = bridge.inner.write().await;
            state.applied_profile = Some(game.clone());
            state.applications = vec![test_app("Game", "/game", true)];
        }
        let checked = bridge.clone();
        bridge
            .reconcile_native_with(move |desired| {
                assert_eq!(desired, Some(game));
                assert!(
                    checked.inner.try_write().is_err(),
                    "configuration must not change during the bounded HID operation"
                );
                NativePass::Ran {
                    error: Some("unsupported acknowledged readback".into()),
                    pending: 1,
                }
            })
            .await;
        let snapshot = bridge.snapshot().await;
        assert_eq!(
            snapshot.native_automation_error.as_deref(),
            Some("unsupported acknowledged readback")
        );
        assert_eq!(snapshot.pending_native_restores, 1);
        assert!(snapshot.active_profile.is_some());
    }

    #[tokio::test]
    async fn running_arbitration_retains_current_then_uses_persisted_order() {
        let mut first = test_profile("Zed", "/opt/zed", Some(800), None);
        first.application.local_id = Some("local:zed".into());
        let mut second = test_profile("Alpha", "/opt/alpha", Some(1600), None);
        second.application.local_id = Some("local:alpha".into());
        let config = BridgeConfig {
            local_applications: serde_json::from_value(serde_json::json!([
                {"id":"local:zed","name":"Zed","executable":"zed","path":"/opt/zed","kind":"app","activation":"running"},
                {"id":"local:alpha","name":"Alpha","executable":"alpha","path":"/opt/alpha","kind":"app","activation":"running"}
            ])).unwrap(),
            profiles: vec![first.clone(), second.clone()],
            ..BridgeConfig::default()
        }.normalized();
        let first = config.profiles[0].clone();
        let second = config.profiles[1].clone();
        let bridge = service(config);
        {
            let mut state = bridge.inner.write().await;
            state.active_games = vec!["local:alpha".into(), "local:zed".into()];
            state.processes = vec![
                crate::games::RunningProcess {
                    executable: "zed".into(),
                    path: "/opt/zed".into(),
                },
                crate::games::RunningProcess {
                    executable: "alpha".into(),
                    path: "/opt/alpha".into(),
                },
            ];
        }
        assert_eq!(bridge.snapshot().await.active_profile, Some(first.clone()));
        bridge.inner.write().await.applied_profile = Some(second.clone());
        assert_eq!(bridge.snapshot().await.active_profile, Some(second));
        bridge.inner.write().await.config.profiles[1].enabled = false;
        assert_eq!(bridge.snapshot().await.active_profile, Some(first));
        bridge.inner.write().await.active_games.clear();
        bridge.inner.write().await.processes.clear();
        assert_eq!(bridge.snapshot().await.active_profile, None);
    }

    #[test]
    fn local_running_ids_cannot_override_changed_executable_identity() {
        let target: config::LocalApplication = serde_json::from_value(serde_json::json!({
            "id":"local:editor","name":"Editor","executable":"editor","path":"/new/editor","kind":"app","activation":"running"
        })).unwrap();
        let mut profile = test_profile("Editor", "/new/editor", Some(800), None);
        profile.application.local_id = Some(target.id.clone());
        let config = BridgeConfig {
            local_applications: vec![target],
            profiles: vec![profile],
            ..BridgeConfig::default()
        };
        assert_eq!(
            resolve_profile(
                &config,
                &[],
                &["local:editor".into()],
                &[crate::games::RunningProcess {
                    executable: "editor".into(),
                    path: "/old/editor".into()
                }]
            ),
            None
        );
    }

    #[test]
    fn full_path_never_falls_back_to_name_or_executable() {
        let profile = test_profile("Editor", "C:/Trusted/Editor.exe", Some(800), None);
        let config = BridgeConfig {
            profiles: vec![profile.clone()],
            ..BridgeConfig::default()
        };
        assert_eq!(
            active_profile_for(
                &config,
                &[test_app("Editor", "C:/Other/Editor.exe", true)],
                &[]
            ),
            None
        );
        assert_eq!(
            active_profile_for(
                &config,
                &[test_app("Editor", r"c:\trusted\EDITOR.exe", true)],
                &[]
            ),
            Some(profile)
        );
        let profile = test_profile("Editor", "/Apps/Editor", Some(800), None);
        let config = BridgeConfig {
            profiles: vec![profile],
            ..BridgeConfig::default()
        };
        assert_eq!(
            active_profile_for(&config, &[test_app("Editor", "/apps/editor", true)], &[]),
            None
        );
    }

    #[test]
    fn local_game_background_activity_is_id_linked_and_not_catalog_gated() {
        let mut profile = test_profile("Editor", "/opt/Editor.exe", Some(1200), None);
        profile.application.local_id = Some("local:editor".into());
        let config = BridgeConfig {
            local_applications: vec![serde_json::from_value(serde_json::json!({"id":"local:editor","name":"Editor","executable":"Editor.exe","path":"/opt/Editor.exe","kind":"game"})).unwrap()],
            profiles: vec![profile.clone()],
            default_profile: Some(test_profile("Default", "", Some(800), None)),
            ..BridgeConfig::default()
        };
        assert_eq!(
            resolve_profile(
                &config,
                &[],
                &["local:editor".into()],
                &[crate::games::RunningProcess {
                    executable: "Editor.exe".into(),
                    path: "/opt/Editor.exe".into()
                }]
            ),
            Some(profile)
        );
    }

    #[test]
    fn local_foreground_apps_bypass_catalog_but_do_not_stay_active_in_background() {
        let mut profile = test_profile("Editor", "C:/Tools/Editor.exe", Some(1200), None);
        profile.application.local_id = Some("local:editor".into());
        let target = serde_json::from_value(serde_json::json!({"id":"local:editor","name":"Editor","executable":"Editor.exe","path":"C:/Tools/Editor.exe","kind":"app"})).unwrap();
        let config = BridgeConfig {
            local_applications: vec![target],
            profiles: vec![profile.clone()],
            ..BridgeConfig::default()
        };
        let application = test_app("Editor", "C:/Tools/Editor.exe", true);
        let selected = profile_applications(
            std::slice::from_ref(&application),
            &config.games,
            &config.local_applications,
        );
        assert_eq!(selected, [application]);
        assert_eq!(active_profile_for(&config, &selected, &[]), Some(profile));
        let background = test_app("Editor", "C:/Tools/Editor.exe", false);
        assert_eq!(
            active_profile_for(&config, &[background], &["local:editor".into()]),
            None
        );
    }

    #[tokio::test]
    async fn local_activity_status_uses_display_names_not_internal_ids() {
        let target = serde_json::from_value(serde_json::json!({"id":"local:game","name":"Custom Game","executable":"custom.exe","path":"","kind":"game"})).unwrap();
        let bridge = service(BridgeConfig {
            local_applications: vec![target],
            ..BridgeConfig::default()
        });
        bridge.inner.write().await.active_games = vec!["local:game".into()];
        let status = bridge.snapshot().await;
        assert_eq!(status.active_games, ["Custom Game"]);
        assert_eq!(status.tracked_game_count, 1);
        assert!(
            status
                .games
                .iter()
                .any(|game| game.name == "Custom Game" && game.active)
        );
    }

    #[test]
    fn local_display_name_does_not_activate_an_unrelated_preset() {
        let local: config::LocalApplication = serde_json::from_value(serde_json::json!({"id":"local:editor","name":"Editor","executable":"custom.exe","path":"","kind":"app"})).unwrap();
        let preset = test_profile("Editor", "", Some(800), None);
        let config = BridgeConfig {
            games: vec![GameConfig {
                name: "Editor".into(),
                executables: vec!["Editor.exe".into()],
            }],
            local_applications: vec![local],
            profiles: vec![preset],
            ..BridgeConfig::default()
        };
        let mut application = test_app("Editor", "C:/Tools/custom.exe", true);
        application.executable = "custom.exe".into();
        let candidates =
            profile_applications(&[application], &config.games, &config.local_applications);
        assert_eq!(active_profile_for(&config, &candidates, &[]), None);
    }

    #[test]
    fn explicit_local_paths_win_and_disabled_locals_return_to_default() {
        let broad: config::LocalApplication = serde_json::from_value(serde_json::json!({"id":"local:broad","name":"Same","executable":"Editor.exe","path":"","kind":"game"})).unwrap();
        let exact = config::LocalApplication {
            id: "local:exact".into(),
            path: "C:/Tools/Editor.exe".into(),
            ..broad.clone()
        };
        let mut broad_profile = test_profile("Same", "", Some(800), None);
        broad_profile.application.local_id = Some(broad.id.clone());
        let mut exact_profile = test_profile("Same", &exact.path, Some(1600), None);
        exact_profile.application.local_id = Some(exact.id.clone());
        let default = test_profile("Default", "", Some(400), None);
        let mut config = BridgeConfig {
            local_applications: vec![broad, exact],
            profiles: vec![exact_profile.clone(), broad_profile],
            default_profile: Some(default.clone()),
            ..BridgeConfig::default()
        };
        let foreground = test_app("Editor", "C:/Tools/Editor.exe", true);
        assert_eq!(
            resolve_profile(
                &config,
                std::slice::from_ref(&foreground),
                &[],
                &[crate::games::RunningProcess {
                    executable: foreground.executable.clone(),
                    path: foreground.path.clone()
                }]
            ),
            Some(exact_profile.clone())
        );
        let processes = vec![crate::games::RunningProcess {
            path: foreground.path.clone(),
            executable: foreground.executable.clone(),
        }];
        let active = crate::games::matches_local_games(&config.local_applications, &processes);
        assert_eq!(
            resolve_profile(&config, &[], &active, &processes),
            Some(exact_profile)
        );
        for profile in &mut config.profiles {
            profile.enabled = false;
        }
        assert_eq!(
            resolve_profile(&config, &[foreground], &active, &processes),
            Some(default)
        );
    }

    #[test]
    fn background_preset_matching_never_ignores_a_saved_full_path() {
        let profile = test_profile("Editor", "C:/Trusted/Editor.exe", Some(800), None);
        let config = BridgeConfig {
            games: vec![GameConfig {
                name: "Editor".into(),
                executables: vec!["Editor.exe".into()],
            }],
            profiles: vec![profile.clone()],
            ..BridgeConfig::default()
        };
        let wrong = crate::games::RunningProcess {
            executable: "Editor.exe".into(),
            path: "C:/Other/Editor.exe".into(),
        };
        assert_eq!(
            resolve_profile(&config, &[], &["Editor".into()], &[wrong]),
            None
        );
        let matching = crate::games::RunningProcess {
            executable: "Editor.exe".into(),
            path: r"c:\trusted\EDITOR.exe".into(),
        };
        assert_eq!(
            resolve_profile(&config, &[], &["Editor".into()], &[matching]),
            Some(profile)
        );
    }

    #[test]
    fn local_and_preset_same_name_have_distinct_switch_keys() {
        let preset = test_profile("Editor", "", Some(800), None);
        let mut local = preset.clone();
        local.application.local_id = Some("local:editor".into());
        assert_ne!(profile_key(&preset), profile_key(&local));
        let mut other_device = local.clone();
        other_device.device.id = "other-device".into();
        assert_ne!(profile_key(&local), profile_key(&other_device));
        let mut other = local.clone();
        other.application.local_id = Some("local:other".into());
        assert_ne!(profile_key(&local), profile_key(&other));
    }

    #[test]
    fn a_game_image_is_kept_under_a_stable_name_whatever_the_case() {
        let dir = Path::new("icons");
        assert_eq!(
            game_image_file(dir, "My Game"),
            game_image_file(dir, "my game")
        );
        assert_ne!(
            game_image_file(dir, "My Game"),
            game_image_file(dir, "Other")
        );
        let file = game_image_file(dir, "../../evil\\name");
        assert_eq!(
            file.parent(),
            Some(dir),
            "a hostile name cannot leave the image folder"
        );
    }

    #[test]
    fn only_a_png_jpeg_or_webp_of_a_sensible_size_is_kept_as_an_image() {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[0; 32]);
        assert_eq!(image_type(&png), Some("image/png"));
        assert_eq!(
            image_type(&[0xff, 0xd8, 0xff, 0xe0, 0, 0]),
            Some("image/jpeg")
        );
        let mut webp = b"RIFF\0\0\0\0WEBPVP8 ".to_vec();
        webp.extend_from_slice(&[0; 8]);
        assert_eq!(image_type(&webp), Some("image/webp"));
        assert_eq!(image_type(b"not an image"), None);
        assert_eq!(image_type(b"GIF89a......"), None, "a GIF is not accepted");
        png.resize(MAX_IMAGE_BYTES + 1, 0);
        assert_eq!(image_type(&png), None, "an oversized file is refused");
    }

    #[test]
    fn removing_a_game_removes_its_image() {
        let dir = std::env::temp_dir().join(format!("bridge-icons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        for name in ["Kept", "Gone"] {
            std::fs::write(game_image_file(&dir, name), PNG_SIGNATURE).expect("image");
        }
        prune_game_images(&dir, &["Kept"]);
        assert!(game_image_file(&dir, "Kept").exists());
        assert!(!game_image_file(&dir, "Gone").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn the_active_profile_is_read_from_the_config_so_edits_are_seen() {
        let mut config = BridgeConfig {
            default_profile: Some(test_profile("Default", "", Some(800), None)),
            profiles: vec![test_profile("Valorant", "/games/valorant", Some(800), None)],
            ..BridgeConfig::default()
        };
        let game_key = profile_key(&config.profiles[0]);
        let default_key = profile_key(config.default_profile.as_ref().unwrap());

        let (game, is_default) = current_profile(&config, &game_key).expect("the game profile");
        assert_eq!(
            (game.application.name.as_str(), is_default),
            ("Valorant", false)
        );
        let (default, is_default) =
            current_profile(&config, &default_key).expect("the default profile");
        assert_eq!(
            (default.application.name.as_str(), is_default),
            ("Default", true)
        );

        // Editing a profile keeps its key, so the lookup finds the new settings.
        config.default_profile = Some(test_profile("Default", "", Some(1600), None));
        let (edited, _) =
            current_profile(&config, &default_key).expect("the edited default profile");
        assert_eq!(edited.settings.dpi, Some(1600));
        let other_key = profile_key(&test_profile("Other", "/games/other", None, None));
        assert!(current_profile(&config, &other_key).is_none());

        // A disabled profile of the same game is not the one that is applied.
        let mut disabled = test_profile("Valorant", "/games/valorant", Some(400), None);
        disabled.enabled = false;
        config.profiles = vec![disabled];
        assert!(current_profile(&config, &game_key).is_none());
    }

    #[test]
    fn a_focus_only_game_profile_holds_only_while_the_game_is_in_front() {
        let mut profile = test_profile("My Game", "", Some(1600), None);
        profile.application.executable = "mygame.exe".into();
        profile.application.activation = Some(config::LocalApplicationActivation::Focused);
        let config = BridgeConfig {
            custom_games: vec![GameConfig {
                name: "My Game".into(),
                executables: vec!["mygame.exe".into(), "mygame-dx12.exe".into()],
            }],
            profiles: vec![profile],
            ..BridgeConfig::default()
        }
        .normalized();
        let running = &["My Game".into()];
        let mut window = test_app("mygame-dx12", "", false);
        assert!(
            resolve_profile_retaining(&config, std::slice::from_ref(&window), running, &[], None)
                .is_none()
        );
        window.foreground = true;
        let active = resolve_profile_retaining(&config, &[window], running, &[], None)
            .expect("the game is in front");
        assert_eq!(active.settings.dpi, Some(1600));
    }

    #[test]
    fn a_custom_games_profile_activates_while_the_game_runs() {
        let mut profile = test_profile("My Game", "", Some(1600), None);
        profile.application.executable = "mygame.exe".into();
        let config = BridgeConfig {
            custom_games: vec![GameConfig {
                name: "My Game".into(),
                executables: vec!["mygame.exe".into()],
            }],
            profiles: vec![profile],
            ..BridgeConfig::default()
        }
        .normalized();
        let active = resolve_profile_retaining(&config, &[], &["My Game".into()], &[], None)
            .expect("the custom game's profile");
        assert_eq!(active.settings.dpi, Some(1600));
        assert!(resolve_profile_retaining(&config, &[], &[], &[], None).is_none());
    }

    #[test]
    fn profile_devices_are_distinct_and_include_the_default() {
        let mut config = BridgeConfig::default();
        let mut default = test_profile("Default", "", None, None);
        default.device.id = "Logitech:PRO X SUPERLIGHT 2c".into();
        default.device.name = "PRO X SUPERLIGHT 2c".into();
        let mut game = test_profile("Valorant", "/games/valorant", Some(800), None);
        game.device = default.device.clone();
        let mut other = test_profile("CS2", "/games/cs2", Some(400), None);
        other.device.id = "Razer:Viper V3 Pro".into();
        other.device.name = "Viper V3 Pro".into();
        config.default_profile = Some(default);
        config.profiles = vec![game, other];

        assert_eq!(
            profile_devices(&config),
            vec![
                (
                    "Logitech:PRO X SUPERLIGHT 2c".to_owned(),
                    "PRO X SUPERLIGHT 2c".to_owned()
                ),
                ("Razer:Viper V3 Pro".to_owned(), "Viper V3 Pro".to_owned()),
            ]
        );
    }

    #[test]
    fn empty_profile_fields_never_match_empty_application_fields() {
        let mut config = BridgeConfig::default();
        let mut apex = test_profile("Apex Legends", "", Some(800), None);
        apex.application.executable = String::new();
        config.profiles = vec![apex];

        let mut unnamed = test_app("Other", "", true);
        unnamed.executable = String::new();
        assert_eq!(active_profile_for(&config, &[unnamed], &[]), None);
    }

    #[test]
    fn disabled_profiles_are_never_matched() {
        let mut config = BridgeConfig::default();
        let mut valorant = test_profile("Valorant", "", Some(800), None);
        valorant.enabled = false;
        config.profiles = vec![valorant];

        let apps = vec![test_app("Valorant", "/games/valorant", true)];
        assert_eq!(active_profile_for(&config, &apps, &[]), None);
    }

    #[test]
    fn active_profile_matches_foreground_then_falls_back_to_default() {
        let mut config = BridgeConfig::default();
        let valorant = test_profile("Valorant", "/games/valorant", Some(800), Some(1000));
        config.profiles = vec![valorant.clone()];
        config.default_profile = Some(test_profile("Default", "", Some(400), None));

        let apps = vec![
            test_app("Chrome", "/apps/chrome", false),
            test_app("Valorant", "/games/valorant", true),
        ];
        assert_eq!(active_profile_for(&config, &apps, &[]), Some(valorant));

        let apps = vec![test_app("Chrome", "/apps/chrome", true)];
        assert_eq!(
            active_profile_for(&config, &apps, &[])
                .unwrap()
                .application
                .name,
            "Default"
        );

        let apps = vec![test_app("Chrome", "/apps/chrome", false)];
        assert_eq!(
            active_profile_for(&config, &apps, &[])
                .unwrap()
                .application
                .name,
            "Default"
        );
    }

    #[test]
    fn running_game_keeps_its_profile_while_another_app_is_in_front() {
        let mut cs2 = test_profile("Counter-Strike 2", "", Some(1600), None);
        cs2.application.executable = "cs2.exe".into();
        let config = BridgeConfig {
            games: vec![GameConfig {
                name: "Counter-Strike 2".into(),
                executables: vec!["cs2".into(), "cs2.exe".into()],
            }],
            profiles: vec![cs2.clone()],
            default_profile: Some(test_profile("Default", "", Some(800), None)),
            ..BridgeConfig::default()
        };
        let running = ["Counter-Strike 2".to_owned()];

        let browser = [test_app("Chrome", "/apps/chrome", true)];
        assert_eq!(active_profile_for(&config, &browser, &running), Some(cs2));
        assert_eq!(
            active_profile_for(&config, &browser, &[])
                .unwrap()
                .application
                .name,
            "Default"
        );
    }

    #[test]
    fn failed_native_restore_is_not_announced_as_profile_off() {
        let game = test_profile("Game", "/game", Some(1600), None);
        let notice =
            switch_message(Some(&game), None, None, Some(ApplyOutcome::Failed), false).unwrap();
        assert_eq!(
            notice.detail,
            "Couldn't restore original mouse settings - check Bridge status"
        );
        let unsupported =
            switch_message(None, Some(&game), None, Some(ApplyOutcome::NoDriver), false).unwrap();
        assert_eq!(
            unsupported.detail,
            "Bridge can't drive this mouse - open OpenMouse to apply"
        );
    }

    #[test]
    fn switch_messages_name_the_game_and_the_return_to_default() {
        let default = test_profile("PRO X SUPERLIGHT 2c", "", Some(800), Some(1000));
        let game = test_profile("Counter-Strike 2", "", Some(1600), None);
        let applied = Some(ApplyOutcome::Applied);

        assert_eq!(
            switch_message(Some(&default), Some(&game), Some(&default), applied, false),
            Some(Notice {
                title: "Counter-Strike 2".into(),
                detail: "Profile on · 1600 DPI".into(),
            })
        );
        assert_eq!(
            switch_message(Some(&game), Some(&default), Some(&default), applied, false),
            Some(Notice {
                title: "Default profile".into(),
                detail: "Counter-Strike 2 closed · 800 DPI · 1000 Hz".into(),
            })
        );
        assert_eq!(
            switch_message(Some(&game), None, None, None, false),
            Some(Notice {
                title: "Counter-Strike 2 closed".into(),
                detail: "Profile off".into(),
            })
        );
        assert_eq!(
            switch_message(
                Some(&default),
                Some(&default),
                Some(&default),
                applied,
                false
            ),
            None
        );
    }

    #[test]
    fn switch_messages_mention_an_unreachable_mouse_only_without_the_panel() {
        let game = test_profile("Counter-Strike 2", "", Some(1600), None);
        let failed = Some(ApplyOutcome::Failed);
        assert_eq!(
            switch_message(None, Some(&game), None, failed, false)
                .unwrap()
                .detail,
            "Couldn't reach the mouse - open OpenMouse to apply"
        );
        assert_eq!(
            switch_message(None, Some(&game), None, failed, true)
                .unwrap()
                .detail,
            "Profile on · 1600 DPI"
        );
    }

    #[tokio::test]
    async fn charging_and_healthy_readings_do_not_alert() {
        let bridge = service(BridgeConfig::default());
        assert!(
            !bridge
                .record_battery(BatteryReading {
                    device_id: "mouse".into(),
                    device_name: "Mouse".into(),
                    percent: 90,
                    charging: false,
                    dpi: None,
                    polling_rate_hz: None,
                    switch_mode: None,
                    ..Default::default()
                })
                .await
                .unwrap()
        );
        assert!(
            !bridge
                .record_battery(BatteryReading {
                    device_id: "mouse".into(),
                    device_name: "Mouse".into(),
                    percent: 10,
                    charging: true,
                    dpi: None,
                    polling_rate_hz: None,
                    switch_mode: None,
                    ..Default::default()
                })
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn settings_less_panel_reports_keep_the_stored_settings() {
        let bridge = service(BridgeConfig::default());
        // Native status read: battery plus onboard settings.
        bridge
            .record_battery(BatteryReading {
                device_id: "Logitech:PRO X SUPERLIGHT 2 SE".into(),
                device_name: "PRO X SUPERLIGHT 2 SE".into(),
                percent: 81,
                charging: false,
                dpi: Some(800),
                polling_rate_hz: Some(1000),
                switch_mode: Some("Hybrid".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        // The panel's PUT carries the charge level only.
        bridge
            .record_battery(BatteryReading {
                device_id: "Logitech:PRO X SUPERLIGHT 2 SE".into(),
                device_name: "PRO X SUPERLIGHT 2 SE".into(),
                percent: 80,
                charging: false,
                dpi: None,
                polling_rate_hz: None,
                switch_mode: None,
                ..Default::default()
            })
            .await
            .unwrap();
        let battery = bridge
            .snapshot()
            .await
            .batteries
            .into_iter()
            .next()
            .expect("battery entry survives");
        assert_eq!(battery.percent, 80);
        assert_eq!(battery.dpi, Some(800));
        assert_eq!(battery.polling_rate_hz, Some(1000));
        assert_eq!(battery.switch_mode.as_deref(), Some("Hybrid"));
    }

    fn reading(id: &str, name: &str, percent: u8) -> BatteryReading {
        BatteryReading {
            device_id: id.into(),
            device_name: name.into(),
            percent,
            charging: false,
            dpi: Some(1600),
            polling_rate_hz: None,
            switch_mode: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_mouse_with_a_battery_reading_is_remembered_across_restarts() {
        let path = temp_config_path();
        let first = BridgeService::new(BridgeConfig::default(), path.clone());
        first
            .record_battery(reading("Logitech:G Pro", "G Pro", 72))
            .await
            .unwrap();
        let known = first.snapshot().await.known_devices;
        assert_eq!(known.len(), 1);
        assert!(known[0].connected);
        assert_eq!(known[0].percent, Some(72));

        // A new service on the same config path, as after a restart: nothing
        // is connected yet, but the mouse and its last reading are still there.
        let second = BridgeService::new(BridgeConfig::default(), path);
        let snapshot = second.snapshot().await;
        assert!(snapshot.batteries.is_empty(), "no live reading yet");
        assert_eq!(snapshot.known_devices.len(), 1);
        assert_eq!(snapshot.known_devices[0].name, "G Pro");
        assert_eq!(snapshot.known_devices[0].percent, Some(72));
        assert_eq!(snapshot.known_devices[0].dpi, Some(1600));
    }

    #[tokio::test]
    async fn made_up_battery_devices_cannot_grow_memory_without_bound() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let long = "x".repeat(MAX_BATTERY_TEXT_BYTES + 1);
        let error = bridge
            .record_panel_battery(reading(&long, "Mouse", 50))
            .await
            .expect_err("an oversized id is refused");
        assert!(
            error
                .downcast_ref::<crate::local_targets::InvalidInput>()
                .is_some()
        );
        assert!(
            bridge
                .record_panel_battery(reading("", "Mouse", 50))
                .await
                .is_err()
        );

        for index in 0..MAX_BATTERY_ENTRIES + 10 {
            bridge
                .record_battery(reading(&format!("Fake:{index}"), "Mouse", 50))
                .await
                .unwrap();
        }
        let state = bridge.inner.read().await;
        assert_eq!(state.battery.len(), MAX_BATTERY_ENTRIES);
        assert!(
            state
                .battery
                .contains_key(&format!("Fake:{}", MAX_BATTERY_ENTRIES + 9)),
            "the newest reading is kept"
        );
    }

    #[tokio::test]
    async fn a_mouse_not_seen_for_a_while_is_remembered_but_not_connected() {
        let path = temp_config_path();
        let old = devices::unix_now() - 3 * 60 * 60;
        std::fs::write(
            DeviceStore::path_for(&path),
            format!(
                r#"{{"version":1,"devices":[{{"id":"Razer:x","name":"Razer X","lastSeen":{old},"percent":40}}]}}"#
            ),
        )
        .unwrap();
        let bridge = BridgeService::new(BridgeConfig::default(), path);
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(known.len(), 1);
        assert!(!known[0].connected);
        assert!(known[0].last_seen_seconds_ago >= 3 * 60 * 60);
        assert_eq!(known[0].percent, Some(40));
    }

    #[tokio::test]
    async fn a_mouse_without_a_battery_shows_its_settings_but_no_battery() {
        let bridge = service(BridgeConfig::default());
        bridge.inner.write().await.asleep.insert("8BitDo:r8".into());
        bridge
            .record_native_settings(KnownDevice {
                id: "8BitDo:r8".into(),
                name: "8BitDo Retro R8 Mouse Adapter".into(),
                last_seen: devices::unix_now(),
                percent: None,
                charging: None,
                dpi: Some(1200),
                polling_rate_hz: Some(500),
                switch_mode: None,
                via: None,
                native: true,
                identified: false,
            })
            .await;
        let snapshot = bridge.snapshot().await;
        // Nothing for the tray or the low-battery alert to show.
        assert!(snapshot.batteries.is_empty());
        let known = &snapshot.known_devices;
        assert_eq!(known.len(), 1);
        assert_eq!(known[0].state, KnownDeviceState::Connected);
        assert_eq!(known[0].percent, None);
        assert_eq!(known[0].dpi, Some(1200));
        assert_eq!(known[0].polling_rate_hz, Some(500));
    }

    #[tokio::test]
    async fn forgetting_a_mouse_removes_it_from_devices_json() {
        let path = temp_config_path();
        let bridge = BridgeService::new(BridgeConfig::default(), path.clone());
        bridge
            .record_battery(reading("Razer:x", "Razer X", 50))
            .await
            .unwrap();
        assert!(bridge.forget_battery("Razer:x").await);
        assert!(bridge.snapshot().await.known_devices.is_empty());
        let reloaded = BridgeService::new(BridgeConfig::default(), path);
        assert!(reloaded.snapshot().await.known_devices.is_empty());
    }

    #[test]
    fn detected_mice_are_remembered_unless_their_brand_is_already_covered() {
        let path = temp_config_path();
        let mut known = DeviceStore::load(DeviceStore::path_for(&path));
        let mouse = |id: &str, name: &str| drivers::DetectedMouse {
            device_id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        remember_detected(&mut known, &[mouse("Pulsar:1234", "Pulsar X2")]);
        assert_eq!(known.devices().len(), 1);

        // The control panel's id for the same Logitech mouse is already known,
        // so the discovery-shaped id adds no second row.
        remember_known(
            &mut known,
            KnownDevice {
                id: "Logitech:G Pro".into(),
                name: "G Pro".into(),
                last_seen: devices::unix_now(),
                percent: Some(60),
                charging: Some(false),
                dpi: None,
                polling_rate_hz: None,
                switch_mode: None,
                ..Default::default()
            },
        );
        remember_detected(&mut known, &[mouse("Logitech:046d:c547", "USB Receiver")]);
        assert_eq!(known.devices().len(), 2);
    }

    fn receiver(id: &str, name: &str, vendor_id: u16, product_id: u16) -> drivers::DetectedMouse {
        drivers::DetectedMouse {
            device_id: id.into(),
            name: name.into(),
            vendor_id,
            product_id,
        }
    }

    fn state_of(known: &[KnownDeviceStatus], id: &str) -> Option<KnownDeviceState> {
        known
            .iter()
            .find(|device| device.id == id)
            .map(|device| device.state)
    }

    #[test]
    fn the_first_scan_reads_a_mouse_already_on_the_bus_when_no_reading_landed() {
        let ids: HashSet<String> = ["Logitech:046d:c547".to_string()].into();
        let none = HashSet::new();
        // #79: the dongle is on the bus at the first scan but the
        // startup poll got nothing, so the tray stayed blank for 5 minutes.
        assert!(scan_wants_read(None, &ids, false));
        assert!(!scan_wants_read(None, &ids, true));
        assert!(!scan_wants_read(None, &none, false));
        // Later scans: only a newly appeared mouse triggers a read.
        assert!(scan_wants_read(Some(&none), &ids, true));
        assert!(!scan_wants_read(Some(&ids), &ids, false));
    }

    #[tokio::test]
    async fn a_mouse_read_through_its_receiver_replaces_it_and_sleeps_and_wakes() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let dongle = receiver("Logitech:375D35803234", "USB Receiver", 0x046d, 0xc54d);
        {
            let mut state = bridge.inner.write().await;
            remember_detected(&mut state.known, std::slice::from_ref(&dongle));
            state.detected = Some(vec![dongle.clone()]);
        }
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(
            state_of(&known, &dongle.device_id),
            Some(KnownDeviceState::Connected)
        );

        let native = BatteryReading {
            via: Some(dongle.device_id.clone()),
            native: true,
            ..reading("Logitech:PRO X SUPERLIGHT 2c", "PRO X SUPERLIGHT 2c", 77)
        };
        bridge.record_battery(native.clone()).await.unwrap();
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(
            known.len(),
            1,
            "the receiver is shown as its mouse: {known:?}"
        );
        assert_eq!(
            state_of(&known, &native.device_id),
            Some(KnownDeviceState::Connected)
        );

        // Later scans see the receiver again: still no row of its own.
        {
            let mut state = bridge.inner.write().await;
            remember_detected(&mut state.known, std::slice::from_ref(&dongle));
            let asleep = unanswered_mice(state.known.devices(), &dongle.device_id, None);
            assert_eq!(asleep, std::slice::from_ref(&native.device_id));
            state.asleep.extend(asleep);
        }
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(known.len(), 1);
        assert_eq!(
            state_of(&known, &native.device_id),
            Some(KnownDeviceState::Asleep)
        );
        assert!(!known[0].connected);

        // It answers again.
        bridge.record_battery(native.clone()).await.unwrap();
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(
            state_of(&known, &native.device_id),
            Some(KnownDeviceState::Connected)
        );

        // An older entry from before links (here the Linux per-mouse node
        // Bridge used to scan) no longer borrows the linked receiver.
        remember_known(
            &mut bridge.inner.write().await.known,
            KnownDevice {
                id: "Logitech:3e-c2-c5-15".into(),
                name: "USB Receiver".into(),
                last_seen: devices::unix_now(),
                ..KnownDevice::default()
            },
        );
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(
            state_of(&known, "Logitech:3e-c2-c5-15"),
            Some(KnownDeviceState::Disconnected)
        );

        // The receiver is unplugged.
        bridge.inner.write().await.detected = Some(vec![]);
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(
            state_of(&known, &native.device_id),
            Some(KnownDeviceState::Disconnected)
        );
    }

    #[tokio::test]
    async fn a_panel_reading_links_a_mouse_whatever_brand_its_dongle_scans_as() {
        // A Scyrox dongle shares 0x3554 and scans as Teevolution; the panel
        // reports the mouse as Scyrox. Neither brand nor name matches.
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let dongle = receiver("Teevolution:3554:f5f7", "SCYROX 8K Dongle", 0x3554, 0xf5f7);
        {
            let mut state = bridge.inner.write().await;
            remember_detected(&mut state.known, std::slice::from_ref(&dongle));
            state.detected = Some(vec![dongle.clone()]);
        }
        let via = panel_transport(&[(0x3554, 0xf5f7)], std::slice::from_ref(&dongle));
        assert_eq!(via.as_deref(), Some(dongle.device_id.as_str()));
        bridge
            .record_battery(BatteryReading {
                via,
                ..reading("Scyrox:Scyrox V8", "Scyrox V8", 80)
            })
            .await
            .unwrap();
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(known.len(), 1, "one row for the mouse: {known:?}");
        assert_eq!(
            state_of(&known, "Scyrox:Scyrox V8"),
            Some(KnownDeviceState::Connected)
        );
        // Bridge cannot read it itself, so a failed read says nothing about
        // whether it is asleep.
        let state = bridge.inner.read().await;
        assert!(unanswered_mice(state.known.devices(), &dongle.device_id, None).is_empty());
    }

    #[test]
    fn a_panel_reading_is_pinned_only_to_a_single_open_device() {
        let detected = [
            receiver("Logitech:375D35803234", "USB Receiver", 0x046d, 0xc54d),
            receiver("Teevolution:3554:f5f7", "SCYROX 8K Dongle", 0x3554, 0xf5f7),
        ];
        assert_eq!(
            panel_transport(&[(0x046d, 0xc54d)], &detected).as_deref(),
            Some("Logitech:375D35803234")
        );
        assert_eq!(
            panel_transport(&[(0x046d, 0xc54d), (0x3554, 0xf5f7)], &detected),
            None
        );
        assert_eq!(panel_transport(&[], &detected), None);
        assert_eq!(panel_transport(&[(0x1234, 0x5678)], &detected), None);
        // An open device the scan missed could be where the reading came from.
        assert_eq!(
            panel_transport(&[(0x046d, 0xc54d), (0x1234, 0x5678)], &detected),
            None
        );
    }

    #[test]
    fn a_native_read_goes_through_the_device_or_its_brand() {
        let detected = [receiver(
            "Logitech:375D35803234",
            "USB Receiver",
            0x046d,
            0xc54d,
        )];
        assert_eq!(
            read_through("Logitech:375D35803234", &detected).as_deref(),
            Some("Logitech:375D35803234")
        );
        // A profile's `<brand>:<model>` id: the reader opens that brand's device.
        assert_eq!(
            read_through("logitech:PRO X SUPERLIGHT 2c", &detected).as_deref(),
            Some("Logitech:375D35803234")
        );
        assert_eq!(read_through("Razer:Viper", &detected), None);
        // Two devices of the brand: the reader may open either, so no guess.
        let two = [
            receiver("Delux:3719C0531974", "R5 Ultra Mouse 2.4G", 0x373e, 0x0001),
            receiver("Delux:248a:fa02", "Wireless Receiver", 0x248a, 0xfa02),
        ];
        assert_eq!(read_through("Delux:Attack Shark R5 Ultra", &two), None);
        assert_eq!(read_through("Delux:248a:fa02", &two).as_deref(), None);
    }

    #[test]
    fn a_failed_profile_read_marks_the_mouse_behind_its_receiver() {
        // The profile names the mouse `Delux:…`; its readings were filed as
        // `Attack Shark:…` through the dongle.
        let mouse = KnownDevice {
            id: "Attack Shark:Attack Shark R5 Ultra".into(),
            name: "Attack Shark R5 Ultra".into(),
            via: Some("Delux:3719C0531974".into()),
            native: true,
            ..KnownDevice::default()
        };
        let known = [mouse.clone()];
        assert!(unanswered_mice(&known, "Delux:Attack Shark R5 Ultra", None).is_empty());
        assert_eq!(
            unanswered_mice(
                &known,
                "Delux:Attack Shark R5 Ultra",
                Some("Delux:3719C0531974")
            ),
            std::slice::from_ref(&mouse.id)
        );
    }

    #[tokio::test]
    async fn a_receiver_that_was_read_itself_is_not_forgotten_as_a_link() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        // A device with a reading of its own, which a later reading then
        // names as its link (a wrong link, or a device that is both).
        bridge
            .record_battery(reading("Logitech:375D35803234", "USB Receiver", 70))
            .await
            .unwrap();
        bridge
            .record_battery(BatteryReading {
                via: Some("Logitech:375D35803234".into()),
                native: true,
                ..reading("Logitech:G Pro", "G Pro", 60)
            })
            .await
            .unwrap();
        let state = bridge.inner.read().await;
        assert!(
            state
                .known
                .devices()
                .iter()
                .any(|device| device.id == "Logitech:375D35803234"),
            "a device with its own reading stays remembered"
        );
    }

    #[tokio::test]
    async fn whats_new_is_offered_after_an_update_once_and_never_on_a_first_install() {
        // A first install: nothing to announce, during or after the first run.
        let fresh = service(BridgeConfig::default());
        assert!(!fresh.snapshot().await.whats_new);
        fresh.acknowledge_tray_hint().await.unwrap();
        assert!(!fresh.snapshot().await.whats_new);

        // An earlier Bridge ran (hint shown) and never recorded these notes.
        let updated = service(BridgeConfig {
            tray_hint_shown: true,
            ..BridgeConfig::default()
        });
        assert!(updated.snapshot().await.whats_new);
        updated.acknowledge_whats_new().await.unwrap();
        assert!(!updated.snapshot().await.whats_new);

        // Seen for an older version only.
        let older = service(BridgeConfig {
            tray_hint_shown: true,
            whats_new_seen: Some("0.0.1".into()),
            ..BridgeConfig::default()
        });
        assert!(older.snapshot().await.whats_new);
    }

    #[tokio::test]
    async fn connected_follows_the_latest_scan_not_the_age_of_the_last_sighting() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        // Both were seen a moment ago.
        bridge
            .record_battery(reading("Logitech:G Pro", "G Pro", 60))
            .await
            .unwrap();
        bridge
            .record_battery(reading("Razer:Viper", "Viper", 80))
            .await
            .unwrap();
        // Before any scan the recent sighting counts as connected.
        let before = bridge.snapshot().await.known_devices;
        assert!(before.iter().all(|device| device.connected));

        // A scan finds only the Logitech, under its scan-shaped id.
        bridge.inner.write().await.detected = Some(vec![drivers::DetectedMouse {
            device_id: "Logitech:046d:c547".into(),
            name: "USB Receiver".into(),
            ..Default::default()
        }]);
        let after = bridge.snapshot().await.known_devices;
        let find = |id: &str| after.iter().find(|device| device.id == id).unwrap();
        assert!(find("Logitech:G Pro").connected, "matched by brand");
        assert!(!find("Razer:Viper").connected, "unplugged: not in the scan");
    }

    #[test]
    fn a_sighting_refreshes_the_covering_entry_and_keeps_its_name() {
        let path = temp_config_path();
        let mut known = DeviceStore::load(DeviceStore::path_for(&path));
        let old = devices::unix_now() - 3_600;
        remember_known(
            &mut known,
            KnownDevice {
                id: "Logitech:G Pro".into(),
                name: "G Pro".into(),
                last_seen: old,
                percent: Some(60),
                charging: Some(false),
                dpi: None,
                polling_rate_hz: None,
                switch_mode: None,
                ..Default::default()
            },
        );
        remember_detected(
            &mut known,
            &[drivers::DetectedMouse {
                device_id: "Logitech:046d:c547".into(),
                name: "USB Receiver".into(),
                ..Default::default()
            }],
        );
        assert_eq!(known.devices().len(), 1);
        let device = &known.devices()[0];
        assert_eq!(device.name, "G Pro");
        assert!(device.last_seen > old, "touched by the sighting");
        assert_eq!(device.percent, Some(60), "its reading is kept");
    }

    #[test]
    fn a_reading_is_filed_under_the_brand_its_model_name_starts_with() {
        // Discovery labels the R5 Ultra "Delux" (a shared vendor id); the
        // control panel files it under "Attack Shark".
        assert_eq!(
            canonical_battery_identity("Delux:3719C0531974", "Attack Shark R5 Ultra"),
            "Attack Shark:Attack Shark R5 Ultra"
        );
        // A name with no brand in front keeps the discovery brand.
        assert_eq!(
            canonical_battery_identity("Logitech:046d:c547", "PRO X SUPERLIGHT 2c"),
            "Logitech:PRO X SUPERLIGHT 2c"
        );
    }

    #[test]
    fn names_match_by_their_meaningful_words() {
        // The bus scan and the control panel name the same mouse differently.
        assert!(names_match("R5 Ultra Mouse 2.4G", "Attack Shark R5 Ultra"));
        assert!(names_match(
            "Attack Shark R5 Ultra",
            "Attack Shark R5 Ultra Mouse 2.4G"
        ));
        // Generic receiver names carry no model, so they never match by name.
        assert!(!names_match("USB Receiver", "PRO X SUPERLIGHT 2c"));
        // One shared word is not enough.
        assert!(!names_match("Pulsar X2", "Razer Viper X"));
        assert!(!names_match("Wooting 60HE+", "R5 Ultra Mouse 2.4G"));
    }

    #[tokio::test]
    async fn one_mouse_seen_under_two_brands_is_one_connected_entry() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let scan = drivers::DetectedMouse {
            device_id: "Delux:3719C0531974".into(),
            name: "R5 Ultra Mouse 2.4G".into(),
            ..Default::default()
        };
        // The bus scan finds it first, as "Delux".
        {
            let mut state = bridge.inner.write().await;
            remember_detected(&mut state.known, std::slice::from_ref(&scan));
            state.detected = Some(vec![scan.clone()]);
        }
        assert_eq!(bridge.snapshot().await.known_devices.len(), 1);

        // Then the control panel reports it as "Attack Shark".
        bridge
            .record_battery(reading(
                "Attack Shark:Attack Shark R5 Ultra",
                "Attack Shark R5 Ultra",
                66,
            ))
            .await
            .unwrap();
        let known = bridge.snapshot().await.known_devices;
        assert_eq!(known.len(), 1, "the scan-shaped entry is absorbed");
        assert_eq!(known[0].id, "Attack Shark:Attack Shark R5 Ultra");
        assert_eq!(known[0].percent, Some(66));
        assert!(known[0].connected, "the scan still sees it");

        // Later scans refresh that entry instead of adding the scan id back.
        {
            let mut state = bridge.inner.write().await;
            remember_detected(&mut state.known, std::slice::from_ref(&scan));
        }
        assert_eq!(bridge.snapshot().await.known_devices.len(), 1);
    }

    fn shark(name: &str, percent: u8, native: bool) -> BatteryReading {
        BatteryReading {
            via: Some("Attack Shark:1d57:fa60".into()),
            native,
            ..reading(&format!("Attack Shark:{name}"), name, percent)
        }
    }

    async fn rows(bridge: &BridgeService) -> (Vec<(String, Option<u8>)>, Vec<String>) {
        let snapshot = bridge.snapshot().await;
        (
            snapshot
                .known_devices
                .into_iter()
                .map(|device| (device.name, device.percent))
                .collect(),
            snapshot
                .batteries
                .into_iter()
                .map(|battery| battery.device_name)
                .collect(),
        )
    }

    #[tokio::test]
    async fn an_attack_shark_mouse_keeps_one_row_and_one_alert_while_its_model_is_found_out() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut alerts = 0;
        for (name, native) in [
            ("Attack Shark R1", true),
            (UNIDENTIFIED_SHARK, false),
            ("Attack Shark X3", false),
            ("Attack Shark R1", true),
            (UNIDENTIFIED_SHARK, true),
            ("Attack Shark X3", false),
        ] {
            alerts += usize::from(bridge.record_battery(shark(name, 5, native)).await.unwrap());
        }
        assert_eq!(alerts, 1);
        assert_eq!(
            rows(&bridge).await,
            (
                vec![("Attack Shark X3".to_owned(), Some(5))],
                vec!["Attack Shark X3".to_owned()]
            )
        );
    }

    #[tokio::test]
    async fn an_unidentified_attack_shark_mouse_is_not_taken_for_an_x11() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        for (name, percent) in [
            ("Attack Shark X11", 80),
            (UNIDENTIFIED_SHARK, 10),
            ("Attack Shark X6", 10),
        ] {
            bridge
                .record_battery(shark(name, percent, false))
                .await
                .unwrap();
        }
        let (mut known, _) = rows(&bridge).await;
        known.sort();
        assert_eq!(
            known,
            [
                ("Attack Shark X11".to_owned(), Some(80)),
                ("Attack Shark X6".to_owned(), Some(10))
            ]
        );
    }

    #[tokio::test]
    async fn an_attack_shark_mouse_on_another_receiver_keeps_its_own_row() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        for (name, via) in [("Attack Shark R1", "one"), ("Attack Shark X3", "two")] {
            bridge
                .record_battery(BatteryReading {
                    via: Some(via.into()),
                    ..shark(name, 60, false)
                })
                .await
                .unwrap();
        }
        assert_eq!(bridge.snapshot().await.known_devices.len(), 2);
    }

    #[tokio::test]
    async fn two_mice_with_similar_names_keep_their_own_battery() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        for id in ["Bluetooth:one", "Bluetooth:two"] {
            bridge
                .record_battery(reading(id, "MX Master 3S", 60))
                .await
                .unwrap();
        }
        assert_eq!(bridge.snapshot().await.batteries.len(), 2);
    }

    #[tokio::test]
    async fn an_identified_attack_shark_mouse_keeps_its_battery_under_an_old_profile_name() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        bridge
            .record_battery(shark("Attack Shark X3", 10, false))
            .await
            .unwrap();
        let mut state = bridge.inner.write().await;
        for entry in state.battery.values_mut() {
            entry.updated_at = Instant::now() - BATTERY_STALE_AFTER - Duration::from_secs(1);
        }
        let profiled = [(format!("Attack Shark:{SHARK_R1}"), SHARK_R1.to_owned())];
        prune_batteries(&mut state.battery, &profiled);
        assert_eq!(state.battery.len(), 1);
        prune_batteries(&mut state.battery, &[]);
        assert!(state.battery.is_empty());
    }

    #[tokio::test]
    async fn settings_without_a_battery_do_not_add_a_second_attack_shark_row() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut alerts = 0;
        for _ in 0..3 {
            for (name, native) in [("Attack Shark X3", false), (SHARK_R1, true)] {
                alerts += usize::from(bridge.record_battery(shark(name, 9, native)).await.unwrap());
                bridge
                    .record_native_settings(KnownDevice {
                        id: format!("Attack Shark:{SHARK_R1}"),
                        name: SHARK_R1.into(),
                        dpi: Some(1600),
                        via: Some("Attack Shark:1d57:fa60".into()),
                        native: true,
                        ..KnownDevice::default()
                    })
                    .await;
            }
        }
        assert_eq!(alerts, 1);
        assert_eq!(
            rows(&bridge).await.0,
            [("Attack Shark X3".to_owned(), Some(9))]
        );
    }

    #[tokio::test]
    async fn a_real_r1_keeps_its_row_next_to_an_x3() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut alerts = 0;
        for (name, percent, native) in [
            ("Attack Shark X3", 91, false),
            (SHARK_R1, 8, false),
            ("Attack Shark X3", 90, false),
            (SHARK_R1, 7, true),
            (SHARK_R1, 7, false),
        ] {
            alerts += usize::from(
                bridge
                    .record_battery(shark(name, percent, native))
                    .await
                    .unwrap(),
            );
        }
        let (mut known, _) = rows(&bridge).await;
        known.sort();
        assert_eq!(alerts, 1);
        assert_eq!(
            known,
            [
                (SHARK_R1.to_owned(), Some(7)),
                ("Attack Shark X3".to_owned(), Some(90))
            ]
        );
    }

    #[tokio::test]
    async fn an_attack_shark_mouse_keeps_one_row_when_its_receiver_is_unknown() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut alerts = 0;
        for _ in 0..3 {
            for (name, native) in [(SHARK_R1, true), ("Attack Shark X3", false)] {
                let via = (!native).then(|| "Attack Shark:1d57:fa60".to_owned());
                alerts += usize::from(
                    bridge
                        .record_battery(BatteryReading {
                            via,
                            ..shark(name, 9, native)
                        })
                        .await
                        .unwrap(),
                );
            }
        }
        assert_eq!(alerts, 1);
        assert_eq!(
            rows(&bridge).await.0,
            [("Attack Shark X3".to_owned(), Some(9))]
        );
    }

    #[tokio::test]
    async fn an_unclear_reading_does_not_touch_either_of_two_attack_shark_mice() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        for (name, percent) in [("Attack Shark X3", 90), ("Attack Shark X6", 80)] {
            bridge
                .record_battery(shark(name, percent, false))
                .await
                .unwrap();
        }
        let mut alerts = 0;
        for _ in 0..5 {
            for (name, native) in [
                (UNIDENTIFIED_SHARK, false),
                ("Attack Shark X3", false),
                (SHARK_R1, true),
            ] {
                alerts += usize::from(bridge.record_battery(shark(name, 8, native)).await.unwrap());
            }
        }
        let (known, _) = rows(&bridge).await;
        assert_eq!(alerts, 2);
        assert!(known.contains(&("Attack Shark X6".to_owned(), Some(80))));
        assert!(keeps_shark_row(&bridge, "Attack Shark X3").await);
        assert!(!keeps_shark_row(&bridge, "2.4G Wireless Device").await);
    }

    #[tokio::test]
    async fn opening_a_second_attack_shark_mouse_leaves_the_battery_of_the_first_alone() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut alerts = Vec::new();
        for (name, percent) in [
            ("Attack Shark X3", 90),
            (UNIDENTIFIED_SHARK, 12),
            ("Attack Shark R1", 12),
        ] {
            if bridge
                .record_battery(shark(name, percent, false))
                .await
                .unwrap()
            {
                alerts.push(name);
            }
        }
        let (mut known, _) = rows(&bridge).await;
        known.sort();
        assert_eq!(alerts, ["Attack Shark R1"]);
        assert_eq!(
            known,
            [
                ("Attack Shark R1".to_owned(), Some(12)),
                ("Attack Shark X3".to_owned(), Some(90))
            ]
        );
    }

    #[tokio::test]
    async fn an_attack_shark_mouse_that_never_tells_its_model_still_raises_the_alert() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let send = async |name, percent, native| {
            let reading = shark(name, percent, native);
            bridge.record_battery(reading).await.unwrap()
        };
        assert!(!send("Attack Shark X3", 90, false).await);
        assert!(!send(UNIDENTIFIED_SHARK, 12, false).await);
        assert_eq!(rows(&bridge).await.0.len(), 1);
        bridge.inner.write().await.unnamed_shark_since = Some(Instant::now() - SHARK_NAME_WAIT);
        assert!(send(UNIDENTIFIED_SHARK, 11, false).await);
        let (mut known, _) = rows(&bridge).await;
        known.sort();
        assert_eq!(
            known,
            [
                ("Attack Shark X3".to_owned(), Some(90)),
                (UNIDENTIFIED_SHARK.to_owned(), Some(11))
            ]
        );
        assert!(!send(SHARK_R1, 10, true).await);
        assert_eq!(
            rows(&bridge).await.0,
            [("Attack Shark X3".to_owned(), Some(10))]
        );
        assert!(bridge.inner.read().await.unnamed_shark_since.is_none());
    }

    #[tokio::test]
    async fn other_mice_do_not_hold_back_the_alert_of_an_unidentified_attack_shark_mouse() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let send = async |reading| bridge.record_battery(reading).await.unwrap();
        send(shark("Attack Shark X3", 90, false)).await;
        assert!(!send(shark(UNIDENTIFIED_SHARK, 12, false)).await);
        bridge.inner.write().await.unnamed_shark_since = Some(Instant::now() - SHARK_NAME_WAIT);
        let mut other = shark("G502", 80, false);
        other.device_id = "Logitech:G502".into();
        send(other).await;
        assert!(send(shark(UNIDENTIFIED_SHARK, 11, false)).await);
    }

    #[tokio::test]
    async fn a_renamed_attack_shark_mouse_is_still_one_bridge_reads_itself() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        for (name, native) in [(SHARK_R1, true), ("Attack Shark X3", false)] {
            let reading = shark(name, 50, native);
            bridge.record_battery(reading).await.unwrap();
        }
        let state = bridge.inner.read().await;
        let known: Vec<_> = state
            .known
            .devices()
            .iter()
            .map(|device| (device.name.as_str(), device.native))
            .collect();
        assert_eq!(known, [("Attack Shark X3", true)]);
    }

    #[tokio::test]
    async fn settings_read_under_the_new_name_replace_the_old_row() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let settings = |name: &str, dpi| KnownDevice {
            id: format!("Attack Shark:{name}"),
            name: name.to_owned(),
            last_seen: devices::unix_now(),
            percent: None,
            charging: None,
            dpi: Some(dpi),
            polling_rate_hz: None,
            switch_mode: None,
            via: None,
            native: true,
            identified: false,
        };
        bridge.record_native_settings(settings(SHARK_R1, 800)).await;
        bridge
            .record_native_settings(settings("Attack Shark X3", 900))
            .await;
        bridge
            .record_native_settings(settings(SHARK_R1, 1000))
            .await;
        let state = bridge.inner.read().await;
        let known: Vec<_> = state
            .known
            .devices()
            .iter()
            .map(|device| (device.name.as_str(), device.dpi))
            .collect();
        assert_eq!(known, [("Attack Shark X3", Some(1000))]);
    }

    #[tokio::test]
    async fn an_attack_shark_mouse_on_bluetooth_is_not_the_one_on_the_receiver() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut bluetooth = shark(SHARK_R1, 40, true);
        bluetooth.device_id = "Bluetooth:AA".into();
        for reading in [
            bluetooth.clone(),
            shark("Attack Shark X3", 90, false),
            bluetooth,
            shark(SHARK_R1, 89, true),
        ] {
            bridge.record_battery(reading).await.unwrap();
        }
        let (mut known, _) = rows(&bridge).await;
        known.sort();
        assert_eq!(
            known,
            [
                (SHARK_R1.to_owned(), Some(40)),
                ("Attack Shark X3".to_owned(), Some(89))
            ]
        );
    }

    #[tokio::test]
    async fn merging_two_rows_of_an_attack_shark_mouse_keeps_the_newer_battery_level() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        for (name, percent, dpi) in [("Attack Shark X3", 90, 1600), (UNIDENTIFIED_SHARK, 11, 0)] {
            bridge.inner.write().await.unnamed_shark_since = Some(Instant::now() - SHARK_NAME_WAIT);
            let mut reading = shark(name, percent, false);
            reading.dpi = Some(dpi);
            bridge.record_battery(reading).await.unwrap();
        }
        {
            let mut state = bridge.inner.write().await;
            let mut x3 = state.known.devices()[0].clone();
            assert_eq!(x3.name, "Attack Shark X3");
            x3.last_seen -= 60;
            state.known.forget(&x3.id);
            state.known.remember(x3);
        }
        bridge
            .record_native_settings(KnownDevice {
                id: "Attack Shark:Attack Shark R1".into(),
                name: SHARK_R1.into(),
                last_seen: devices::unix_now(),
                percent: None,
                charging: None,
                dpi: None,
                polling_rate_hz: Some(1000),
                switch_mode: None,
                via: None,
                native: true,
                identified: false,
            })
            .await;
        let state = bridge.inner.read().await;
        let live: Vec<_> = state
            .battery
            .values()
            .map(|entry| {
                (
                    entry.device_name.as_str(),
                    entry.percent,
                    entry.last_alert.is_some(),
                )
            })
            .collect();
        assert_eq!(live, [("Attack Shark X3", 11, true)]);
        let entry = state.battery.values().next().unwrap();
        let levels: Vec<_> = entry.history.iter().map(|(_, percent)| *percent).collect();
        assert_eq!((entry.dpi, levels), (Some(1600), vec![90, 11]));
        assert_eq!(state.known.devices()[0].dpi, Some(1600));
        let known: Vec<_> = state
            .known
            .devices()
            .iter()
            .map(|device| (device.name.as_str(), device.percent, device.polling_rate_hz))
            .collect();
        assert_eq!(known, [("Attack Shark X3", Some(11), Some(1000))]);
    }

    #[tokio::test]
    async fn an_attack_shark_mouse_back_from_bluetooth_keeps_its_name_and_alert() {
        let bridge = BridgeService::new(BridgeConfig::default(), temp_config_path());
        let mut bluetooth = shark("Attack Shark X3", 60, true);
        bluetooth.device_id = "Bluetooth:AA".into();
        let mut alerts = Vec::new();
        for reading in [
            shark("Attack Shark X3", 12, false),
            bluetooth,
            shark(UNIDENTIFIED_SHARK, 11, true),
        ] {
            alerts.push(bridge.record_battery(reading).await.unwrap());
        }
        assert_eq!(alerts, [true, false, false]);
        let (known, _) = rows(&bridge).await;
        assert_eq!(known, [("Attack Shark X3".to_owned(), Some(11))]);
    }

    #[test]
    fn a_native_read_does_not_rename_an_identified_attack_shark_mouse() {
        for (reported, saved, former) in [
            (UNIDENTIFIED_SHARK, "Attack Shark R1", true),
            (UNIDENTIFIED_SHARK, "Attack Shark X3", true),
            ("Attack Shark R1", "Attack Shark X6", true),
            ("Attack Shark R1", "Attack Shark R1", false),
            ("Attack Shark X3", "Attack Shark R1", false),
            ("Attack Shark X11", "Attack Shark X3", false),
            (UNIDENTIFIED_SHARK, "2.4G Wireless Device", false),
        ] {
            assert_eq!(is_former_shark_name(reported, saved), former);
        }
    }

    fn battery_entry(age: Duration) -> BatteryState {
        BatteryState {
            last_alert: None,
            device_name: "Mouse".into(),
            percent: 50,
            charging: false,
            dpi: None,
            polling_rate_hz: None,
            switch_mode: None,
            updated_at: Instant::now() - age,
            history: VecDeque::new(),
        }
    }

    fn history(minutes_ago_percent: &[(u64, u8)]) -> VecDeque<(Instant, u8)> {
        let now = Instant::now();
        minutes_ago_percent
            .iter()
            .map(|(minutes_ago, percent)| (now - Duration::from_secs(minutes_ago * 60), *percent))
            .collect()
    }

    #[test]
    fn a_steady_drain_estimates_time_to_empty() {
        let samples = history(&[(60, 50), (30, 48), (0, 45)]);
        assert_eq!(estimate_minutes_remaining(&samples, 45, false), Some(540));
    }

    #[test]
    fn a_steady_charge_estimates_time_to_full() {
        let samples = history(&[(60, 20), (0, 80)]);
        assert_eq!(estimate_minutes_remaining(&samples, 80, true), Some(20));
    }

    #[test]
    fn a_flat_level_has_no_estimate() {
        let samples = history(&[(60, 50), (0, 50)]);
        assert_eq!(estimate_minutes_remaining(&samples, 50, false), None);
    }

    #[test]
    fn too_little_history_has_no_estimate() {
        let samples = history(&[(10, 50), (0, 45)]);
        assert_eq!(estimate_minutes_remaining(&samples, 45, false), None);
    }

    #[test]
    fn samples_outside_the_trend_window_are_ignored() {
        let samples = history(&[(10 * 60, 50), (0, 45)]);
        assert_eq!(estimate_minutes_remaining(&samples, 45, false), None);
    }

    #[test]
    fn an_estimate_past_two_days_is_noise() {
        let samples = history(&[(60, 50), (0, 49)]);
        assert_eq!(estimate_minutes_remaining(&samples, 49, false), None);
    }

    #[test]
    fn prune_evicts_old_entries_and_unknown_stale_ones() {
        let mut battery = HashMap::new();
        battery.insert("fresh-unknown".to_string(), battery_entry(Duration::ZERO));
        battery.insert(
            "stale-known".to_string(),
            battery_entry(BATTERY_STALE_AFTER),
        );
        battery.insert(
            "stale-unknown".to_string(),
            battery_entry(BATTERY_STALE_AFTER),
        );
        battery.insert(
            "ancient-known".to_string(),
            battery_entry(BATTERY_EVICT_AFTER),
        );
        let known = vec![
            ("stale-known".to_string(), "Mouse".to_string()),
            ("ancient-known".to_string(), "Mouse".to_string()),
        ];

        prune_batteries(&mut battery, &known);

        let mut kept = battery.keys().cloned().collect::<Vec<_>>();
        kept.sort();
        assert_eq!(kept, ["fresh-unknown", "stale-known"]);
    }

    #[tokio::test]
    async fn forgetting_a_battery_removes_only_that_device() {
        let bridge = service(BridgeConfig::default());
        for id in ["a", "b"] {
            bridge
                .record_battery(BatteryReading {
                    device_id: id.into(),
                    device_name: id.into(),
                    percent: 80,
                    charging: false,
                    dpi: None,
                    polling_rate_hz: None,
                    switch_mode: None,
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        assert!(bridge.forget_battery("a").await);
        assert!(!bridge.forget_battery("a").await);
        let ids = bridge
            .snapshot()
            .await
            .batteries
            .into_iter()
            .map(|battery| battery.device_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["b"]);
    }

    #[test]
    fn application_picker_only_accepts_catalog_games() {
        let games = vec![GameConfig {
            name: "Counter-Strike 2".into(),
            executables: vec!["cs2.exe".into()],
        }];
        let application = |name: &str, executable: &str| ApplicationInfo {
            name: name.into(),
            executable: executable.into(),
            path: executable.into(),
            foreground: false,
            icon_id: "icon".into(),
        };

        assert!(is_registered_game(
            &application("Counter-Strike 2", "cs2"),
            &games
        ));
        assert!(is_registered_game(
            &application("Counter-Strike 2", "cs2.exe"),
            &games
        ));
        assert!(!is_registered_game(
            &application("Google Chrome", "chrome.exe"),
            &games
        ));
    }

    #[test]
    fn running_applications_include_unregistered_apps() {
        let games = vec![GameConfig {
            name: "Counter-Strike 2".into(),
            executables: vec!["cs2.exe".into()],
        }];
        let application = |name: &str, executable: &str| ApplicationInfo {
            name: name.into(),
            executable: executable.into(),
            path: executable.into(),
            foreground: false,
            icon_id: executable.into(),
        };
        let running = vec![
            application("Counter-Strike 2", "cs2.exe"),
            application("Some New Game", "newgame.exe"),
        ];

        let registered = registered_applications(&running, &games);

        assert_eq!(registered, vec![running[0].clone()]);
        assert!(running.iter().any(|app| app.executable == "newgame.exe"));
        assert!(!registered.iter().any(|app| app.executable == "newgame.exe"));
    }

    #[test]
    fn application_icons_are_pruned_to_running_applications() {
        let running = vec![ApplicationInfo {
            name: "Some New Game".into(),
            executable: "newgame.exe".into(),
            path: "newgame.exe".into(),
            foreground: true,
            icon_id: "running".into(),
        }];
        let mut icons = HashMap::from([
            ("running".to_string(), Some(vec![1])),
            ("closed".to_string(), None),
        ]);

        prune_application_icons(&mut icons, &running, &[]);

        assert_eq!(icons.len(), 1);
        assert!(icons.contains_key("running"));
    }

    #[test]
    fn a_saved_local_application_keeps_its_icon_while_closed() {
        let saved: LocalApplication = serde_json::from_value(serde_json::json!({"id":"local:editor","name":"Editor","executable":"Editor.exe","path":"C:\\Apps\\Editor.exe","kind":"app"})).unwrap();
        let saved_icon = applications::icon_id(&saved.path);
        let mut icons = HashMap::from([
            (saved_icon.clone(), Some(vec![1])),
            ("closed".to_string(), Some(vec![2])),
        ]);

        prune_application_icons(&mut icons, &[], &[saved]);

        assert_eq!(icons.len(), 1);
        assert!(icons.contains_key(&saved_icon));
    }

    fn saved_editor() -> LocalApplication {
        serde_json::from_value(serde_json::json!({"id":"local:editor","name":"Editor","executable":"Editor.exe","path":"C:\\Missing\\Editor.exe","kind":"app"})).unwrap()
    }

    #[tokio::test]
    async fn removing_a_saved_application_drops_its_cached_icon() {
        let saved = saved_editor();
        let icon_id = applications::icon_id(&saved.path);
        let path =
            std::env::temp_dir().join(format!("openmouse-icon-test-{}.json", std::process::id()));
        let bridge = BridgeService::new(
            BridgeConfig {
                local_applications: vec![saved],
                ..BridgeConfig::default()
            },
            path.clone(),
        );
        bridge
            .inner
            .write()
            .await
            .application_icons
            .insert(icon_id.clone(), Some(vec![1]));
        assert_eq!(bridge.application_icon(&icon_id).await, Some(vec![1]));

        bridge.replace_local_applications(Vec::new()).await.unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(
            !bridge
                .inner
                .read()
                .await
                .application_icons
                .contains_key(&icon_id)
        );
        assert_eq!(bridge.application_icon(&icon_id).await, None);
    }

    #[tokio::test]
    async fn a_failed_icon_extraction_is_not_cached() {
        let saved = saved_editor();
        let icon_id = applications::icon_id(&saved.path);
        let bridge = service(BridgeConfig {
            local_applications: vec![saved],
            ..BridgeConfig::default()
        });

        assert_eq!(
            bridge.application_icon(&icon_id).await,
            None,
            "the path does not exist"
        );
        assert!(
            !bridge
                .inner
                .read()
                .await
                .application_icons
                .contains_key(&icon_id)
        );
    }

    #[tokio::test]
    async fn client_is_connected_only_after_a_heartbeat() {
        let bridge = service(BridgeConfig::default());
        assert!(!bridge.snapshot().await.client_connected);

        bridge.record_client_heartbeat().await;

        assert!(bridge.snapshot().await.client_connected);
    }

    #[tokio::test]
    async fn the_mode_flips_to_live_when_the_panel_handshakes() {
        let bridge = service(BridgeConfig::default());
        assert_eq!(bridge.snapshot().await.device_mode, "onboard");

        let monitored = bridge.clone();
        monitored.start_mode_monitor();
        bridge.record_client_heartbeat().await;
        // The mode monitor ticks every second; give it a beat to spot the
        // handshake and flip the mode.
        tokio::time::sleep(Duration::from_millis(1400)).await;

        assert_eq!(bridge.snapshot().await.device_mode, "live");
        assert!(bridge.snapshot().await.hybrid_mode);
    }

    #[test]
    fn the_discovered_battery_id_becomes_the_panel_style_id() {
        // The panel reports `<brand>:<model>`; discovery's descriptor tail
        // (a LIGHTSPEED receiver) must canonicalize onto that id so the
        // same mouse never appears as two rows.
        assert_eq!(
            canonical_battery_identity("Logitech:046d:c547", "PRO X SUPERLIGHT 2 SE"),
            "Logitech:PRO X SUPERLIGHT 2 SE"
        );
        // Brands with no model name keep their discovered id.
        assert_eq!(
            canonical_battery_identity("Logitech:046d:c547", ""),
            "Logitech:"
        );
    }

    #[test]
    fn discovered_mice_fill_the_gap_without_shadowing_profiled_devices() {
        let detected = |device_id: &str, name: &str| drivers::DetectedMouse {
            device_id: device_id.into(),
            name: name.into(),
            ..Default::default()
        };
        // No profiles: every discovered mouse is polled.
        assert_eq!(
            merge_detected_mice(
                Vec::new(),
                &[detected("Pulsar:0d1f0200", "Pulsar X2 CrazyLight")]
            ),
            vec![(
                "Pulsar:0d1f0200".to_owned(),
                "Pulsar X2 CrazyLight".to_owned()
            )]
        );
        // A profile already names the brand: discovery adds nothing, so the
        // same physical mouse is never reported under two ids.
        assert_eq!(
            merge_detected_mice(
                vec![("Pulsar:X2 CrazyLight".to_owned(), "X2".to_owned())],
                &[detected("Pulsar:0d1f0200", "Pulsar X2 CrazyLight")]
            ),
            vec![("Pulsar:X2 CrazyLight".to_owned(), "X2".to_owned())]
        );
        // Bluetooth mice are told apart by address, not merged by brand.
        assert_eq!(
            merge_detected_mice(
                vec![("Bluetooth:AA".to_owned(), "R8".to_owned())],
                &[
                    detected("Bluetooth:AA", "R8"),
                    detected("Bluetooth:BB", "MX Anywhere"),
                    detected("Bluetooth:CC", "Pebble")
                ]
            ),
            vec![
                ("Bluetooth:AA".to_owned(), "R8".to_owned()),
                ("Bluetooth:BB".to_owned(), "MX Anywhere".to_owned()),
                ("Bluetooth:CC".to_owned(), "Pebble".to_owned())
            ]
        );
        // Brand matching is case-insensitive; other brands still merge.
        assert_eq!(
            merge_detected_mice(
                vec![("pulsar:X2".to_owned(), "X2".to_owned())],
                &[
                    detected("Pulsar:0d1f0200", "Pulsar X2 CrazyLight"),
                    detected("Delux:M800", "Delux M800")
                ]
            ),
            vec![
                ("pulsar:X2".to_owned(), "X2".to_owned()),
                ("Delux:M800".to_owned(), "Delux M800".to_owned())
            ]
        );
    }
}
