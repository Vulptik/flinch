//! Redact All Text on Windows: the shared jobs (`model/redact.rs`) report their end by posting
//! `READY` to the overlay window, whose handler repaints.

use std::sync::Arc;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

#[cfg(test)]
pub(super) use super::super::model::redact::Bounds;
use super::super::model::redact::Notify;
pub(super) use super::super::model::redact::{Mode, Redaction};
use super::AnnotationEditor;
#[cfg(test)]
use crate::ocr::TextBox;
use crate::overlay::selection_core::SelectionControllerState;

/// Posted to the overlay window when a detection job ends; `WPARAM` carries the job id.
pub(crate) const READY: u32 = WM_APP + 39;

/// Posts `READY` with the job's id to the overlay window.
fn notify(hwnd: HWND) -> Notify {
  let window = hwnd.0 as isize;
  Arc::new(move |id| {
    // SAFETY: posting to a window that has since closed fails harmlessly; nothing is borrowed.
    if let Err(error) = unsafe {
      PostMessageW(
        Some(HWND(window as *mut _)),
        READY,
        WPARAM(id as usize),
        LPARAM(0),
      )
    } {
      tracing::debug!(%error, "Text redaction finished after its overlay closed");
    }
  })
}

impl AnnotationEditor {
  /// The confirmed crop in whole capture pixels, inside the frozen capture.
  #[cfg(test)]
  pub(super) fn redaction_crop(&self, controller: &SelectionControllerState) -> Option<Bounds> {
    Redaction::crop(
      controller,
      self
        .frozen
        .as_ref()
        .map(|frozen| (frozen.width, frozen.height)),
    )
  }

  /// Starts finding the crop's lines in the background, unless that crop's job already runs.
  /// Redact All Text covers them; the Highlighter snaps to them.
  pub(super) fn prefetch_redaction(&mut self, controller: &SelectionControllerState, hwnd: HWND) {
    let frozen = self
      .frozen
      .as_ref()
      .map(|frozen| (&frozen.rgba, frozen.width, frozen.height));
    self
      .redaction
      .start(controller, frozen, Mode::All, notify(hwnd));
  }

  /// Redact All Text, from the toolbar button or Shift+B.
  pub(super) fn redact_all_text(&mut self, controller: &SelectionControllerState, hwnd: HWND) {
    self.request_redaction(controller, hwnd, Mode::All);
  }

  /// Redacts only sensitive text, from Shift+click on the button or Ctrl+Shift+B.
  pub(super) fn redact_sensitive_text(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
  ) {
    self.request_redaction(controller, hwnd, Mode::Sensitive);
  }

  fn request_redaction(&mut self, controller: &SelectionControllerState, hwnd: HWND, mode: Mode) {
    let frozen = self
      .frozen
      .as_ref()
      .map(|frozen| (&frozen.rgba, frozen.width, frozen.height));
    self
      .redaction
      .request(&mut self.model, controller, frozen, mode, notify(hwnd));
  }

  /// A detection job ended; `id` tells stale jobs apart.
  pub fn redaction_ready(&mut self, controller: &SelectionControllerState, hwnd: HWND, id: u64) {
    let frozen = self
      .frozen
      .as_ref()
      .map(|frozen| (&frozen.rgba, frozen.width, frozen.height));
    if self
      .redaction
      .ready(&mut self.model, controller, frozen, id, notify(hwnd))
    {
      super::layout::invalidate(hwnd);
    }
  }

  /// Adds one Blur drawing per line, as one undo step.
  #[cfg(test)]
  pub(super) fn cover_lines(&mut self, lines: &[TextBox], crop: Bounds) {
    self.model.cover_lines(lines, crop);
  }
}

#[cfg(test)]
#[path = "redact_tests.rs"]
mod tests;
