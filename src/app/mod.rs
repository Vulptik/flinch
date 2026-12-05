// src/app/mod.rs
// Application setup and lifecycle management

pub mod bootstrap;
pub mod context;
#[cfg(not(windows))]
#[path = "desktop_entry_linux.rs"]
pub(crate) mod desktop_entry;
#[cfg(test)]
pub(crate) mod headless;
pub mod hotkeys;
pub mod icon;
#[cfg(windows)]
pub mod instance;
#[cfg(not(windows))]
#[path = "instance_linux.rs"]
pub mod instance;
#[cfg(windows)]
pub mod platform;
#[cfg(not(windows))]
#[path = "platform_linux.rs"]
pub mod platform;
pub mod runtime;
pub mod tray;
#[cfg(windows)]
pub(crate) mod tray_menu;
#[cfg(not(windows))]
#[path = "tray_menu_linux.rs"]
pub(crate) mod tray_menu;
#[cfg(windows)]
mod tray_theme;

// Re-export public API
pub use tray::{apply_tray_labels, setup_tray_icon, update_tray_recording_state};
