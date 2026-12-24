use std::path::PathBuf;

pub const NOTIFICATION_THUMB_SIZE: u32 = 48;

/// Thumbnail image data (pre-downscaled RGBA pixels).
#[derive(Clone)]
pub struct ThumbnailImage {
  pub rgba: Vec<u8>,
  pub width: u32,
  pub height: u32,
}

/// Action performed when the user clicks the notification toast.
pub enum ClickAction {
  /// Open Explorer with the file selected.
  OpenFolder(PathBuf),
}

/// A notification to display as an overlay toast.
pub struct NotificationRequest {
  pub title: String,
  pub body: String,
  pub thumbnail: Option<ThumbnailImage>,
  pub click_action: Option<ClickAction>,
  /// Whether to play the notification sound (still gated by global `notification_sound` config).
  pub play_sound: bool,
  /// Failures remain visible when routine capture notifications are disabled.
  pub critical: bool,
  /// A transient status becomes obsolete when its producer completes.
  pub completed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
  pub processing: Option<ProcessingFeedback>,
}

impl NotificationRequest {
  pub fn should_display(&self, notifications_enabled: bool) -> bool {
    !self.is_obsolete() && (self.critical || notifications_enabled)
  }

  pub fn is_obsolete(&self) -> bool {
    self
      .completed
      .as_ref()
      .is_some_and(|done| done.load(std::sync::atomic::Ordering::Acquire))
  }
}

/// Which notification settings do something on this desktop.
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SettingsApplied {
  /// The corner: only Flinch's own cards follow it.
  pub(crate) position: bool,
  /// The duration, which some services ignore.
  pub(crate) duration: bool,
}

#[cfg(any(windows, target_os = "linux"))]
const MARGIN: i32 = 16;
/// Kept clear at the top or bottom screen edge on top of the margin, as above the taskbar.
#[cfg(any(windows, target_os = "linux"))]
const EDGE_CLEARANCE: i32 = 50;

/// The text as one line a toast can show.
#[cfg(any(windows, target_os = "linux"))]
pub(super) fn single_line(text: &str) -> String {
  text
    .chars()
    .take(512)
    .map(|c| if c.is_control() { ' ' } else { c })
    .collect()
}

/// Which corner of the screen the toast appears in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NotificationPosition {
  TopLeft,
  TopRight,
  BottomLeft,
  BottomRight,
}

impl NotificationPosition {
  pub fn from_config(position: &crate::config::NotificationPosition) -> Self {
    match position {
      crate::config::NotificationPosition::TopLeft => Self::TopLeft,
      crate::config::NotificationPosition::TopRight => Self::TopRight,
      crate::config::NotificationPosition::BottomLeft => Self::BottomLeft,
      crate::config::NotificationPosition::BottomRight => Self::BottomRight,
    }
  }

  /// Returns true if the toast should slide in from the right edge.
  pub fn slides_from_right(&self) -> bool {
    matches!(self, Self::TopRight | Self::BottomRight)
  }

  /// Returns true if the toast is positioned at the bottom.
  pub fn is_bottom(&self) -> bool {
    matches!(self, Self::BottomLeft | Self::BottomRight)
  }

  /// The top-left of a toast of `size` in this corner of `monitor` (left, top, width, height).
  #[cfg(any(windows, target_os = "linux"))]
  pub(super) fn place(self, monitor: (i32, i32, i32, i32), size: (i32, i32)) -> (i32, i32) {
    let (left, top, width, height) = monitor;
    let x = if self.slides_from_right() {
      left + width - size.0 - MARGIN
    } else {
      left + MARGIN
    };
    let y = if self.is_bottom() {
      top + height - size.1 - MARGIN - EDGE_CLEARANCE
    } else {
      top + MARGIN + EDGE_CLEARANCE
    };
    (x, y)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn from_config_maps_supported_values() {
    assert_eq!(
      NotificationPosition::from_config(&crate::config::NotificationPosition::TopLeft),
      NotificationPosition::TopLeft
    );
    assert_eq!(
      NotificationPosition::from_config(&crate::config::NotificationPosition::TopRight),
      NotificationPosition::TopRight
    );
    assert_eq!(
      NotificationPosition::from_config(&crate::config::NotificationPosition::BottomLeft),
      NotificationPosition::BottomLeft
    );
    assert_eq!(
      NotificationPosition::from_config(&crate::config::NotificationPosition::BottomRight),
      NotificationPosition::BottomRight
    );
  }
  #[test]
  fn slides_from_right_matches_right_side_positions() {
    assert!(!NotificationPosition::TopLeft.slides_from_right());
    assert!(NotificationPosition::TopRight.slides_from_right());
    assert!(!NotificationPosition::BottomLeft.slides_from_right());
    assert!(NotificationPosition::BottomRight.slides_from_right());
  }

  #[test]
  #[cfg(any(windows, target_os = "linux"))]
  fn a_toast_sits_in_its_corner_of_the_monitor() {
    use NotificationPosition as P;
    let monitor = (1920, -100, 1280, 720);
    let place = |position: P| position.place(monitor, (340, 76));
    assert_eq!(place(P::TopLeft), (1936, -34));
    assert_eq!(place(P::TopRight), (2844, -34));
    assert_eq!(place(P::BottomLeft), (1936, 478));
    assert_eq!(place(P::BottomRight), (2844, 478));
  }

  #[test]
  fn is_bottom_matches_bottom_positions() {
    assert!(!NotificationPosition::TopLeft.is_bottom());
    assert!(!NotificationPosition::TopRight.is_bottom());
    assert!(NotificationPosition::BottomLeft.is_bottom());
    assert!(NotificationPosition::BottomRight.is_bottom());
  }
}

/// Read by the overlay owner without acquiring the recorder lock.
#[derive(Clone)]
pub struct ProcessingFeedback {
  pub started: std::time::Instant,
  pub stage: std::sync::Arc<std::sync::atomic::AtomicU8>,
  pub labels: Vec<String>,
}
impl ProcessingFeedback {
  /// The current stage's label.
  pub fn label(&self) -> &str {
    let index = usize::from(self.stage.load(std::sync::atomic::Ordering::Acquire));
    self
      .labels
      .get(index)
      .or_else(|| self.labels.first())
      .map(String::as_str)
      .unwrap_or("")
  }

  /// The stage's label and the time spent so far.
  #[cfg(not(target_os = "macos"))]
  pub fn body(&self) -> String {
    let seconds = self.started.elapsed().as_secs();
    format!("{} · {}:{:02}", self.label(), seconds / 60, seconds % 60)
  }
}
