//! macOS preferences the settings windows follow.

/// The Accessibility "Reduce motion" switch, which the app's own overlays follow too:
/// transitions run unless it is on.
pub fn motion_enabled() -> bool {
  !objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}
