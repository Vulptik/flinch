//! The overlay colour palette, in RGB. Platform-free: each renderer converts at its own boundary
//! (GDI/BGRA on Windows, Slint colours on Linux).

// Panels sit a step above the dimmed capture so they read as raised chrome.
pub const SURFACE: [u8; 3] = [30, 30, 34];
pub const OUTLINE: [u8; 3] = [64, 64, 72];
/// Resting button tile, one step above the surface.
pub const TILE: [u8; 3] = [42, 42, 48];
pub const HOVER: [u8; 3] = [58, 58, 66];
pub const ACTIVE: [u8; 3] = [72, 36, 41];
pub const ACCENT: [u8; 3] = [239, 68, 68];
/// Selected tool or option: a solid accent tile with a white icon or label.
#[cfg(windows)]
pub const SELECTED: [u8; 3] = ACCENT;
pub const SELECTED_ICON: [u8; 3] = [255, 255, 255];
pub const TEXT: [u8; 3] = [240, 240, 245];
pub const MUTED: [u8; 3] = [150, 150, 161];
pub const SECONDARY_TEXT: [u8; 3] = [174, 174, 185];
pub const DISABLED: [u8; 3] = [100, 100, 110];
pub const ACTIVE_ICON: [u8; 3] = [255, 115, 115];
pub const SEPARATOR: [u8; 3] = [64, 64, 72];
