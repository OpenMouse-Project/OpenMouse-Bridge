//! Native HID driver for Pulsar mice (vendor 0x3710, and the 4K Wireless
//! Receiver on CompX's shared 0x3554 vendor id), so Bridge can push
//! DPI and polling-rate changes to the mouse on its own - without a browser
//! tab open and holding a WebHID connection.
//!
//! The wire protocol here is ported byte-for-byte from
//! `mouse-protocol/src/pulsar/index.ts` and
//! `mouse-protocol/src/drivers/pulsar/pulsar-hid.ts`, the hardware-verified
//! WebHID driver OpenMouse's web app uses for the same mice (including the
//! Pulsar X2 CrazyLight). Only DPI and polling rate are implemented here;
//! everything else (LOD, motion sync, RGB, ...) still lives in the web app.

use std::{
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};

use super::{NativeBattery, NativeStatus};
use crate::config::ApplicationProfile;

/// This driver's slot in `crate::drivers`' brand registry - matches the
/// `"Pulsar:"` prefix the OpenMouse web app writes into `device.id`.
pub const BRAND: &str = "pulsar";

/// Opens the connected Pulsar mouse and pushes a profile's DPI/polling rate
/// to it. Called by `crate::drivers::apply_profile` once it has matched the
/// profile's device to this brand.
pub fn apply(profile: &ApplicationProfile) -> Result<()> {
    apply_settings(profile.settings.dpi, profile.settings.polling_rate_hz)
}

/// Pushes a DPI and/or polling rate to the connected Pulsar mouse; `None`
/// leaves that setting alone.
pub(super) fn apply_settings(dpi: Option<u32>, polling_rate_hz: Option<u32>) -> Result<()> {
    let device = PulsarDevice::open()?;
    if let Some(dpi) = dpi {
        device.set_dpi(dpi)?;
    }
    if let Some(rate) = polling_rate_hz {
        device.set_polling_rate(rate)?;
    }
    Ok(())
}

/// The active DPI and polling rate in the connected Pulsar mouse's flash,
/// battery or not (a wired mouse reports none). `None` for a value the mouse
/// does not decode.
pub(super) fn read_settings() -> Result<(Option<u32>, Option<u32>)> {
    let device = PulsarDevice::open()?;
    device.with_device_control(|| read_flash_settings(&device))
}

/// The same flash reads `set_dpi`/`set_polling_rate` confirm their writes
/// with, so the decode paths are hardware-verified.
fn read_flash_settings(device: &PulsarDevice) -> Result<(Option<u32>, Option<u32>)> {
    let polling_rate_hz = decode_polling_rate(device.read_flash(flash::REPORT_RATE, 2)?[0]);
    let stage = device.read_flash(flash::CURRENT_DPI, 2)?[0].min(7) as u16;
    let dpi = device.decode_dpi(&device.read_flash(flash::DPI_VALUES + stage * 4, 4)?);
    Ok((dpi, polling_rate_hz))
}

/// Opens the connected Pulsar mouse and reads its onboard-memory state -
/// the battery via the same `batteryLevel` query (command `0x04`, percent in
/// response byte 5, charge flag in byte 6) the WebHID driver's `readStatus`
/// uses, plus the active DPI stage and polling rate from flash, all inside
/// one host-control handshake. `Ok(None)` means the mouse answered but
/// reported no battery (byte 5 above 100).
pub fn read_status() -> Result<Option<NativeStatus>> {
    let device = PulsarDevice::open()?;
    device.with_device_control(|| {
        let (dpi, polling_rate_hz) = read_flash_settings(&device)?;
        let response = device.query(command::BATTERY_LEVEL, &[])?;
        assert_accepted(&response, "battery query")?;
        let percent = response[5];
        if percent > 100 {
            return Ok(None);
        }
        Ok(Some(NativeStatus {
            battery: Some(NativeBattery {
                percent,
                charging: response[6] == 1,
                // The report-8 battery query carries no model name; the HID
                // product string discovery already read is the best
                // available.
                reported_name: None,
            }),
            dpi,
            polling_rate_hz,
            // The report-8 protocol has no LightForce equivalent.
            switch_mode: None,
        }))
    })
}

/// Real Pulsar-branded mice and dongles.
pub const VENDOR_ID: u16 = 0x3710;

/// CompX's shared vendor id, which the Pulsar 4K Wireless Receiver enumerates
/// under. Only that receiver's product id is accepted here, not the whole
/// vendor id that other brands also use.
const COMPX_VENDOR_ID: u16 = 0x3554;
pub const PULSAR_4K_RECEIVER_PRODUCT_ID: u16 = 0xf509;

/// Whether a HID interface can be this driver's report-8 config channel:
/// anything on Pulsar's own vendor id, plus the 4K Wireless Receiver. The
/// 4K receiver speaks the same protocol, and the web app's `PulsarHidClient`
/// already drives it. Interfaces that are not the config channel still fail
/// `identify()` and are skipped.
fn is_candidate(vendor_id: u16, product_id: u16) -> bool {
    vendor_id == VENDOR_ID
        || (vendor_id == COMPX_VENDOR_ID && product_id == PULSAR_4K_RECEIVER_PRODUCT_ID)
}

/// Whether a device uses the flat 50-step DPI encoding (`*_vgn_*`) instead of
/// the 0x3710 one. Branch on vendor id, as the web app does: every
/// candidate on CompX's shared vendor id is the 4K Wireless Receiver.
fn uses_vgn_dpi(vendor_id: u16) -> bool {
    vendor_id == COMPX_VENDOR_ID
}

const CONFIG_REPORT_ID: u8 = 0x08;
const PACKET_LENGTH: usize = 16;
const EXCHANGE_TIMEOUT: Duration = Duration::from_millis(1200);

mod command {
    pub const ENCRYPTION_DATA: u8 = 0x01;
    pub const DEVICE_ONLINE: u8 = 0x03;
    pub const BATTERY_LEVEL: u8 = 0x04;
    pub const WRITE_FLASH_DATA: u8 = 0x07;
    pub const READ_FLASH_DATA: u8 = 0x08;
}

mod flash {
    pub const REPORT_RATE: u16 = 0;
    pub const CURRENT_DPI: u16 = 4;
    pub const DPI_VALUES: u16 = 12;
}

const POLLING_RATES: [u32; 7] = [125, 250, 500, 1000, 2000, 4000, 8000];

fn packet_checksum(packet: &[u8; PACKET_LENGTH]) -> u8 {
    let mut sum: u32 = CONFIG_REPORT_ID as u32;
    for byte in &packet[..PACKET_LENGTH - 1] {
        sum += *byte as u32;
    }
    (0x55u32.wrapping_sub(sum & 0xff) & 0xff) as u8
}

fn data_checksum(data: &[u8]) -> u8 {
    let sum: u32 = data.iter().map(|byte| *byte as u32).sum();
    (0x55u32.wrapping_sub(sum & 0xff) & 0xff) as u8
}

fn decode_polling_rate(encoded: u8) -> Option<u32> {
    if encoded == 0 {
        return None;
    }
    Some(if encoded >= 16 {
        encoded as u32 / 16 * 2000
    } else {
        1000 / encoded as u32
    })
}

fn encode_polling_rate(rate_hz: u32) -> Result<u8> {
    if !POLLING_RATES.contains(&rate_hz) {
        bail!("{rate_hz} Hz is not a supported Pulsar polling rate");
    }
    Ok(if rate_hz <= 1000 {
        (1000 / rate_hz) as u8
    } else {
        (rate_hz / 2000 * 16) as u8
    })
}

/// The 10-step low range plus a dpiEx-flagged high range real Pulsar-vendor
/// flash mice (including the X2 CrazyLight, CID 0x57) use. Not for the Pulsar
/// 4K Wireless Receiver (vendor 0x3554); see `decode_vgn_dpi`.
fn decode_dpi(data: &[u8]) -> Option<u32> {
    if data.len() < 4 {
        return None;
    }
    let (low, duplicate, flags, checksum) = (data[0], data[1], data[2], data[3]);
    if low != duplicate {
        return None;
    }
    let sum = (low as u32 + duplicate as u32 + flags as u32 + checksum as u32) & 0xff;
    if sum != 0x55 {
        return None;
    }
    let raw = low as u32 + (((flags & 0x0c) as u32 >> 2) << 8);
    let mut dpi = (raw + 1) * 10;
    if flags & 0x02 != 0 {
        dpi = dpi * 5 + 10000;
    }
    if flags & 0x01 != 0 {
        dpi *= 2;
    }
    Some(dpi)
}

fn encode_dpi(dpi: u32) -> [u8; 4] {
    let (raw, dpi_ex): (u32, u8) = if dpi >= 30100 {
        ((dpi / 2 - 10050) / 50, 0x33)
    } else if dpi >= 10050 {
        ((dpi - 10050) / 50, 0x22)
    } else {
        (dpi / 10 - 1, 0)
    };
    let high = (raw >> 8) as u8;
    let low = (raw & 0xff) as u8;
    let byte2 = (high << 2) | (high << 6) | dpi_ex | (dpi_ex << 4);
    let mut result = [low, low, byte2, 0];
    result[3] = data_checksum(&result[..3]);
    result
}

fn dpi_options() -> Vec<u32> {
    let mut options = Vec::new();
    let mut dpi = 10;
    while dpi <= 10_000 {
        options.push(dpi);
        dpi += 10;
    }
    let mut dpi = 10_050;
    while dpi <= 30_000 {
        options.push(dpi);
        dpi += 50;
    }
    let mut dpi = 30_100;
    while dpi <= 32_000 {
        options.push(dpi);
        dpi += 100;
    }
    options
}

/// The Pulsar 4K Wireless Receiver's flat 50-step DPI encoding with no dpiEx
/// branching (`pulsarVgnDecodeDpi` in the TS source).
fn decode_vgn_dpi(data: &[u8]) -> Option<u32> {
    if data.len() < 4 {
        return None;
    }
    let (low, duplicate, flags, checksum) = (data[0], data[1], data[2], data[3]);
    if low != duplicate {
        return None;
    }
    let sum = (low as u32 + duplicate as u32 + flags as u32 + checksum as u32) & 0xff;
    if sum != 0x55 {
        return None;
    }
    Some((((((flags >> 2) & 0x03) as u32) << 8) + low as u32 + 1) * 50)
}

fn encode_vgn_dpi(dpi: u32) -> [u8; 4] {
    let encoded = dpi / 50 - 1;
    let low = (encoded & 0xff) as u8;
    let high = ((encoded >> 8) & 0x03) as u8;
    let flags = (high << 2) | (high << 6);
    let checksum = (0x55u32.wrapping_sub(low as u32 * 2 + flags as u32) & 0xff) as u8;
    [low, low, flags, checksum]
}

fn is_vgn_dpi_option(dpi: u32) -> bool {
    (50..=26_000).contains(&dpi) && dpi.is_multiple_of(50)
}

/// A connected, identified Pulsar HID interface, ready to accept DPI and
/// polling-rate writes.
pub struct PulsarDevice {
    device: hidapi::HidDevice,
    max_polling_rate_hz: u32,
    /// True for the 4K Wireless Receiver, which encodes DPI differently.
    vgn_dpi: bool,
}

impl PulsarDevice {
    /// Scans every HID interface reporting Pulsar's vendor id and opens the
    /// first one that answers the identification query on report 8 - a mouse
    /// exposes several HID interfaces (boot mouse, consumer control, ...)
    /// sharing the same vendor id, and only one of them is this config
    /// channel, so wrong interfaces are expected to fail here and are
    /// skipped rather than treated as a hard error.
    pub fn open() -> Result<Self> {
        let api = crate::hid::new_api().context("could not initialize the HID subsystem")?;
        let mut last_error: Option<anyhow::Error> = None;
        let candidates = api
            .device_list()
            .filter(|info| is_candidate(info.vendor_id(), info.product_id()))
            .map(|info| (info.path().to_owned(), uses_vgn_dpi(info.vendor_id())))
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            bail!(
                "no HID interface with Pulsar's vendor id (0x{VENDOR_ID:04x}) or the 4K Wireless Receiver (0x{COMPX_VENDOR_ID:04x}:0x{PULSAR_4K_RECEIVER_PRODUCT_ID:04x}) was found",
            );
        }
        for (path, vgn_dpi) in candidates {
            let device = match api.open_path(&path) {
                Ok(device) => device,
                Err(error) => {
                    last_error = Some(anyhow!(error));
                    continue;
                }
            };
            let candidate = Self {
                device,
                max_polling_rate_hz: 1000,
                vgn_dpi,
            };
            match candidate.identify() {
                Ok(max_polling_rate_hz) => {
                    return Ok(Self {
                        max_polling_rate_hz,
                        ..candidate
                    });
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("no Pulsar configuration interface answered")))
    }

    /// Confirms this interface is the report-8 config channel and reads back
    /// the connection's maximum polling rate, mirroring `readDeviceInfo` in
    /// the WebHID driver.
    fn identify(&self) -> Result<u32> {
        let mut challenge = [0u8; 8];
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or_default();
        challenge[..4].copy_from_slice(&nonce.to_le_bytes());
        let response = self.query(command::ENCRYPTION_DATA, &challenge)?;
        assert_accepted(&response, "identification")?;
        let device_type = response[11];
        Ok(match device_type {
            0 | 2 => 1000,
            1 => 4000,
            3 | 5 => 8000,
            4 => 2000,
            _ => 1000,
        })
    }

    /// Sets the polling rate, reads it back, and errors if the mouse did not
    /// actually keep the requested value.
    pub fn set_polling_rate(&self, rate_hz: u32) -> Result<u32> {
        if rate_hz > self.max_polling_rate_hz {
            bail!(
                "this connection supports at most {} Hz",
                self.max_polling_rate_hz
            );
        }
        let encoded = encode_polling_rate(rate_hz)?;
        self.with_device_control(|| {
            self.write_checked_byte(flash::REPORT_RATE, encoded)?;
            let readback = self.read_flash(flash::REPORT_RATE, 2)?;
            let confirmed = decode_polling_rate(readback[0]);
            match confirmed {
                Some(value) if value == rate_hz => Ok(value),
                Some(value) => bail!("the mouse kept {value} Hz instead of {rate_hz} Hz"),
                None => bail!("the mouse did not confirm the requested polling rate"),
            }
        })
    }

    /// Sets DPI on the mouse's currently active DPI stage, reads it back, and
    /// errors if the mouse did not actually keep the requested value.
    pub fn set_dpi(&self, dpi: u32) -> Result<u32> {
        let supported = if self.vgn_dpi {
            is_vgn_dpi_option(dpi)
        } else {
            dpi_options().contains(&dpi)
        };
        if !supported {
            bail!("{dpi} DPI is not supported by this Pulsar sensor");
        }
        self.with_device_control(|| {
            let current_stage = self.read_flash(flash::CURRENT_DPI, 2)?[0].min(7) as u16;
            let address = flash::DPI_VALUES + current_stage * 4;
            self.write_flash(address, &self.encode_dpi(dpi))?;
            let confirmed = self.decode_dpi(&self.read_flash(address, 4)?);
            match confirmed {
                Some(value) if value == dpi => Ok(value),
                Some(value) => bail!("the mouse kept {value} DPI instead of {dpi} DPI"),
                None => bail!("the mouse did not confirm the requested DPI"),
            }
        })
    }

    fn encode_dpi(&self, dpi: u32) -> [u8; 4] {
        if self.vgn_dpi {
            encode_vgn_dpi(dpi)
        } else {
            encode_dpi(dpi)
        }
    }

    fn decode_dpi(&self, data: &[u8]) -> Option<u32> {
        if self.vgn_dpi {
            decode_vgn_dpi(data)
        } else {
            decode_dpi(data)
        }
    }

    /// Wraps a flash read/write in the receiver's host-control handshake:
    /// entered before the operation, always exited afterward (best-effort -
    /// leaving the receiver stuck in host-control mode would also break its
    /// normal button/movement reporting).
    fn with_device_control<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        self.set_device_online(true)?;
        let result = operation();
        let _ = self.set_device_online(false);
        result
    }

    fn set_device_online(&self, enabled: bool) -> Result<()> {
        for _ in 0..20 {
            let mut packet = [0u8; PACKET_LENGTH];
            packet[0] = command::DEVICE_ONLINE;
            packet[5] = enabled as u8;
            let response = self.exchange(packet)?;
            let label = if enabled {
                "host-control entry"
            } else {
                "host-control exit"
            };
            assert_accepted(&response, label)?;
            if response[9] != 1 {
                if enabled && response[5] != 1 {
                    bail!("the Pulsar mouse is offline - move it or click a button, then retry");
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        bail!("the Pulsar receiver stayed busy")
    }

    fn read_flash(&self, address: u16, length: usize) -> Result<Vec<u8>> {
        let mut result = vec![0u8; length];
        let mut offset = 0usize;
        while offset < length {
            let count = (length - offset).min(10);
            let mut packet = [0u8; PACKET_LENGTH];
            packet[0] = command::READ_FLASH_DATA;
            let current = address + offset as u16;
            packet[2] = (current >> 8) as u8;
            packet[3] = (current & 0xff) as u8;
            packet[4] = count as u8;
            let response = self.exchange(packet)?;
            assert_accepted(&response, "configuration read")?;
            result[offset..offset + count].copy_from_slice(&response[5..5 + count]);
            offset += count;
        }
        Ok(result)
    }

    fn write_flash(&self, address: u16, data: &[u8]) -> Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            let count = (data.len() - offset).min(10);
            let mut packet = [0u8; PACKET_LENGTH];
            packet[0] = command::WRITE_FLASH_DATA;
            let current = address + offset as u16;
            packet[2] = (current >> 8) as u8;
            packet[3] = (current & 0xff) as u8;
            packet[4] = count as u8;
            packet[5..5 + count].copy_from_slice(&data[offset..offset + count]);
            let response = self.exchange(packet)?;
            assert_accepted(&response, "configuration write")?;
            offset += count;
        }
        Ok(())
    }

    fn write_checked_byte(&self, address: u16, value: u8) -> Result<()> {
        self.write_flash(
            address,
            &[value, (0x55u16.wrapping_sub(value as u16) & 0xff) as u8],
        )
    }

    fn query(&self, command: u8, parameters: &[u8]) -> Result<[u8; PACKET_LENGTH]> {
        if parameters.len() > 10 {
            bail!("Pulsar queries support at most 10 parameter bytes");
        }
        let mut packet = [0u8; PACKET_LENGTH];
        packet[0] = command;
        packet[4] = parameters.len() as u8;
        packet[5..5 + parameters.len()].copy_from_slice(parameters);
        self.exchange(packet)
    }

    /// Writes report 8 and waits for the matching input report (same command
    /// byte echoed back), ignoring any other unsolicited reports in between.
    fn exchange(&self, mut packet: [u8; PACKET_LENGTH]) -> Result<[u8; PACKET_LENGTH]> {
        packet[PACKET_LENGTH - 1] = packet_checksum(&packet);
        let command = packet[0];
        let mut frame = [0u8; PACKET_LENGTH + 1];
        frame[0] = CONFIG_REPORT_ID;
        frame[1..].copy_from_slice(&packet);
        self.device.write(&frame).with_context(|| {
            format!("could not write Pulsar report 8 (command 0x{command:02x})")
        })?;

        let deadline = Instant::now() + EXCHANGE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("the Pulsar mouse did not answer command 0x{command:02x}");
            }
            let mut buffer = [0u8; PACKET_LENGTH + 1];
            let read = self
                .device
                .read_timeout(&mut buffer, remaining.as_millis().max(1) as i32)
                .context("could not read a Pulsar HID report")?;
            if read == 0 {
                continue;
            }
            // Some backends prefix the report id, some don't - accept both.
            let body = if read == buffer.len() && buffer[0] == CONFIG_REPORT_ID {
                &buffer[1..read]
            } else {
                &buffer[..read.min(PACKET_LENGTH)]
            };
            if body.first() == Some(&command) {
                let mut response = [0u8; PACKET_LENGTH];
                let copy_len = body.len().min(PACKET_LENGTH);
                response[..copy_len].copy_from_slice(&body[..copy_len]);
                return Ok(response);
            }
        }
    }
}

fn assert_accepted(response: &[u8; PACKET_LENGTH], operation: &str) -> Result<()> {
    if response[1] != 0 {
        bail!(
            "the Pulsar receiver rejected the {operation} (status {})",
            response[1]
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_cover_pulsar_vendor_and_the_4k_receiver() {
        // Pulsar's own vendor id, any product.
        assert!(is_candidate(VENDOR_ID, 0x0001));
        // Pulsar 4K Wireless Receiver on CompX's shared vendor id.
        assert!(is_candidate(0x3554, 0xf509));
        // Other products on CompX's shared vendor id stay with their brands.
        assert!(!is_candidate(0x3554, 0xfb56));
        assert!(!is_candidate(0x3554, 0xf515));
        assert!(!is_candidate(0x3554, 0xf500));
        assert!(!is_candidate(0x3554, 0xf54f));
        // Other vendors are never touched.
        assert!(!is_candidate(0x046d, 0xf509));
    }

    #[test]
    fn only_the_4k_receiver_uses_the_flat_dpi_encoding() {
        assert!(!uses_vgn_dpi(VENDOR_ID));
        assert!(uses_vgn_dpi(COMPX_VENDOR_ID));
    }

    #[test]
    fn vgn_dpi_round_trips_through_encode_and_decode() {
        for dpi in [50, 400, 800, 1600, 12_800, 13_000, 25_950, 26_000] {
            assert!(is_vgn_dpi_option(dpi));
            let encoded = encode_vgn_dpi(dpi);
            assert_eq!(
                decode_vgn_dpi(&encoded),
                Some(dpi),
                "dpi={dpi} encoded={encoded:?}"
            );
        }
    }

    #[test]
    fn vgn_dpi_matches_the_web_apps_flat_50_step_bytes() {
        // pulsarVgnEncodeDpi(800): encoded 15 -> [15, 15, 0, 0x55 - 30].
        assert_eq!(encode_vgn_dpi(800), [15, 15, 0, 0x37]);
        // The same bytes mean 160 DPI on the 0x3710 codec, 800 here.
        assert_eq!(decode_dpi(&[15, 15, 0, 0x37]), Some(160));
        assert_eq!(decode_vgn_dpi(&[15, 15, 0, 0x37]), Some(800));
        assert!(!is_vgn_dpi_option(25));
        assert!(!is_vgn_dpi_option(425));
        assert!(!is_vgn_dpi_option(26_050));
    }

    #[test]
    fn dpi_round_trips_through_encode_and_decode() {
        for dpi in [400, 800, 1600, 3200, 10_000, 10_050, 20_000, 30_100, 32_000] {
            let encoded = encode_dpi(dpi);
            assert_eq!(
                decode_dpi(&encoded),
                Some(dpi),
                "dpi={dpi} encoded={encoded:?}"
            );
        }
    }

    #[test]
    fn polling_rate_round_trips_through_encode_and_decode() {
        for rate in POLLING_RATES {
            let encoded = encode_polling_rate(rate).unwrap();
            assert_eq!(
                decode_polling_rate(encoded),
                Some(rate),
                "rate={rate} encoded={encoded}"
            );
        }
    }

    #[test]
    fn unsupported_polling_rate_is_rejected() {
        assert!(encode_polling_rate(333).is_err());
    }

    #[test]
    fn dpi_options_cover_the_full_range_in_documented_steps() {
        let options = dpi_options();
        assert_eq!(options.first(), Some(&10));
        assert_eq!(options.last(), Some(&32_000));
        assert!(options.contains(&800));
        assert!(options.contains(&10_050));
        assert!(options.contains(&30_100));
    }

    #[test]
    fn packet_checksum_matches_the_hardware_verified_pulsar_formula() {
        // 0x55 - (CONFIG_REPORT_ID + sum(bytes[0..14])) & 0xff, over a
        // deviceOnline(true) packet - mirrors pulsarPacketChecksum in
        // mouse-protocol/src/pulsar/index.ts.
        let mut packet = [0u8; PACKET_LENGTH];
        packet[0] = command::DEVICE_ONLINE;
        packet[5] = 1;
        let checksum = packet_checksum(&packet);
        let mut sum: u32 = CONFIG_REPORT_ID as u32;
        for byte in &packet[..PACKET_LENGTH - 1] {
            sum += *byte as u32;
        }
        assert_eq!(checksum, (0x55u32.wrapping_sub(sum & 0xff) & 0xff) as u8);
    }
}
