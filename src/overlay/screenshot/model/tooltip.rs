//! Hover tooltips naming each toolbar button and its shortcut, as Windows toolbars show them, and
//! when the error details show. The shells paint them.

use std::time::{Duration, Instant};

use super::EditorModel;
use crate::overlay::motion::Tween;
use crate::overlay::selection::controller::SelectionControllerState;

/// The Windows tooltip initial delay; moving to a neighbor while one shows switches at once.
pub(in crate::overlay::screenshot) const TOOLTIP_DELAY: Duration = Duration::from_millis(500);
/// Crossing the gap between buttons keeps tooltips in their shown state.
pub(in crate::overlay::screenshot) const RESHOW_GRACE: Duration = Duration::from_millis(300);
/// How long tooltips and error details take to fade in or out.
pub(in crate::overlay::screenshot) const FADE: Duration = Duration::from_millis(140);

/// Catalog copy for a toolbar button: its name, then its shortcut in parentheses when it has one.
pub(in crate::overlay::screenshot) fn tooltip_key(button: i32) -> Option<&'static str> {
  Some(match button {
    0 => "annotation_tool_adjust_area",
    12 => "annotation_tool_select",
    1 => "annotation_tool_pen",
    8 => "annotation_tool_highlighter",
    2 => "annotation_tool_arrow",
    3 => "annotation_tool_rectangle",
    4 => "annotation_tool_ellipse",
    16 => "annotation_tool_blur",
    13 => "annotation_tool_text",
    14 => "annotation_tool_marker",
    7 => "annotation_tool_color",
    11 => "annotation_tool_size",
    5 => "annotation_tool_undo",
    6 => "annotation_tool_redo",
    _ => return None,
  })
}

/// The copy for this platform: macOS names its shortcuts with ⌘ and ⇧.
#[cfg(target_os = "macos")]
fn platform_key(key: &'static str) -> &'static str {
  match key {
    "annotation_tool_undo" => "annotation_tool_undo_macos",
    "annotation_tool_redo" => "annotation_tool_redo_macos",
    "annotation_tool_redact_text" => "annotation_tool_redact_text_macos",
    _ => key,
  }
}

#[cfg(not(target_os = "macos"))]
fn platform_key(key: &'static str) -> &'static str {
  key
}

pub(in crate::overlay::screenshot) struct ButtonTip {
  /// The hovered button and when the hover began.
  hovered: Option<(i32, Instant)>,
  /// The button whose tooltip is drawn, kept while it fades out.
  pub(in crate::overlay::screenshot) shown: Option<i32>,
  showing: bool,
  /// When a shown tooltip last lost its button, for crossing gaps without the delay.
  hidden_at: Option<Instant>,
  /// A clicked button stays quiet until the pointer leaves it.
  dismissed: Option<i32>,
  pub(in crate::overlay::screenshot) fade: Tween,
  frame_pending: bool,
}

impl ButtonTip {
  pub fn new() -> Self {
    Self {
      hovered: None,
      shown: None,
      showing: false,
      hidden_at: None,
      dismissed: None,
      fade: Tween::new(0.0, FADE, Instant::now()),
      frame_pending: false,
    }
  }

  /// Advances the tooltip for the button under the pointer, or `None` when none may show one.
  pub fn update(&mut self, candidate: Option<i32>, pressed: bool, now: Instant, animate: bool) {
    if pressed {
      self.dismissed = candidate;
      self.hovered = None;
      self.shown = None;
      self.showing = false;
      self.hidden_at = None;
      self.fade.target(0.0, now, false);
      self.frame_pending = false;
      return;
    }
    if self.dismissed.is_some() && candidate != self.dismissed {
      self.dismissed = None;
    }
    match candidate.filter(|button| Some(*button) != self.dismissed) {
      None => {
        self.hovered = None;
        if self.showing {
          self.hidden_at = Some(now);
        }
        self.showing = false;
      },
      Some(button) => {
        if self.hovered.map(|(hovered, _)| hovered) != Some(button) {
          self.hovered = Some((button, now));
          let recent = self
            .hidden_at
            .is_some_and(|hidden| now.saturating_duration_since(hidden) < RESHOW_GRACE);
          if self.showing || recent {
            self.shown = Some(button);
            self.showing = true;
          }
        }
        if self
          .hovered
          .is_some_and(|(_, since)| now.saturating_duration_since(since) >= TOOLTIP_DELAY)
        {
          self.shown = Some(button);
          self.showing = true;
        }
      },
    }
    self
      .fade
      .target(u8::from(self.showing) as f32, now, animate);
    if !self.showing && self.fade.value(now) == 0.0 {
      self.shown = None;
    }
    self.frame_pending = animate && self.fade.active(now);
  }

  /// Whether a frame is still owed: a fade in progress, or a hover waiting for its delay.
  #[cfg(windows)]
  pub fn active(&self) -> bool {
    self.frame_pending || (self.hovered.is_some() && !self.showing)
  }

  /// Whether the next tick must repaint; waiting for the delay paints nothing.
  #[cfg(windows)]
  pub fn repaint_due(&self, now: Instant) -> bool {
    self.frame_pending
      || (!self.showing
        && self
          .hovered
          .is_some_and(|(_, since)| now.saturating_duration_since(since) >= TOOLTIP_DELAY))
  }

  #[cfg(all(test, windows))]
  pub fn shown(&self) -> Option<i32> {
    self.shown.filter(|_| self.showing)
  }

  #[cfg(all(test, windows))]
  pub fn show_now(&mut self, button: i32) {
    self.hovered = Some((button, Instant::now()));
    self.shown = Some(button);
    self.showing = true;
    self.fade.target(1.0, Instant::now(), false);
  }
}

impl EditorModel {
  /// The catalog copy a button's tooltip shows; with Blur chosen, the size button redacts text.
  pub(in crate::overlay::screenshot) fn tip_key(&self, button: i32) -> Option<&'static str> {
    if button == 11 && self.blur_mode() {
      Some(platform_key("annotation_tool_redact_text"))
    } else {
      tooltip_key(button).map(platform_key)
    }
  }

  /// The button that may show a name tooltip: hovered (`hovered`, one of the shell's `actions`),
  /// idle, and not covered by other chrome.
  pub(in crate::overlay::screenshot) fn tip_candidate(
    &self,
    controller: &SelectionControllerState,
    hovered: Option<i32>,
    actions: &[i32],
  ) -> Option<i32> {
    if !controller.interaction.is_confirmed_idle()
      || self.color_open
      || self.width_open
      || self.error_details_pinned
    {
      return None;
    }
    let error_button = self.toolbar_error().map(|(_, button)| button);
    hovered.filter(|key| actions.contains(key) && Some(*key) != error_button)
  }

  /// Whether the error details show: pinned, or the pointer on the button that failed.
  pub(in crate::overlay::screenshot) fn error_details_shown(
    &self,
    controller: &SelectionControllerState,
    hovered: Option<i32>,
  ) -> bool {
    controller.interaction.is_confirmed_idle()
      && !self.color_open
      && !self.width_open
      && self
        .toolbar_error()
        .is_some_and(|(_, button)| self.error_details_pinned || hovered == Some(button))
  }
}
