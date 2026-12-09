//! Editor state shared by every platform: the drawings and their history, the chosen tool and
//! style, the selection, and the toolbar's plain flags. The Windows editor holds one beside its
//! native resources (text field, chrome renderers, scene cache, cursors).

mod document;
mod highlight;
mod keys;
mod lifecycle;
mod objects;
mod press;
pub(super) mod redact;
mod scene;
mod text;
mod text_box;
mod text_edit;
mod toolbar;
pub(super) mod tooltip;

pub(super) use keys::KeyEffect;
#[cfg(all(test, windows))]
pub(super) use keys::shortcut_tool;
#[cfg(all(test, windows))]
pub(super) use objects::constrained_endpoint;
pub(super) use press::CanvasPress;
pub(super) use press::ToolbarEffect;
#[cfg(windows)]
pub(super) use scene::SelectionHandles;
pub(super) use scene::chrome_bounds;
#[cfg(windows)]
pub(super) use text_box::{contains, inset};
pub(super) use text_box::{
  dragged_wrap_width, editing_bounds, text_border_hit, text_box_bounds, text_input_rect,
  text_width_handle, width_handle_hit,
};
pub(super) use text_edit::{FONT_SIZES, initial_wrap_width, text_label};

use super::history::History;
use crate::overlay::selection::Rect;
use crate::screenshot::annotations::{Annotation, TextAppearance, Tool};

pub(super) const COLORS: [[u8; 3]; 12] = [
  [239, 68, 68],
  [250, 204, 21],
  [59, 130, 246],
  [255, 255, 255],
  [0, 0, 0],
  [156, 163, 175],
  [249, 115, 22],
  [34, 197, 94],
  [6, 182, 212],
  [168, 85, 247],
  [236, 72, 153],
  [132, 204, 22],
];

/// The longest gap between two clicks that still makes a double click, in milliseconds.
#[cfg(windows)]
fn double_click_ms() -> u128 {
  // SAFETY: read-only Windows double-click interval; input remains on the overlay thread.
  unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() as u128 }
}

/// The longest gap between two clicks that still makes a double click, in milliseconds: the
/// Double-Click Speed set in System Settings.
#[cfg(target_os = "macos")]
fn double_click_ms() -> u128 {
  (objc2_app_kit::NSEvent::doubleClickInterval() * 1000.0).round() as u128
}

/// The longest gap between two clicks that still makes a double click, in milliseconds: the
/// desktop's setting where GNOME exposes one, otherwise GTK's 400 ms default.
#[cfg(target_os = "linux")]
fn double_click_ms() -> u128 {
  static INTERVAL: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
  *INTERVAL.get_or_init(|| {
    std::process::Command::new("gsettings")
      .args(["get", "org.gnome.desktop.peripherals.mouse", "double-click"])
      .output()
      .ok()
      .filter(|output| output.status.success())
      .and_then(|output| parse_interval(&String::from_utf8_lossy(&output.stdout)))
      .unwrap_or(400)
  })
}

/// Reads gsettings' `int32 400` or `400` reply.
#[cfg(any(target_os = "linux", test))]
fn parse_interval(reply: &str) -> Option<u128> {
  let value = reply.trim();
  let value = value.strip_prefix("int32 ").unwrap_or(value);
  value
    .parse::<u128>()
    .ok()
    .filter(|ms| (1..=5000).contains(ms))
}

#[cfg(test)]
mod tests {
  #[test]
  fn gsettings_interval_replies_parse() {
    assert_eq!(super::parse_interval("int32 400\n"), Some(400));
    assert_eq!(super::parse_interval("250"), Some(250));
    assert_eq!(super::parse_interval("int32 0"), None);
    assert_eq!(super::parse_interval("nonsense"), None);
  }
}

#[derive(Clone, Copy)]
pub(super) enum DrawingLimit {
  Drawings,
  Stroke,
  Marker,
  Identifier,
}

pub(super) const TOOLS: [Tool; 5] = [
  Tool::Select,
  Tool::Pen,
  Tool::Arrow,
  Tool::Rectangle,
  Tool::Ellipse,
];

pub(super) struct ObjectMove {
  pub(super) index: usize,
  pub(super) before: Annotation,
  pub(super) preview: Annotation,
  pub(super) start: (i32, i32),
}

pub(crate) struct EditorModel {
  pub(super) crop_anchor: Option<Rect>,
  pub(super) group_selection: Vec<u64>,
  pub(super) group_move: Vec<ObjectMove>,
  pub(super) text_size: i32,
  pub(super) text_appearance: TextAppearance,
  pub(super) resizing_text: bool,
  pub(super) last_text_click: Option<(u64, std::time::Instant, (f64, f64))>,
  pub(super) text_error: bool,
  // The toolbar hover and error-badge state of the Windows editor.
  #[cfg(windows)]
  pub(super) hover_key: Option<i32>,
  #[cfg(windows)]
  pub(super) error_frame_pending: bool,
  pub(super) error_details_pinned: bool,
  pub(super) error_button: Option<i32>,
  pub(super) object_mode: bool,
  pub(super) selected: Option<u64>,
  pub(super) moving: Option<ObjectMove>,
  pub(super) geometry_handle: Option<usize>,
  pub(super) node_mode: Option<u64>,
  pub(super) node_indices: Vec<usize>,
  pub(super) selected_node: Option<usize>,
  pub(super) last_path_click: Option<(u64, std::time::Instant, (f64, f64))>,
  pub annotations: Vec<Annotation>,
  pub(super) history: History,
  pub(super) next_id: u64,
  pub(super) document_revision: u64,
  pub(super) draft: Option<Annotation>,
  pub(super) tool: Tool,
  pub(super) color: usize,
  pub(super) width: i32,
  pub(super) toolbar_press: bool,
  pub(super) toolbar_position: Option<(i32, i32)>,
  pub(super) width_open: bool,
  pub(super) text_style_open: bool,
  pub(super) color_open: bool,
  pub(super) limited: Option<DrawingLimit>,
  /// A Redact All Text outcome shown on its button: nothing found, too large or failed.
  pub(super) redact_notice: Option<&'static str>,
  pub(super) pen_compactions: u8,
  pub(super) render_failed: bool,
}
