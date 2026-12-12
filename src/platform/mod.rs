use anyhow::Result;
#[cfg(target_os = "macos")]
use anyhow::{Context, anyhow};

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(any(target_os = "linux", test))]
pub mod linux;

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
mod portable;

#[cfg(target_os = "windows")]
pub use windows::{
    autostart_enabled, battery_icon_rgba, light_tray_theme, linux_distribution, platform_name,
    promote_tray_icon, set_autostart, tray_icon_size,
};

#[cfg(target_os = "macos")]
pub use macos::{autostart_enabled, bundle_root, linux_distribution, platform_name, set_autostart};

#[cfg(target_os = "linux")]
pub use linux::{autostart_enabled, linux_distribution, platform_name, set_autostart};

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub use portable::{autostart_enabled, linux_distribution, platform_name, set_autostart};

/// The pixel size a tray icon should be drawn at, in physical pixels.
/// Windows reports the notification area's small-icon size for the current
/// system DPI (16 at 100%, 20/24/32 as scaling rises); other desktops get a
/// fixed size that reads well in menu bars and appindicator hosts.
#[cfg(not(target_os = "windows"))]
pub fn tray_icon_size() -> u32 {
    22
}

/// Whether the shell paints its surfaces light. Only Windows reports it;
/// macOS menu bars and Linux appindicators are dark in practice.
#[cfg(not(target_os = "windows"))]
pub fn light_tray_theme() -> bool {
    false
}

/// What the tray battery icon shows. The Windows 11 taskbar only renders
/// square tray icons correctly, so the glyph and the number are two
/// mutually exclusive styles chosen in the control panel, not one wide
/// display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayBatteryStyle {
    /// The native Segoe battery glyph alone, filling the square icon.
    Glyph,
    /// The percentage number alone in bold text, filling the square icon.
    Percentage,
}

impl TrayBatteryStyle {
    /// The config value this style is stored as.
    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::Glyph => "glyph",
            Self::Percentage => "percentage",
        }
    }

    /// Reads a stored config value; anything unknown falls back to the
    /// default glyph.
    pub fn from_config_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "percentage" => Self::Percentage,
            _ => Self::Glyph,
        }
    }
}

/// Renders the tray battery display as an RGBA buffer in `ink`. Windows
/// draws either the Segoe Fluent battery glyph or the percentage number in
/// bold UI text, per `style`; other desktops get a simple monochrome
/// rendering without anti-aliasing: a bold outline battery with the charge
/// fill, or the percentage as scaled pixel digits.
#[cfg(not(target_os = "windows"))]
pub fn battery_icon_rgba(
    percent: u8,
    charging: bool,
    style: TrayBatteryStyle,
    size: u32,
    ink: (u8, u8, u8),
) -> Result<(Vec<u8>, u32, u32)> {
    let size = size.max(8);
    if style == TrayBatteryStyle::Percentage {
        return Ok((percentage_rgba(percent, size, ink), size, size));
    }
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let mut put = |x0: u32, y0: u32, x1: u32, y1: u32| {
        for y in y0..y1.min(size) {
            for x in x0..x1.min(size) {
                let index = ((y * size + x) * 4) as usize;
                rgba[index] = ink.0;
                rgba[index + 1] = ink.1;
                rgba[index + 2] = ink.2;
                rgba[index + 3] = u8::MAX;
            }
        }
    };
    let stroke = (size / 10).max(1);
    let body_height = size * 2 / 3;
    let body_top = (size - body_height) / 2;
    let body_bottom = body_top + body_height;
    let nub_width = (size / 16).max(1);
    let body_width = size.saturating_sub(nub_width + 2);
    // The shell, a nub on the right, and the charge fill inside.
    put(0, body_top, body_width, body_top + stroke);
    put(0, body_bottom - stroke, body_width, body_bottom);
    put(0, body_top, stroke, body_bottom);
    put(body_width - stroke, body_top, body_width, body_bottom);
    put(
        body_width + 1,
        size / 3,
        body_width + 1 + nub_width,
        size * 2 / 3,
    );
    let fill = if charging {
        100
    } else {
        u32::from(percent.min(100))
    };
    let inner_x0 = stroke;
    let inner_x1 = body_width - stroke;
    let inner_width = inner_x1 - inner_x0;
    let fill_columns = fill * inner_width / 100;
    put(
        inner_x0,
        body_top + stroke,
        inner_x0 + fill_columns,
        body_bottom - stroke,
    );
    Ok((rgba, size, size))
}

/// 3x5 pixel digits, one row per entry, the left column in bit 2.
#[cfg(not(target_os = "windows"))]
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b001, 0b001],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

/// The percentage alone as pixel digits, scaled up to the largest whole
/// factor that fits the square icon and centred on it.
#[cfg(not(target_os = "windows"))]
fn percentage_rgba(percent: u8, size: u32, ink: (u8, u8, u8)) -> Vec<u8> {
    let text = percent.min(100).to_string();
    let count = text.len() as u32;
    // Each digit is 3 pixels wide with 1 pixel between digits, 5 tall.
    let units_wide = count * 4 - 1;
    let scale = (size / units_wide).min(size / 5).max(1);
    let x0 = size.saturating_sub(units_wide * scale) / 2;
    let y0 = size.saturating_sub(5 * scale) / 2;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for (position, digit) in text.bytes().enumerate() {
        let rows = DIGITS[usize::from(digit - b'0')];
        for (row, bits) in rows.iter().enumerate() {
            for column in 0..3u32 {
                if bits & (0b100 >> column) == 0 {
                    continue;
                }
                let left = x0 + (position as u32 * 4 + column) * scale;
                let top = y0 + row as u32 * scale;
                for y in top..(top + scale).min(size) {
                    for x in left..(left + scale).min(size) {
                        let index = ((y * size + x) * 4) as usize;
                        rgba[index..index + 4].copy_from_slice(&[ink.0, ink.1, ink.2, u8::MAX]);
                    }
                }
            }
        }
    }
    rgba
}

#[cfg(all(test, not(target_os = "windows")))]
mod percentage_tests {
    use super::*;

    fn lit(rgba: &[u8], size: u32) -> Vec<(u32, u32)> {
        (0..size * size)
            .filter(|i| rgba[(*i * 4 + 3) as usize] != 0)
            .map(|i| (i % size, i / size))
            .collect()
    }

    #[test]
    fn percentage_draws_digits_not_the_battery_outline() {
        let (digits, width, height) =
            battery_icon_rgba(75, false, TrayBatteryStyle::Percentage, 22, (1, 2, 3)).unwrap();
        let (glyph, ..) =
            battery_icon_rgba(75, false, TrayBatteryStyle::Glyph, 22, (1, 2, 3)).unwrap();
        assert_eq!((width, height), (22, 22));
        assert_ne!(digits, glyph);
        let (x, y) = lit(&digits, 22)[0];
        let index = ((y * 22 + x) * 4) as usize;
        assert_eq!(&digits[index..index + 4], &[1, 2, 3, 255]);
    }

    #[test]
    fn every_value_fits_inside_the_icon_and_is_centred() {
        for size in [16, 22, 24, 32] {
            for percent in 0..=100u8 {
                let rgba = percentage_rgba(percent, size, (9, 9, 9));
                assert_eq!(rgba.len(), (size * size * 4) as usize);
                let pixels = lit(&rgba, size);
                assert!(!pixels.is_empty(), "{percent}% at {size}px is blank");
                let (min_x, max_x) = (
                    pixels.iter().map(|p| p.0).min().unwrap(),
                    pixels.iter().map(|p| p.0).max().unwrap(),
                );
                assert!(max_x < size);
                assert!(min_x.abs_diff(size - 1 - max_x) <= size / 4 + 1);
            }
        }
    }

    #[test]
    fn values_above_one_hundred_are_clamped() {
        assert_eq!(
            percentage_rgba(250, 22, (1, 1, 1)),
            percentage_rgba(100, 22, (1, 1, 1))
        );
    }
}

pub fn notify(summary: &str, body: &str) -> Result<()> {
    // notify-rust resolves a bundle identifier on macOS. Run as a bare binary
    // (e.g. `cargo run`) there is none, and macOS pops a blocking "Choose
    // Application" dialog instead of a notification. Use osascript there, which
    // posts a banner from any process; the signed .app uses notify-rust so the
    // notification is attributed to OpenMouse Bridge.
    #[cfg(target_os = "macos")]
    if !macos_is_bundled() {
        return macos_script_notify(summary, body);
    }
    notify_rust::Notification::new()
        .appname("OpenMouse Bridge")
        .summary(summary)
        .body(body)
        .show()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_is_bundled() -> bool {
    bundle_root().is_some()
}

#[cfg(target_os = "macos")]
fn macos_script_notify(summary: &str, body: &str) -> Result<()> {
    fn escape(value: &str) -> String {
        value.replace('\\', "\\\\").replace('"', "\\\"")
    }
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        escape(body),
        escape(summary)
    );
    let status = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .status()
        .context("could not run osascript for the notification")?;
    if !status.success() {
        return Err(anyhow!("osascript could not post the notification"));
    }
    Ok(())
}
