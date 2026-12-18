pub mod api;
pub mod applications;
pub mod buttons;
pub mod changelog;
pub mod config;
pub mod devices;
pub mod drivers;
pub mod games;
mod hid;
pub mod hid_access;
#[cfg(target_os = "linux")]
pub mod kwin_focus;
pub mod local_targets;
pub mod macro_library;
pub mod platform;
pub mod remote_image;
pub mod service;
pub mod updater;

pub const BRIDGE_PORT: u16 = 17_846;
pub const BRIDGE_VERSION: &str = env!("CARGO_PKG_VERSION");
