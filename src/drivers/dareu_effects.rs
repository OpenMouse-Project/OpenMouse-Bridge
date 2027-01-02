use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use hidapi::HidDevice;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

const DAREU_VID: u16 = 0x260D;
const DAREU_WIRED_PID: u16 = 0x0046;
const DAREU_DONGLE_PID: u16 = 0x0042;
const DAREU_USAGE_PAGE: u16 = 0x000C;
const DAREU_USAGE: u16 = 0x0001;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DareuCustomFrame {
    #[serde(default = "default_frame_ms")]
    pub duration_ms: u32,
    pub grid: [[[u8; 3]; 15]; 6],
}

fn default_frame_ms() -> u32 {
    300
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DareuLiveEffectRequest {
    pub mode: String,
    #[serde(default = "default_color")]
    pub color: [u8; 3],
    #[serde(default = "default_brightness")]
    pub brightness: u8,
    #[serde(default = "default_speed")]
    pub speed: u8,
    #[serde(default)]
    pub profile_id: Option<u8>,
    #[serde(default)]
    pub custom_grid: Option<[[[u8; 3]; 15]; 6]>,
    #[serde(default)]
    pub custom_frames: Vec<DareuCustomFrame>,
    #[serde(default)]
    pub custom_fade: bool,
}

fn default_color() -> [u8; 3] {
    [255, 34, 85]
}

fn default_brightness() -> u8 {
    100
}

fn default_speed() -> u8 {
    2
}

struct SharedEffectState {
    config: DareuLiveEffectRequest,
    generation: u64,
}

static STATE: OnceLock<Mutex<SharedEffectState>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
static WORKER_SPAWNED: AtomicBool = AtomicBool::new(false);
static GEN_COUNTER: AtomicU64 = AtomicU64::new(0);
static PAUSE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Temporarily yields the Dareu HID channel so WebSocket `open` / `0x0/0x80`
/// handshakes from OpenMouse web never collide with background effect streaming.
/// Returns `true` if the background effect worker was active.
pub fn pause_for_ms(ms: u64) -> bool {
    let was_running = RUNNING.load(Ordering::SeqCst);
    if was_running {
        PAUSE_UNTIL_MS.store(epoch_ms().saturating_add(ms), Ordering::SeqCst);
    }
    was_running
}

fn state_lock() -> &'static Mutex<SharedEffectState> {
    STATE.get_or_init(|| {
        Mutex::new(SharedEffectState {
            config: DareuLiveEffectRequest {
                mode: "off".to_string(),
                color: default_color(),
                brightness: 100,
                speed: 2,
                profile_id: Some(1),
                custom_grid: None,
                custom_frames: Vec::new(),
                custom_fade: false,
            },
            generation: 0,
        })
    })
}

pub fn current_live_effect() -> DareuLiveEffectRequest {
    state_lock().lock().unwrap().config.clone()
}

pub fn set_live_effect(req: DareuLiveEffectRequest) {
    let mode_lower = req.mode.to_ascii_lowercase();
    let active = !matches!(mode_lower.as_str(), "" | "off" | "manual");
    info!(mode = %req.mode, brightness = req.brightness, speed = req.speed, active, "dareu_effects: set_live_effect");
    let generation = GEN_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut guard = state_lock().lock().unwrap();
        guard.config = req;
        guard.generation = generation;
        RUNNING.store(active, Ordering::SeqCst);
    }

    if active
        && WORKER_SPAWNED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        std::thread::Builder::new()
            .name("dareu-live-effect".into())
            .spawn(worker_loop)
            .ok();
    }
}

fn open_dareu_candidates() -> Vec<(HidDevice, bool)> {
    let Ok(api) = crate::hid::new_api() else {
        return Vec::new();
    };
    let mut wired = Vec::new();
    let mut dongle = Vec::new();
    for info in api.device_list() {
        if info.vendor_id() != DAREU_VID {
            continue;
        }
        let pid = info.product_id();
        if (pid == DAREU_WIRED_PID || pid == DAREU_DONGLE_PID)
            && info.usage_page() == DAREU_USAGE_PAGE
            && info.usage() == DAREU_USAGE
            && let Ok(dev) = info.open_device(&api)
        {
            if pid == DAREU_WIRED_PID {
                wired.push((dev, false));
            } else {
                dongle.push((dev, true));
            }
        }
    }
    wired.extend(dongle);
    wired
}

fn transact_dareu(
    dev: &HidDevice,
    target: u8,
    is_dongle: bool,
    size: u8,
    class: u8,
    cmd: u8,
    profile_id: u8,
) -> Option<[u8; 64]> {
    let mut pkt = [0u8; 64];
    pkt[0] = target;
    pkt[1] = size;
    pkt[2] = class;
    pkt[3] = cmd;
    pkt[4] = profile_id;
    let mut buf = [0u8; 65];
    buf[0] = 0x00;
    buf[1..65].copy_from_slice(&pkt);
    if dev.send_feature_report(&buf).is_err() {
        return None;
    }
    std::thread::sleep(Duration::from_millis(if is_dongle { 45 } else { 6 }));
    let mut rx = [0u8; 65];
    let expected_cmd = cmd & 0x7F;
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(if is_dongle { 15 } else { 5 }));
        rx[0] = 0x00;
        match dev.get_feature_report(&mut rx) {
            Ok(n) => {
                let slice = if n >= 65 { &rx[1..65] } else { &rx[..n] };
                if slice.len() >= 8
                    && (slice[0] & 0x0F) == 2
                    && slice[2] == class
                    && (slice[3] & 0x7F) == expected_cmd
                {
                    let mut out = [0u8; 64];
                    out.copy_from_slice(&slice[..64]);
                    return Some(out);
                }
            }
            Err(_) => return None,
        }
    }
    None
}

pub fn handles_device_id(device_id: &str) -> bool {
    device_id.eq_ignore_ascii_case("dareu:ek75-pro")
        || device_id.eq_ignore_ascii_case("dareu:Dareu EK75 PRO")
        || device_id.eq_ignore_ascii_case("dareu:260d:0046")
        || device_id.eq_ignore_ascii_case("dareu:260d:0042")
}

pub fn add_detected_keyboards(mice: &mut Vec<super::DetectedMouse>) {
    let Ok(api) = crate::hid::new_api() else {
        return;
    };
    let mut has_wired = false;
    let mut has_dongle = false;
    for info in api.device_list() {
        if info.vendor_id() != DAREU_VID
            || info.usage_page() != DAREU_USAGE_PAGE
            || info.usage() != DAREU_USAGE
        {
            continue;
        }
        if info.product_id() == DAREU_WIRED_PID {
            has_wired = true;
        } else if info.product_id() == DAREU_DONGLE_PID {
            has_dongle = true;
        }
    }
    if has_wired || has_dongle {
        mice.push(super::DetectedMouse {
            device_id: "dareu:ek75-pro".to_string(),
            name: "Dareu EK75 PRO".to_string(),
            vendor_id: DAREU_VID,
            product_id: if has_wired {
                DAREU_WIRED_PID
            } else {
                DAREU_DONGLE_PID
            },
        });
    }
}

pub fn read_keyboard_status() -> anyhow::Result<Option<super::NativeStatus>> {
    if RUNNING.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let candidates = open_dareu_candidates();
    if candidates.is_empty() {
        return Ok(None);
    }
    for (dev, is_dongle) in candidates {
        let target = if is_dongle {
            let Some(conn) = transact_dareu(&dev, 0, true, 7, 0, 0xA0, 0) else {
                continue;
            };
            let count = conn[6] as usize;
            let mut found_slot: Option<u8> = None;
            for i in 0..count {
                let pos = 7 + i * 3;
                if pos + 2 >= conn.len() {
                    break;
                }
                if conn[pos] == 1 {
                    let pid = ((conn[pos + 1] as u16) << 8) | (conn[pos + 2] as u16);
                    if pid == DAREU_WIRED_PID {
                        found_slot = Some(((i + 1) as u8) << 4);
                        break;
                    }
                }
            }
            let Some(slot) = found_slot else {
                continue;
            };
            slot
        } else {
            if transact_dareu(&dev, 0, false, 0, 0, 0x80, 0).is_none() {
                continue;
            }
            0
        };

        let Some(bat) = transact_dareu(&dev, target, is_dongle, 3, 7, 0x80, 0) else {
            continue;
        };
        let charging = bat[6] == 1 || !is_dongle;
        let percent = bat[7].min(100);
        let polling_rate_hz =
            transact_dareu(&dev, target, is_dongle, 2, 0, 0x84, 1).and_then(|p| match p[7] {
                1 => Some(1000),
                2 => Some(500),
                4 => Some(250),
                8 => Some(125),
                _ => None,
            });
        let mode_label = if is_dongle { "2.4G" } else { "Wired" };
        return Ok(Some(super::NativeStatus {
            battery: Some(super::NativeBattery {
                percent,
                charging,
                reported_name: Some("Dareu EK75 PRO".to_string()),
            }),
            dpi: None,
            polling_rate_hz,
            switch_mode: Some(mode_label.to_string()),
        }));
    }
    Err(anyhow::anyhow!("Dareu EK75 PRO did not answer (asleep)"))
}

fn send_feature(dev: &HidDevice, payload64: &[u8; 64]) -> bool {
    let mut buf = [0u8; 65];
    buf[0] = 0x00;
    buf[1..65].copy_from_slice(payload64);
    match dev.send_feature_report(&buf) {
        Ok(()) => true,
        Err(err) => {
            warn!(error = %err, "dareu_effects: send_feature_report failed");
            false
        }
    }
}

fn enter_streaming_effect(
    dev: &HidDevice,
    is_dongle: bool,
    profile_id: u8,
    brightness_pct: u8,
) -> bool {
    let hw_bri = (((brightness_pct.clamp(5, 100) as f64) / 100.0) * 255.0).round() as u8;
    // Set Region 1 hardware brightness (0x3/0x03) before entering Effect 18
    let mut bri_pkt = [0u8; 64];
    bri_pkt[0] = if is_dongle { 0x10 } else { 0x00 };
    bri_pkt[1] = 2;
    bri_pkt[2] = 3;
    bri_pkt[3] = 0x03;
    bri_pkt[4] = profile_id;
    bri_pkt[6] = 1;
    bri_pkt[7] = hw_bri;
    if !send_feature(dev, &bri_pkt) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(if is_dongle { 50 } else { 8 }));
    let mut rx = [0u8; 65];
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(if is_dongle { 10 } else { 4 }));
        rx[0] = 0x00;
        if let Ok(n) = dev.get_feature_report(&mut rx) {
            let slice = if n >= 65 { &rx[1..65] } else { &rx[..n] };
            if slice.len() >= 4 && (slice[0] & 0x0F) == 2 && slice[2] == 3 && (slice[3] & 0x7F) == 3
            {
                break;
            }
        }
    }

    let mut pkt = [0u8; 64];
    pkt[0] = if is_dongle { 0x10 } else { 0x00 };
    pkt[1] = 5;
    pkt[2] = 3;
    pkt[3] = 0x02;
    pkt[4] = profile_id;
    pkt[6] = 1;
    pkt[7] = 18;
    pkt[9] = 1;
    if !send_feature(dev, &pkt) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(if is_dongle { 90 } else { 10 }));
    let mut rx = [0u8; 65];
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(if is_dongle { 12 } else { 4 }));
        rx[0] = 0x00;
        if let Ok(n) = dev.get_feature_report(&mut rx) {
            let slice = if n >= 65 { &rx[1..65] } else { &rx[..n] };
            if slice.len() >= 4 && (slice[0] & 0x0F) == 2 && slice[2] == 3 && (slice[3] & 0x7F) == 2
            {
                return true;
            }
        }
    }
    false
}

fn hsl_to_rgb(hue_deg: f64) -> [u8; 3] {
    let h = ((hue_deg % 360.0) + 360.0) % 360.0 / 60.0;
    let x = ((1.0 - (h % 2.0 - 1.0).abs()) * 255.0).round() as u8;
    if h < 1.0 {
        [255, x, 0]
    } else if h < 2.0 {
        [x, 255, 0]
    } else if h < 3.0 {
        [0, 255, x]
    } else if h < 4.0 {
        [0, x, 255]
    } else if h < 5.0 {
        [x, 0, 255]
    } else {
        [255, 0, x]
    }
}

fn rich_channel(v: f64, scale: f64) -> u8 {
    let norm = (v / 255.0).clamp(0.0, 1.0);
    // Slight lift keeps G/B vivid while taming Red's higher LED efficiency
    (norm.powf(0.92) * 255.0 * scale).round() as u8
}

fn render_frame(
    cfg: &DareuLiveEffectRequest,
    elapsed_sec: f64,
    rain_drops: &mut [f64; 15],
) -> [[u8; 45]; 6] {
    let speed_mul = match cfg.speed {
        3 => 1.65,
        1 => 0.6,
        _ => 1.0,
    };
    let t = elapsed_sec * speed_mul;
    // Hardware brightness (0x3/0x03) controls physical LED dimming cleanly without losing 8-bit color depth
    let bright = 1.0_f64;
    let br = cfg.color[0] as f64;
    let bg = cfg.color[1] as f64;
    let bb = cfg.color[2] as f64;

    let mut out = [[0u8; 45]; 6];
    let mode = cfg.mode.to_ascii_lowercase();

    if mode == "rain" {
        for (c, drop) in rain_drops.iter_mut().enumerate() {
            *drop += 0.45 * speed_mul;
            if *drop > 8.5 {
                *drop = -((c as f64 * 1.7 + elapsed_sec * 3.1) % 5.0);
            }
        }
    }

    for r in 0..6 {
        let rf = r as f64;
        for c in 0..15 {
            let cf = c as f64;
            let [cr, cg, cb] = match mode.as_str() {
                "aurora" => {
                    let w1 = (cf * 0.45 - t * 1.9 + rf * 0.35).sin();
                    let w2 = (cf * 0.3 + t * 1.3 - rf * 0.5).cos();
                    let mix = ((w1 + w2) * 0.5 + 0.5).clamp(0.0, 1.0);
                    let hue = 135.0 + mix * 155.0; // vivid emerald -> cyan -> electric violet
                    let [ar, ag, ab] = hsl_to_rgb(hue);
                    let glow = (0.28 + 0.72 * ((w1 * w2 + 1.0) * 0.5)) * bright;
                    [
                        (ar as f64 * glow).round() as u8,
                        (ag as f64 * glow).round() as u8,
                        (ab as f64 * glow).round() as u8,
                    ]
                }
                "fire" => {
                    // Bottom rows = hot yellow-orange core; top rows = rising red embers & dark tips
                    let base_heat = (rf / 5.0).powf(1.25) * 0.85 + 0.08;
                    let wave1 = (cf * 1.45 - t * 6.8 + rf * 1.25).sin();
                    let wave2 = (cf * 0.85 + t * 4.9 - rf * 0.9).cos();
                    let flicker = ((wave1 + wave2) * 0.5 + 0.5).clamp(0.0, 1.0);
                    let heat = (base_heat + (flicker - 0.35) * 0.55).clamp(0.04, 1.0);
                    let fr = (255.0 * (heat * 1.15).min(1.0) * bright).round() as u8;
                    let fg = (210.0 * (heat - 0.38).max(0.0).powf(1.35) * 1.6 * bright)
                        .min(255.0)
                        .round() as u8;
                    let fb = (70.0 * (heat - 0.78).max(0.0) * 4.5 * bright)
                        .min(255.0)
                        .round() as u8;
                    [fr, fg, fb]
                }
                "cyberpunk" => {
                    let raw_band = (((cf * 0.58 + rf * 0.72) - t * 3.1).sin() + 1.0) * 0.5;
                    // Sharpen contrast between hot magenta and electric cyan
                    let band = if raw_band > 0.5 {
                        0.5 + ((raw_band - 0.5) * 2.0).powf(0.45) * 0.5
                    } else {
                        0.5 - ((0.5 - raw_band) * 2.0).powf(0.45) * 0.5
                    };
                    [
                        ((255.0 * (1.0 - band)) * bright).round() as u8,
                        ((15.0 * (1.0 - band) + 245.0 * band) * bright).round() as u8,
                        ((135.0 * (1.0 - band) + 255.0 * band) * bright).round() as u8,
                    ]
                }
                "plasma" => {
                    let v = (cf * 0.45 + t * 2.4).sin()
                        + (rf * 0.85 - t * 1.9).sin()
                        + ((cf + rf) * 0.4 + t * 1.7).sin();
                    let hue = ((v / 3.0 + 1.0) * 180.0 + t * 45.0) % 360.0;
                    let [pr, pg, pb] = hsl_to_rgb(hue);
                    [
                        (pr as f64 * bright).round() as u8,
                        (pg as f64 * bright).round() as u8,
                        (pb as f64 * bright).round() as u8,
                    ]
                }
                "heartbeat" => {
                    let period = 1.15;
                    let p = (t % period) / period;
                    let p1 = (-((p - 0.14) / 0.065).powi(2)).exp();
                    let p2 = 0.78 * (-((p - 0.31) / 0.075).powi(2)).exp();
                    let amp = (p1 + p2).min(1.0);
                    let dist = ((rf - 2.5) * 1.3).hypot(cf - 7.0) / 8.5;
                    let local = (amp * (1.0 - dist * 0.65).max(0.15)).max(0.06);
                    [
                        (br * local).round() as u8,
                        (bg * local).round() as u8,
                        (bb * local).round() as u8,
                    ]
                }
                "breathing" => {
                    let amp = 0.08 + 0.92 * (((t * 2.2).sin() + 1.0) * 0.5);
                    [
                        (br * amp).round() as u8,
                        (bg * amp).round() as u8,
                        (bb * amp).round() as u8,
                    ]
                }
                "wave" => {
                    let [wr, wg, wb] = hsl_to_rgb((cf * 22.0 + rf * 14.0 - t * 180.0) % 360.0);
                    [
                        (wr as f64 * bright).round() as u8,
                        (wg as f64 * bright).round() as u8,
                        (wb as f64 * bright).round() as u8,
                    ]
                }
                "scanner" => {
                    let pos = (((t * 2.8).sin() + 1.0) * 0.5) * 14.0;
                    let k = (1.0 - (cf - pos).abs() / 2.6).max(0.0);
                    let gv = k * k;
                    [
                        (br * gv).round() as u8,
                        (bg * gv).round() as u8,
                        (bb * gv).round() as u8,
                    ]
                }
                "rain" => {
                    let d = rain_drops[c] - rf;
                    let k = if (0.0..3.2).contains(&d) {
                        1.0 - d / 3.2
                    } else {
                        0.0
                    };
                    [
                        (br * k).round() as u8,
                        (bg * k).round() as u8,
                        (bb * k).round() as u8,
                    ]
                }
                "custom_blink" | "custom_pulse" | "custom_sparkle" => {
                    let [kr, kg, kb] = cfg
                        .custom_grid
                        .as_ref()
                        .map(|g| g[r][c])
                        .unwrap_or(cfg.color);
                    if kr == 0 && kg == 0 && kb == 0 {
                        [0, 0, 0]
                    } else {
                        let k = match mode.as_str() {
                            "custom_blink" => {
                                if (t * 4.2).sin() >= 0.0 {
                                    1.0
                                } else {
                                    0.0
                                }
                            }
                            "custom_pulse" => 0.08 + 0.92 * (((t * 2.4).sin() + 1.0) * 0.5),
                            _ => {
                                let phase = (r * 7 + c * 13) as f64;
                                let s = ((t * 4.6 + phase).sin() + 1.0) * 0.5;
                                0.08 + 0.92 * s.powi(3)
                            }
                        };
                        [
                            (kr as f64 * k * bright).round() as u8,
                            (kg as f64 * k * bright).round() as u8,
                            (kb as f64 * k * bright).round() as u8,
                        ]
                    }
                }
                "custom_timeline" => {
                    if cfg.custom_frames.is_empty() {
                        [0, 0, 0]
                    } else {
                        let total_ms: u64 = cfg
                            .custom_frames
                            .iter()
                            .map(|f| f.duration_ms.max(30) as u64)
                            .sum();
                        let pos_ms = ((t * 1000.0).max(0.0) as u64) % total_ms.max(1);
                        let mut acc: u64 = 0;
                        let mut idx = 0usize;
                        let mut local_ms: u64 = 0;
                        let mut dur_ms: u64 = 300;
                        for (i, f) in cfg.custom_frames.iter().enumerate() {
                            let d = f.duration_ms.max(30) as u64;
                            if pos_ms < acc + d {
                                idx = i;
                                local_ms = pos_ms - acc;
                                dur_ms = d;
                                break;
                            }
                            acc += d;
                        }
                        let cur_rgb = cfg.custom_frames[idx].grid[r][c];
                        if cfg.custom_fade && cfg.custom_frames.len() > 1 {
                            let next_idx = (idx + 1) % cfg.custom_frames.len();
                            let next_rgb = cfg.custom_frames[next_idx].grid[r][c];
                            let frac = (local_ms as f64) / (dur_ms as f64);
                            [
                                (((cur_rgb[0] as f64) * (1.0 - frac) + (next_rgb[0] as f64) * frac)
                                    * bright)
                                    .round() as u8,
                                (((cur_rgb[1] as f64) * (1.0 - frac) + (next_rgb[1] as f64) * frac)
                                    * bright)
                                    .round() as u8,
                                (((cur_rgb[2] as f64) * (1.0 - frac) + (next_rgb[2] as f64) * frac)
                                    * bright)
                                    .round() as u8,
                            ]
                        } else {
                            [
                                (cur_rgb[0] as f64 * bright).round() as u8,
                                (cur_rgb[1] as f64 * bright).round() as u8,
                                (cur_rgb[2] as f64 * bright).round() as u8,
                            ]
                        }
                    }
                }
                "mario" => {
                    // Smooth sub-pixel Super Mario scene:
                    // Row 5: lush green grass; Row 0: drifting white clouds; Smooth parabolic jump + glowing coin
                    let cycle = t * 0.75;
                    let phase = cycle % 1.0;
                    let mario_x = phase * 15.0;
                    let jump_phase = (phase * 3.0) % 1.0; // 3 smooth jumps per pass
                    let jump_h = (jump_phase * std::f64::consts::PI).sin().max(0.0) * 1.8;
                    let mario_y = 4.0 - jump_h;

                    // Distance from Mario's head & body (sub-pixel anti-aliased)
                    let dx = (cf - mario_x).abs();
                    let body_w =
                        (1.0 - dx / 1.35).max(0.0) * (1.0 - (rf - mario_y).abs() / 1.1).max(0.0);
                    let cap_w = (1.0 - dx / 1.25).max(0.0)
                        * (1.0 - (rf - (mario_y - 1.0)).abs() / 1.0).max(0.0);

                    // Scrolling gold coins at row 2 (col 4 and 10)
                    let coin1 = (1.0 - (cf - 4.0).abs() / 1.1).max(0.0)
                        * (1.0 - (rf - 1.5).abs() / 1.1).max(0.0);
                    let coin2 = (1.0 - (cf - 10.0).abs() / 1.1).max(0.0)
                        * (1.0 - (rf - 1.5).abs() / 1.1).max(0.0);
                    let coin_glow = (coin1 + coin2).min(1.0) * (0.65 + 0.35 * (t * 5.0).sin());

                    // Drifting white clouds on row 0
                    let cloud_x = ((t * 1.2) % 18.0) - 2.0;
                    let cloud_w = if r == 0 {
                        (1.0 - (cf - cloud_x).abs() / 2.2).max(0.0) * 0.75
                    } else {
                        0.0
                    };

                    // Base sky & lush green ground
                    let mut rr = 0.0;
                    let mut gg = if r == 5 { 185.0 } else { 85.0 };
                    let mut bb = if r == 5 { 30.0 } else { 235.0 };

                    // Blend drifting cloud
                    rr = rr * (1.0 - cloud_w) + 235.0 * cloud_w;
                    gg = gg * (1.0 - cloud_w) + 245.0 * cloud_w;
                    bb = bb * (1.0 - cloud_w) + 255.0 * cloud_w;

                    // Blend gold coins
                    rr = rr * (1.0 - coin_glow) + 255.0 * coin_glow;
                    gg = gg * (1.0 - coin_glow) + 205.0 * coin_glow;
                    bb = bb * (1.0 - coin_glow) + 0.0 * coin_glow;

                    // Blend Mario (blue overalls + red cap)
                    rr = rr * (1.0 - body_w) + 25.0 * body_w;
                    gg = gg * (1.0 - body_w) + 95.0 * body_w;
                    bb = bb * (1.0 - body_w) + 255.0 * body_w;

                    rr = rr * (1.0 - cap_w) + 255.0 * cap_w;
                    gg = gg * (1.0 - cap_w) + 20.0 * cap_w;
                    bb = bb * (1.0 - cap_w) + 20.0 * cap_w;

                    [
                        (rr.clamp(0.0, 255.0) * bright).round() as u8,
                        (gg.clamp(0.0, 255.0) * bright).round() as u8,
                        (bb.clamp(0.0, 255.0) * bright).round() as u8,
                    ]
                }
                "ocean" => {
                    let swell = ((cf * 0.45 - t * 2.3 + (rf * 0.55).sin() * 1.1).sin() + 1.0) * 0.5;
                    let crest = (swell - 0.65).max(0.0) / 0.35;
                    let r_val = (0.0 + crest * 145.0) * bright;
                    let g_val = (65.0 + swell * 145.0 + crest * 45.0) * bright;
                    let b_val = (155.0 + swell * 100.0) * bright;
                    [
                        r_val.clamp(0.0, 255.0).round() as u8,
                        g_val.clamp(0.0, 255.0).round() as u8,
                        b_val.clamp(0.0, 255.0).round() as u8,
                    ]
                }
                "sunset" => {
                    let horizon = rf / 5.0;
                    let shimmer = ((cf * 0.35 + t * 1.4).sin() + 1.0) * 0.5;
                    let r_val = (120.0 + horizon * 135.0) * bright;
                    let g_val = (22.0 + horizon * 115.0 + shimmer * 35.0) * bright;
                    let b_val = (155.0 * (1.0 - horizon) + shimmer * 40.0) * bright;
                    [
                        r_val.clamp(0.0, 255.0).round() as u8,
                        g_val.clamp(0.0, 255.0).round() as u8,
                        b_val.clamp(0.0, 255.0).round() as u8,
                    ]
                }
                "disco" => {
                    let beat = (t * 3.2).floor();
                    let pulse = 0.35 + 0.65 * (1.0 - ((t * 3.2) % 1.0)).powf(1.5);
                    let hue = (((c as f64 * 53.0 + r as f64 * 97.0 + beat * 137.0) % 360.0)
                        + 360.0)
                        % 360.0;
                    let [dr, dg, db] = hsl_to_rgb(hue);
                    [
                        (dr as f64 * pulse * bright).round() as u8,
                        (dg as f64 * pulse * bright).round() as u8,
                        (db as f64 * pulse * bright).round() as u8,
                    ]
                }
                _ => [0, 0, 0],
            };
            out[r][3 * c] = rich_channel(cr as f64, 0.82);
            out[r][3 * c + 1] = rich_channel(cg as f64, 1.0);
            out[r][3 * c + 2] = rich_channel(cb as f64, 1.0);
        }
    }
    out
}

fn worker_loop() {
    let mut dev_opt: Option<(HidDevice, bool)> = None;
    let mut initialized_gen: u64 = 0;
    let mut last_rows: Option<[[u8; 45]; 6]> = None;
    let mut start = Instant::now();
    let mut rain_drops = [0.0f64; 15];
    for (c, d) in rain_drops.iter_mut().enumerate() {
        *d = -(((c * 2) % 7) as f64);
    }

    loop {
        if !RUNNING.load(Ordering::SeqCst) {
            dev_opt = None;
            last_rows = None;
            WORKER_SPAWNED.store(false, Ordering::SeqCst);
            if !RUNNING.load(Ordering::SeqCst) {
                break;
            }
            if WORKER_SPAWNED
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                break;
            }
        }

        if epoch_ms() < PAUSE_UNTIL_MS.load(Ordering::SeqCst) {
            initialized_gen = 0;
            last_rows = None;
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        let (cfg, gen_now) = {
            let guard = state_lock().lock().unwrap();
            (guard.config.clone(), guard.generation)
        };

        if dev_opt.is_none() {
            let candidates = open_dareu_candidates();
            let profile_id = cfg.profile_id.unwrap_or(1);
            for (dev, is_dongle) in candidates {
                if enter_streaming_effect(&dev, is_dongle, profile_id, cfg.brightness) {
                    info!(
                        is_dongle,
                        brightness = cfg.brightness,
                        "dareu_effects: active Dareu HID device verified"
                    );
                    dev_opt = Some((dev, is_dongle));
                    initialized_gen = gen_now;
                    last_rows = None;
                    start = Instant::now();
                    break;
                }
            }
            if dev_opt.is_none() {
                warn!("dareu_effects: no responsive Dareu EK75 PRO HID device found");
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
        }

        let (dev, is_dongle) = dev_opt.as_ref().unwrap();
        if initialized_gen != gen_now {
            let profile_id = cfg.profile_id.unwrap_or(1);
            if !enter_streaming_effect(dev, *is_dongle, profile_id, cfg.brightness) {
                dev_opt = None;
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            initialized_gen = gen_now;
            last_rows = None;
            start = Instant::now();
        }

        let elapsed = start.elapsed().as_secs_f64();
        let rows = render_frame(&cfg, elapsed, &mut rain_drops);
        let target = if *is_dongle { 0x10 } else { 0x00 };
        let profile_id = cfg.profile_id.unwrap_or(1);

        let mut send_ok = true;
        for (r, row_bytes) in rows.iter().enumerate() {
            if let Some(prev) = last_rows.as_ref()
                && &prev[r] == row_bytes
            {
                continue;
            }
            let mut pkt = [0u8; 64];
            pkt[0] = target;
            pkt[1] = 6 + 45;
            pkt[2] = 3;
            pkt[3] = 0x04;
            pkt[4] = profile_id;
            pkt[6] = 1;
            pkt[7] = if r == 5 { 0x81 } else { 0x01 };
            pkt[8] = r as u8;
            pkt[9] = 0;
            pkt[10] = 14;
            pkt[11..56].copy_from_slice(row_bytes);
            if !send_feature(dev, &pkt) {
                send_ok = false;
                break;
            }
            if *is_dongle {
                std::thread::sleep(Duration::from_millis(4));
            }
        }

        if send_ok {
            last_rows = Some(rows);
        } else {
            dev_opt = None;
        }

        std::thread::sleep(Duration::from_millis(33));
    }
}
