//! How overlay chrome text is set: size and weight, and whether it starts at the rect's leading
//! edge or sits centered in it.

use super::constants::LABEL_SIZE;

#[derive(Clone, Copy, PartialEq)]
pub struct TextStyle {
  pub size: f32,
  pub semibold: bool,
  pub leading: bool,
}

impl TextStyle {
  pub const LABEL: Self = Self {
    size: LABEL_SIZE,
    semibold: false,
    leading: false,
  };
  #[cfg(any(windows, target_os = "linux"))]
  pub const DIMENSIONS: Self = Self {
    size: 18.0,
    semibold: true,
    leading: false,
  };
  #[cfg(windows)]
  pub const COORDINATES: Self = Self {
    size: 13.0,
    semibold: false,
    leading: false,
  };
  #[cfg(any(windows, target_os = "linux"))]
  pub const TITLE: Self = Self {
    size: 15.0,
    semibold: true,
    leading: true,
  };
  #[cfg(any(windows, target_os = "linux"))]
  pub const DETAILS: Self = Self {
    size: 13.0,
    semibold: false,
    leading: true,
  };

  /// The same style at a monitor's UI scale, as a scaled scene records it.
  #[cfg(windows)]
  pub fn scaled(self, scale: f32) -> Self {
    Self {
      size: self.size * scale,
      ..self
    }
  }
}
