//! Core overlay infrastructure - shared utilities for all overlay types
//!
//! ## Module Structure
//! - `window_detection` - Detect windows under cursor for snap-to-window
//! - `marks` - Selection corner bracket geometry
//! - `placement` - Shared monitor-aware placement helpers for overlay chrome
//! - `window_snapshot` - Platform-free snap queries over a frozen window snapshot

pub mod marks;
pub mod placement;
#[cfg(windows)]
pub mod window_detection;
pub mod window_snapshot;

pub use placement::place_toolbar_near_selection;
#[cfg(windows)]
pub use window_detection::{
  DetectedWindow, detect_window_at_overlay_point, detect_window_at_point,
};
