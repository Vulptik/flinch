//! The Linux screenshot editor: pointer, key and toolbar input for the shared `EditorModel`, its
//! live preview through the export's Skia renderer, and the selection chrome the Slint overlay
//! draws (`crates/settings/ui/selection-overlay.slint`). Everything a press, key or toolbar action
//! does is the model's, exactly as on Windows; this file only routes input the way the Windows
//! overlay does.
//!
//! Not on Linux yet: tooltips, error badges and dragging the toolbar.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, ensure};

use super::model::redact::{Mode, Notify, Redaction};
use super::model::tooltip::{ButtonTip, FADE};
use super::model::{
  CanvasPress, EditorModel, KeyEffect, ToolbarEffect, chrome_bounds, text_width_handle,
};
use crate::overlay::motion::Tween;
use crate::overlay::selection::controller::SelectionControllerState;
use crate::overlay::selection::{HitResult, Rect, hit_test};
use crate::screenshot::annotations::{Annotation, RECT, Tool};

mod text;
pub(crate) use text::TextField;

/// Toolbar actions in toolbar order, numbered as on Windows.
pub(crate) const ACTIONS: [i32; 14] = [0, 12, 1, 8, 2, 3, 4, 16, 13, 14, 7, 11, 5, 6];
/// Toolbar positions where a new group starts, after a separator: tools, then style, then history.
pub(crate) const GROUP_STARTS: [usize; 3] = [2, 10, 12];
/// The drawing colours, in the colour popover's order.
pub(crate) const COLORS: [[u8; 3]; 12] = super::model::COLORS;
/// The text sizes, in the font popover's order.
pub(crate) const FONT_SIZES: [i32; 6] = super::model::FONT_SIZES;

const VK_RETURN: u32 = 0x0D;
const VK_ESCAPE: u32 = 0x1B;
const VK_F1: u32 = 0x70;
/// Toolbar actions that style the open text instead of closing it: colour and size.
const FORMATTING: [i32; 2] = [7, 11];

/// One toolbar button's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ToolbarButton {
  pub(crate) action: i32,
  pub(crate) selected: bool,
  pub(crate) disabled: bool,
  /// Its popover is open.
  pub(crate) open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandleKind {
  Edit,
  /// A rounded rectangle's corner radius, or the selected path node.
  Accent,
  Rotation,
}

/// Selection chrome in capture pixels: outlines (closed polygons) and handle centres.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Chrome {
  pub(crate) outlines: Vec<[(f64, f64); 4]>,
  pub(crate) handles: Vec<(f64, f64, HandleKind)>,
}

/// The crop with its drawings painted, ready to show over the frozen frame.
pub(crate) struct Preview {
  pub(crate) rgba: Vec<u8>,
  pub(crate) width: u32,
  pub(crate) height: u32,
}

pub(crate) struct LinuxEditor {
  model: EditorModel,
  text_edit: Option<text::TextEdit>,
  text_serial: u64,
  /// The capture under the drawings, which Blur and text detection read.
  frozen: Option<(Arc<Vec<u8>>, u32, u32)>,
  /// Redact All Text, and the lines the Highlighter snaps to.
  redaction: Redaction,
  /// Detection jobs that ended, for the overlay thread to collect (`redaction_ready`).
  finished: Arc<Mutex<Vec<u64>>>,
  /// The toolbar button under the pointer, its name tooltip, and the error details' fade.
  hovered: Option<i32>,
  button_tip: ButtonTip,
  error_fade: Tween,
  /// A toolbar button was just clicked: its tooltip stays quiet until the pointer leaves it.
  tip_pressed: bool,
}

/// A tooltip the overlay shows: its text, the button it belongs to, and its opacity.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tip {
  pub(crate) text: String,
  pub(crate) button: i32,
  pub(crate) alpha: f32,
}

impl LinuxEditor {
  pub(crate) fn new() -> Self {
    Self {
      model: EditorModel::new(),
      text_edit: None,
      text_serial: 0,
      frozen: None,
      redaction: Redaction::default(),
      finished: Arc::default(),
      hovered: None,
      button_tip: ButtonTip::new(),
      error_fade: Tween::new(0.0, FADE, Instant::now()),
      tip_pressed: false,
    }
  }

  /// Where the user dragged the toolbar, in frame pixels; `None` keeps it beside the crop. A new
  /// crop lets go of it.
  pub(crate) fn toolbar_position(&self) -> Option<(i32, i32)> {
    self.model.toolbar_position
  }

  /// The grip was pressed: popovers close, as on Windows, while the toolbar follows the pointer.
  pub(crate) fn grab_toolbar(&mut self) {
    self.model.color_open = false;
    self.model.width_open = false;
    self.model.text_style_open = false;
  }

  /// The toolbar was dragged to `position`, in frame pixels.
  pub(crate) fn place_toolbar(&mut self, position: (i32, i32)) {
    self.model.toolbar_position = Some(position);
  }

  /// The pointer entered (`inside`) or left a toolbar button or its error badge.
  pub(crate) fn toolbar_hover(&mut self, action: i32, inside: bool) {
    if inside {
      self.hovered = Some(action);
    } else if self.hovered == Some(action) {
      self.hovered = None;
    }
  }

  /// Advances the name tooltip and the error details' fade.
  pub(crate) fn tick_tips(
    &mut self,
    controller: &SelectionControllerState,
    now: Instant,
    animate: bool,
  ) {
    let candidate = self.model.tip_candidate(controller, self.hovered, &ACTIONS);
    let pressed = std::mem::take(&mut self.tip_pressed);
    self.button_tip.update(candidate, pressed, now, animate);
    let show_error = self.model.error_details_shown(controller, self.hovered);
    self
      .error_fade
      .target(u8::from(show_error) as f32, now, animate);
  }

  /// The name tooltip as it shows now, if any.
  pub(crate) fn tooltip(&self, lang: &str, now: Instant) -> Option<Tip> {
    let button = self.button_tip.shown?;
    let alpha = self.button_tip.fade.value(now);
    let key = self.model.tip_key(button).filter(|_| alpha > 0.0)?;
    let text = crate::i18n::native_settings(lang, key).ok()?;
    Some(Tip {
      text,
      button,
      alpha,
    })
  }

  /// The button whose action failed or hit a limit; its badge marks it.
  pub(crate) fn error_button(&self) -> Option<i32> {
    self.model.toolbar_error().map(|(_, button)| button)
  }

  /// The error details as they show now, if any.
  pub(crate) fn error_details(&self, lang: &str, now: Instant) -> Option<Tip> {
    let (key, button) = self.model.toolbar_error()?;
    let alpha = self.error_fade.value(now);
    if alpha <= 0.0 {
      return None;
    }
    let text = crate::i18n::native_settings(lang, key).ok()?;
    Some(Tip {
      text,
      button,
      alpha,
    })
  }

  /// The editor over a frozen capture, which Blur and text detection read.
  pub(crate) fn over(rgba: Arc<Vec<u8>>, width: u32, height: u32) -> Self {
    Self {
      frozen: Some((rgba, width, height)),
      ..Self::new()
    }
  }

  /// Collects ended detection jobs. True when one of them may change what shows.
  pub(crate) fn redaction_ready(&mut self, controller: &SelectionControllerState) -> bool {
    let ids = match self.finished.lock() {
      Ok(mut ids) => std::mem::take(&mut *ids),
      Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    let mut changed = false;
    for id in ids {
      let notify = self.notify();
      let frozen = self
        .frozen
        .as_ref()
        .map(|(rgba, width, height)| (rgba, *width, *height));
      changed |= self
        .redaction
        .ready(&mut self.model, controller, frozen, id, notify);
    }
    changed
  }

  /// Queues an ended job's id for `redaction_ready`.
  fn notify(&self) -> Notify {
    let finished = Arc::clone(&self.finished);
    Arc::new(move |id| match finished.lock() {
      Ok(mut ids) => ids.push(id),
      Err(poisoned) => poisoned.into_inner().push(id),
    })
  }

  /// Starts finding the crop's lines (Blur and the Highlighter use them), or, with `request`,
  /// redacts the crop's text once its job ends.
  fn redaction(&mut self, controller: &SelectionControllerState, mode: Mode, request: bool) {
    let notify = self.notify();
    let frozen = self
      .frozen
      .as_ref()
      .map(|(rgba, width, height)| (rgba, *width, *height));
    if request {
      self
        .redaction
        .request(&mut self.model, controller, frozen, mode, notify);
    } else {
      self.redaction.start(controller, frozen, mode, notify);
    }
  }

  /// Blur is the tool, so the size button is Redact All Text.
  pub(crate) fn blur_mode(&self) -> bool {
    self.model.blur_mode()
  }

  /// Redact All Text waits for its detection job.
  pub(crate) fn redacting(&self) -> bool {
    self.redaction.busy()
  }

  /// The pointer reached Redact All Text: detection starts, so the click usually finds it done.
  pub(crate) fn redact_hovered(&mut self, controller: &SelectionControllerState) {
    if self.model.blur_mode() {
      self.redaction(controller, Mode::All, false);
    }
  }

  pub(crate) fn annotations(&self) -> Vec<Annotation> {
    self.model.annotations.clone()
  }

  /// True while a drawing gesture holds the pointer.
  pub(crate) fn gesture_active(&self) -> bool {
    self.model.draft.is_some() || self.model.moving.is_some() || self.model.toolbar_press
  }

  /// Changes whenever the preview's drawings may differ.
  pub(crate) fn revision(&self) -> u64 {
    self.model.document_revision
  }

  pub(crate) fn sync_crop(&mut self, controller: &mut SelectionControllerState) {
    self.model.sync_crop(controller);
  }

  pub(crate) fn clear(&mut self) {
    self.redaction.cancel();
    self.model.clear();
    self.text_edit = None;
  }

  pub(crate) fn reselect(&mut self) {
    self.redaction.cancel();
    self.model.reselect();
  }

  /// A left press, in the order the Windows editor checks it, minus the native toolbar (Slint's
  /// buttons take their own clicks). A press off the open text field commits it first and then
  /// does what it would do anyway. False leaves the press to the selection.
  pub(crate) fn pointer_down(&mut self, controller: &SelectionControllerState) -> bool {
    self.model.reset_node_mode();
    let Some(rect) = EditorModel::confirmed(controller) else {
      return false;
    };
    if self.gesture_active() {
      return true;
    }
    let pos = controller.cursor_pos;
    if self.model.press_path(
      pos,
      controller.modifiers.shift,
      false,
      self.text_edit.is_some(),
    ) {
      return true;
    }
    if self.press_text_box(controller, rect) {
      return true;
    }
    if self.text_edit.is_some() {
      self.complete_text(true);
      if self.text_edit.is_some() {
        return true;
      }
    }
    match self
      .model
      .press_canvas(rect, pos, controller.modifiers.shift, false)
    {
      CanvasPress::Pass(consumed) => consumed,
      CanvasPress::Text => {
        self.press_text(controller, pos);
        true
      },
      CanvasPress::ObjectText(index) => {
        self.begin_text_object(controller, index);
        true
      },
      CanvasPress::Done => true,
      CanvasPress::Gesture { prefetch, .. } => {
        if prefetch {
          self.redaction(controller, Mode::All, false);
        }
        true
      },
    }
  }

  /// Pointer motion during a gesture. False when no gesture holds the pointer.
  pub(crate) fn pointer_move(&mut self, controller: &SelectionControllerState) -> bool {
    if !self.gesture_active() {
      return false;
    }
    if self.drag_text(controller, false) {
      return true;
    }
    self.model.update_draft(controller);
    self.model.update_move(controller);
    true
  }

  /// Releasing finishes the gesture as one undoable step.
  pub(crate) fn pointer_up(&mut self, controller: &SelectionControllerState) -> bool {
    if !self.gesture_active() {
      return false;
    }
    self.drag_text(controller, true);
    self.model.update_draft(controller);
    let frozen_size = self
      .frozen
      .as_ref()
      .map(|(_, width, height)| (*width, *height));
    self
      .model
      .snap_highlight(controller, &self.redaction, frozen_size);
    self.model.update_move(controller);
    self.model.finish_gesture();
    self.model.toolbar_press = false;
    true
  }

  /// Shift or Alt changed mid-gesture: constrained drafts and handles follow at once.
  pub(crate) fn modifiers_changed(&mut self, controller: &SelectionControllerState) {
    if self.model.draft.is_some() || self.model.geometry_handle.is_some() {
      self.model.update_draft(controller);
      self.model.update_move(controller);
    }
  }

  /// Right-click cancels the drawing being made, or deletes the drawing under the pointer. With
  /// a text field open it is the selection's, as on Windows.
  pub(crate) fn secondary_click(&mut self, controller: &SelectionControllerState) -> bool {
    let Some(rect) = EditorModel::confirmed(controller) else {
      return false;
    };
    if self.text_edit.is_some() {
      return false;
    }
    if self.model.draft.is_some()
      || self.model.moving.is_some()
      || self.model.geometry_handle.is_some()
    {
      self.model.cancel_gesture();
      return true;
    }
    let pos = controller.cursor_pos;
    matches!(hit_test(&rect, pos), HitResult::Inside) && self.model.delete_at(pos)
  }

  /// A key (Windows virtual-key code). False leaves it to the selection.
  pub(crate) fn keydown(
    &mut self,
    controller: &SelectionControllerState,
    vk: u32,
    ctrl: bool,
    alt: bool,
  ) -> bool {
    if vk == VK_ESCAPE && self.model.moving.is_some() {
      self.model.cancel_gesture();
      self.model.toolbar_press = false;
      return true;
    }
    if vk == VK_ESCAPE && self.model.leave_node_mode() {
      return true;
    }
    if vk == VK_ESCAPE && self.redaction.busy() {
      // Esc stops a waiting redaction, not the overlay.
      self.redaction.cancel();
      return true;
    }
    if vk == VK_F1 && self.model.toolbar_error().is_some() {
      self.model.error_details_pinned = !self.model.error_details_pinned;
      return true;
    }
    if vk == VK_ESCAPE && self.model.error_details_pinned {
      self.model.error_details_pinned = false;
      return true;
    }
    if self.text_edit.is_some() {
      // Keys reach here only while the field does not hold the focus. Escape still cancels only
      // the text, Enter commits it, and no other shortcut runs.
      if vk == VK_ESCAPE {
        self.complete_text(false);
      }
      if vk == VK_RETURN && !ctrl && !controller.modifiers.shift {
        self.complete_text(true);
      }
      return true;
    }
    if EditorModel::confirmed(controller).is_none() {
      return false;
    }
    match self.model.key_shortcut(controller, vk, ctrl, alt) {
      KeyEffect::Pass(consumed) => consumed,
      KeyEffect::ReopenText(before) => {
        if let Err(error) = self.start_text(controller, Some(before)) {
          tracing::error!(%error, "Failed to reopen text from its shortcut");
          self.model.report_render_failure();
        }
        true
      },
      KeyEffect::Repaint { prefetch } => {
        if prefetch {
          self.redaction(controller, Mode::All, false);
        }
        true
      },
      KeyEffect::Redact { sensitive } => {
        let mode = if sensitive {
          Mode::Sensitive
        } else {
          Mode::All
        };
        self.redaction(controller, mode, true);
        true
      },
    }
  }

  /// Back and Forward mouse buttons: undo and redo.
  pub(crate) fn side_button(&mut self, controller: &SelectionControllerState, forward: bool) {
    self.model.history_shortcut(controller, forward);
  }

  /// A toolbar button click (`ACTIONS` numbering). Any button but colour and size commits the
  /// open text first, as a click off the field does.
  pub(crate) fn toolbar_action(
    &mut self,
    controller: &SelectionControllerState,
    action: i32,
    shift: bool,
  ) {
    if !ACTIONS.contains(&action) {
      return;
    }
    self.tip_pressed = true;
    // The button that failed (or its badge) shows or hides the details instead, as on Windows.
    if self.error_button() == Some(action) {
      self.model.error_details_pinned = !self.model.error_details_pinned;
      return;
    }
    self.model.error_details_pinned = false;
    if self.text_edit.is_some() && !FORMATTING.contains(&action) {
      self.complete_text(true);
      if self.text_edit.is_some() {
        return;
      }
    }
    // Only the clicked picker keeps its popover state, as on Windows.
    if action != 7 {
      self.model.color_open = false;
    }
    if action != 11 {
      self.model.width_open = false;
    }
    match self.model.toolbar_action(action, shift) {
      ToolbarEffect::None | ToolbarEffect::Blocked => {},
      ToolbarEffect::PrefetchRedaction => self.redaction(controller, Mode::All, false),
      ToolbarEffect::RedactAllText => self.redaction(controller, Mode::All, true),
      ToolbarEffect::RedactSensitiveText => self.redaction(controller, Mode::Sensitive, true),
    }
  }

  pub(crate) fn choose_color(&mut self, controller: &SelectionControllerState, index: usize) {
    if index < super::model::COLORS.len() {
      self.model.choose_color(index, self.text_edit.is_some());
      self.refresh_text(controller);
    }
  }

  pub(crate) fn choose_width(&mut self, controller: &SelectionControllerState, index: usize) {
    if index < crate::screenshot::annotations::WIDTHS.len() {
      self.model.choose_width(index, self.text_edit.is_some());
      self.refresh_text(controller);
    }
  }

  /// The pointer over a settled crop, in the Windows editor's order: 1 (move) on a text's
  /// border and over what a press would grab, a resize arrow on a text's width handle, 7 (text
  /// beam) where the Text tool opens a field, 6 (arrow) elsewhere in object mode, 0 (crosshair) to
  /// draw or to start a new crop outside. `None` leaves the crop tool its own cursors.
  pub(crate) fn cursor(&self, controller: &SelectionControllerState) -> Option<i32> {
    let pos = controller.cursor_pos;
    let inside = EditorModel::confirmed(controller)
      .is_some_and(|rect| matches!(hit_test(&rect, pos), HitResult::Inside));
    let editing = self.text_edit.is_some();
    let text_moving = self.text_edit.as_ref().is_some_and(|e| e.moving.is_some());
    let text_resizing = self
      .text_edit
      .as_ref()
      .is_some_and(|e| e.resizing.is_some());
    if text_moving
      || inside
        && self
          .text_selection_bounds()
          .is_some_and(|bounds| self.text_border_hit(bounds, pos))
        && !self.text_resize_hit(pos)
    {
      return Some(1);
    }
    if self.model.resizing_text
      || text_resizing
      || self.model.group_selection.len() < 2 && self.text_resize_hit(pos)
    {
      let rotation = if editing {
        0
      } else {
        self.selected_text().map_or(0, |a| a.rotation_millidegrees)
      };
      return Some(match crate::screenshot::shape::cursor_axis(3, rotation) {
        0 => 5,
        1 => 2,
        2 => 4,
        _ => 3,
      });
    }
    if self.model.tool == Tool::Select && !self.model.object_mode {
      return None;
    }
    if self.model.moving.is_some() {
      return Some(1);
    }
    if !inside {
      return Some(0);
    }
    let text_under = self.model.tool == Tool::Text
      && self
        .model
        .hit_drawing(pos)
        .is_some_and(|index| self.model.annotations[index].tool == Tool::Text);
    let grabs = self.model.geometry_handle_hit(pos, editing).is_some()
      || text_under
      || if self.model.object_mode {
        self.model.hit_drawing(pos).is_some()
      } else {
        self.model.hit_own_drawing(pos).is_some()
      };
    Some(if grabs {
      1
    } else if self.model.tool == Tool::Text && !self.model.object_mode {
      7
    } else if self.model.object_mode {
      6
    } else {
      0
    })
  }

  pub(crate) fn toolbar(&self) -> Vec<ToolbarButton> {
    ACTIONS
      .iter()
      .map(|&action| ToolbarButton {
        action,
        selected: self.model.toolbar_selected(action),
        disabled: self.model.toolbar_disabled(action),
        open: (action == 7 && self.model.color_open) || (action == 11 && self.model.width_open),
      })
      .collect()
  }

  pub(crate) fn color(&self) -> [u8; 3] {
    super::model::COLORS[self.model.color.min(super::model::COLORS.len() - 1)]
  }

  pub(crate) fn color_index(&self) -> usize {
    self.model.color
  }

  /// The width button's label: the painted size, the font size for text, or a dash for markers.
  pub(crate) fn width_label(&self) -> String {
    if self.model.marker_mode() {
      "—".into()
    } else if self.font_mode() {
      self.model.text_size.to_string()
    } else {
      self.model.painted_width(self.model.width).to_string()
    }
  }

  /// The size popover's rows: painted size and the option's label, and which is chosen.
  pub(crate) fn width_rows(&self, lang: &str) -> [(i32, &'static str, bool); 3] {
    let strings = crate::i18n::annotations(lang);
    let labels = if self.model.highlighter_mode() {
      strings.highlighter_width_options
    } else {
      strings.width_options
    };
    let widths = crate::screenshot::annotations::WIDTHS;
    [0, 1, 2].map(|index| {
      (
        self.model.painted_width(widths[index]),
        labels[index],
        self.model.width == widths[index],
      )
    })
  }

  /// Outlines and handles for the selection, as the Windows editor draws them: a text keeps its
  /// frame and width handle, and the open field shows them around itself.
  pub(crate) fn chrome(&self) -> Chrome {
    let editing = self.text_edit.is_some();
    let corners = |r: RECT| {
      [
        (f64::from(r.left), f64::from(r.top)),
        (f64::from(r.right), f64::from(r.top)),
        (f64::from(r.right), f64::from(r.bottom)),
        (f64::from(r.left), f64::from(r.bottom)),
      ]
    };
    let mut chrome = Chrome {
      outlines: self.model.group_chrome().into_iter().map(corners).collect(),
      handles: Vec::new(),
    };
    let selected = self.model.selected_preview();
    let text_bounds = self.text_selection_bounds();
    let bounds = text_bounds.or_else(|| {
      if editing {
        None
      } else {
        selected.and_then(chrome_bounds)
      }
    });
    let handles = self.model.selection_handles(editing);
    let selected_text = selected.filter(|a| a.tool == Tool::Text && !editing);
    let text_frame = selected_text
      .filter(|a| a.rotation_millidegrees != 0)
      .and_then(crate::screenshot::shape::frame_handles);
    if let Some(shape) = handles.shape {
      chrome
        .outlines
        .push([shape[0], shape[2], shape[4], shape[6]]);
    }
    let outline_only =
      handles.geometry.is_none() && handles.shape.is_none() && handles.pen_nodes.is_none();
    let mut points: Vec<(f64, f64)> = handles
      .geometry
      .clone()
      .or_else(|| handles.shape.map(|h| h.to_vec()))
      .or(handles.pen_nodes.clone())
      .unwrap_or_default();
    points.extend(handles.radius);
    points.extend(handles.rotation);
    chrome.handles = points
      .into_iter()
      .map(|point| {
        let kind = if handles.radius == Some(point) || handles.selected_node == Some(point) {
          HandleKind::Accent
        } else if handles.rotation == Some(point) {
          HandleKind::Rotation
        } else {
          HandleKind::Edit
        };
        (point.0, point.1, kind)
      })
      .collect();
    if outline_only && let Some(bounds) = bounds {
      chrome.outlines.push(match text_frame {
        Some(frame) => [frame[0], frame[2], frame[4], frame[6]],
        None => corners(bounds),
      });
      if let Some(text_bounds) = text_bounds
        && self.model.group_selection.len() < 2
      {
        // Where the Windows editor draws the width handle, which also follows a rotated text.
        let handle = match selected_text {
          Some(annotation) => {
            let (x, y) = crate::screenshot::shape::rotate(
              annotation,
              (
                f64::from(text_bounds.right),
                f64::from(text_bounds.top + text_bounds.bottom) / 2.0,
              ),
              false,
            );
            text_width_handle(RECT {
              left: 0,
              top: y.round() as i32,
              right: x.round() as i32,
              bottom: y.round() as i32,
            })
          },
          None => text_width_handle(text_bounds),
        };
        chrome.handles.push((
          f64::from(handle.left + handle.right) / 2.0,
          f64::from(handle.top + handle.bottom) / 2.0,
          HandleKind::Edit,
        ));
      }
    }
    chrome
  }

  /// The crop of `frame` with every drawing painted as it shows now, through the same renderer as
  /// the export. `None` when there is nothing to draw, so the frame shows as is.
  pub(crate) fn preview(
    &self,
    frame: &[u8],
    (frame_width, frame_height): (u32, u32),
    crop: Rect,
  ) -> Result<Option<Preview>> {
    let mut drawings = self.model.completed_drawings(self.editing_id());
    drawings.extend(self.model.gesture_previews());
    if drawings.is_empty() {
      return Ok(None);
    }
    ensure!(
      frame.len() == frame_width as usize * frame_height as usize * 4,
      "Frozen frame size does not match its pixels"
    );
    let left = (crop.x.round().max(0.0) as u32).min(frame_width);
    let top = (crop.y.round().max(0.0) as u32).min(frame_height);
    let right = ((crop.x + crop.w).round().max(0.0) as u32).min(frame_width);
    let bottom = ((crop.y + crop.h).round().max(0.0) as u32).min(frame_height);
    let (width, height) = (right.saturating_sub(left), bottom.saturating_sub(top));
    if width == 0 || height == 0 {
      return Ok(None);
    }
    let stride = frame_width as usize * 4;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for row in top..bottom {
      let start = row as usize * stride + left as usize * 4;
      rgba.extend_from_slice(&frame[start..start + width as usize * 4]);
    }
    // Blur reads the frozen frame under it, in drawing order, as the export does.
    let blurs: Vec<Annotation> = drawings
      .iter()
      .filter(|drawing| drawing.tool == Tool::Blur)
      .map(|drawing| (*drawing).clone())
      .collect();
    if !blurs.is_empty() {
      let selection = crate::overlay::Selection {
        x: left,
        y: top,
        width,
        height,
        source_app: None,
      };
      crate::screenshot::blur::apply(
        &mut rgba,
        &selection,
        frame,
        frame_width,
        frame_height,
        &blurs,
      );
    }
    crate::screenshot::skia::draw(
      &mut rgba,
      (width, height),
      &drawings,
      (left as i32, top as i32),
    )?;
    Ok(Some(Preview {
      rgba,
      width,
      height,
    }))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::overlay::selection::SelectionInteraction;

  fn confirmed(rect: Rect) -> SelectionControllerState {
    let mut controller = SelectionControllerState::new(400, 300, 0, 0);
    controller.interaction = SelectionInteraction::Confirmed {
      rect,
      moving: None,
      resizing: None,
      from_snap: false,
    };
    controller
  }

  fn drag(
    editor: &mut LinuxEditor,
    controller: &mut SelectionControllerState,
    from: (f64, f64),
    to: (f64, f64),
  ) {
    controller.cursor_pos = from;
    assert!(editor.pointer_down(controller));
    controller.cursor_pos = to;
    assert!(editor.pointer_move(controller));
    assert!(editor.pointer_up(controller));
  }

  #[test]
  fn a_rectangle_drag_becomes_one_undoable_drawing() {
    let mut controller = confirmed(Rect {
      x: 10.0,
      y: 10.0,
      w: 300.0,
      h: 200.0,
    });
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 3, false);
    drag(&mut editor, &mut controller, (50.0, 50.0), (150.0, 120.0));
    assert_eq!(editor.annotations().len(), 1);
    assert_eq!(editor.annotations()[0].tool, Tool::Rectangle);
    assert!(editor.keydown(&controller, 0x5A, true, false));
    assert!(editor.annotations().is_empty());
    assert!(editor.keydown(&controller, 0x59, true, false));
    assert_eq!(editor.annotations().len(), 1);
  }

  #[test]
  fn a_blur_drawing_hides_what_is_under_it_in_the_preview() {
    let crop = Rect {
      x: 0.0,
      y: 0.0,
      w: 200.0,
      h: 100.0,
    };
    let mut controller = confirmed(crop);
    // Black and white stripes, two pixels wide.
    let frame: Vec<u8> = (0..200 * 100)
      .flat_map(|index| {
        let value = if (index % 200) / 2 % 2 == 0 { 0 } else { 255 };
        [value, value, value, 255]
      })
      .collect();
    let frame = Arc::new(frame);
    let mut editor = LinuxEditor::over(Arc::clone(&frame), 200, 100);
    assert!(editor.toolbar().iter().any(|b| b.action == 16));
    assert!(editor.keydown(&controller, 0x42, false, false));
    assert_eq!(editor.model.tool, Tool::Blur);
    assert!(editor.blur_mode());
    drag(&mut editor, &mut controller, (40.0, 20.0), (160.0, 80.0));
    assert_eq!(editor.annotations()[0].tool, Tool::Blur);
    let preview = editor
      .preview(&frame, (200, 100), crop)
      .expect("preview")
      .expect("drawn");
    let pixel = |x: usize, y: usize| preview.rgba[(y * 200 + x) * 4];
    // Inside, the stripes average out to grey; outside they stay as they were.
    let middle: Vec<u8> = (96..104).map(|x| pixel(x, 50)).collect();
    assert!(
      middle.iter().all(|value| (40..=215).contains(value)),
      "{middle:?}"
    );
    assert_eq!((pixel(4, 5), pixel(6, 5)), (0, 255));
  }

  #[test]
  fn a_hovered_button_names_itself_after_the_tooltip_delay() {
    use crate::overlay::screenshot::model::tooltip::TOOLTIP_DELAY;
    let controller = confirmed(Rect {
      x: 10.0,
      y: 10.0,
      w: 300.0,
      h: 200.0,
    });
    let mut editor = LinuxEditor::new();
    let start = Instant::now();
    editor.toolbar_hover(1, true);
    editor.tick_tips(&controller, start, false);
    assert_eq!(editor.tooltip("en", start), None);
    let later = start + TOOLTIP_DELAY;
    editor.tick_tips(&controller, later, false);
    let tip = editor.tooltip("en", later).expect("tooltip");
    assert_eq!((tip.button, tip.text.as_str()), (1, "Pen (P)"));
    // A click quiets it until the pointer leaves the button.
    editor.toolbar_action(&controller, 1, false);
    editor.tick_tips(&controller, later, false);
    assert_eq!(editor.tooltip("en", later), None);
    // With Blur chosen, the size button names Redact All Text.
    editor.toolbar_action(&controller, 16, false);
    editor.tick_tips(&controller, later, false);
    editor.toolbar_hover(1, false);
    editor.toolbar_hover(11, true);
    let hovered = later + std::time::Duration::from_millis(1);
    editor.tick_tips(&controller, hovered, false);
    editor.tick_tips(&controller, hovered + TOOLTIP_DELAY, false);
    let tip = editor
      .tooltip("en", hovered + TOOLTIP_DELAY)
      .expect("redact tooltip");
    assert_eq!(tip.button, 11);
    assert!(tip.text.starts_with("Redact All Text"));
  }

  #[test]
  fn the_failed_button_shows_its_details_instead_of_acting() {
    let controller = confirmed(Rect {
      x: 10.0,
      y: 10.0,
      w: 300.0,
      h: 200.0,
    });
    let mut editor = LinuxEditor::new();
    editor.model.redact_notice = Some("annotation_error_redact_none");
    assert_eq!(editor.error_button(), Some(11));
    let now = Instant::now();
    let details = |editor: &mut LinuxEditor| {
      editor.tick_tips(&controller, now, false);
      editor.error_details("en", now).map(|tip| tip.text)
    };
    assert_eq!(details(&mut editor), None);
    // Hovering the badged button shows the details; its name tooltip stays away.
    editor.toolbar_hover(11, true);
    assert_eq!(
      details(&mut editor).as_deref(),
      Some("No text found in this area.")
    );
    assert_eq!(editor.tooltip("en", now), None);
    editor.toolbar_hover(11, false);
    assert_eq!(details(&mut editor), None);
    // A click pins them instead of opening the size popover; Esc lets go, F1 pins again.
    editor.toolbar_action(&controller, 11, false);
    assert!(!editor.model.width_open);
    assert!(details(&mut editor).is_some());
    assert!(editor.keydown(&controller, 0x1B, false, false));
    assert_eq!(details(&mut editor), None);
    assert!(editor.keydown(&controller, 0x70, false, false));
    assert!(details(&mut editor).is_some());
    // Any other button lets go of them too.
    editor.toolbar_action(&controller, 3, false);
    assert_eq!(details(&mut editor), None);
  }

  #[test]
  fn redact_all_text_covers_the_text_the_detector_finds() {
    let image =
      image::load_from_memory(include_bytes!("../../../tests/fixtures/ocr/en-hotkeys.png"))
        .expect("fixture")
        .to_rgba8();
    let (width, height) = image.dimensions();
    let crop = Rect {
      x: 0.0,
      y: 0.0,
      w: f64::from(width),
      h: f64::from(height),
    };
    let mut controller = confirmed(crop);
    controller.width = width as i32;
    controller.height = height as i32;
    let mut editor = LinuxEditor::over(Arc::new(image.into_raw()), width, height);
    editor.toolbar_action(&controller, 16, false);
    controller.modifiers.shift = true;
    assert!(editor.keydown(&controller, 0x42, false, false));
    assert!(editor.redacting(), "waits for the background job");
    let started = std::time::Instant::now();
    while editor.redacting() {
      assert!(started.elapsed() < std::time::Duration::from_secs(60));
      std::thread::sleep(std::time::Duration::from_millis(20));
      editor.redaction_ready(&controller);
    }
    let covers = editor.annotations();
    assert!(covers.len() >= 3, "{} covers", covers.len());
    assert!(covers.iter().all(|a| a.tool == Tool::Blur));
    // One undo removes every cover.
    controller.modifiers.shift = false;
    assert!(editor.keydown(&controller, 0x5A, true, false));
    assert!(editor.annotations().is_empty());
  }

  #[test]
  fn the_preview_paints_drawings_onto_the_crop_only() {
    let mut controller = confirmed(Rect {
      x: 20.0,
      y: 20.0,
      w: 100.0,
      h: 60.0,
    });
    let mut editor = LinuxEditor::new();
    let frame = vec![255u8; 200 * 100 * 4];
    let crop = Rect {
      x: 20.0,
      y: 20.0,
      w: 100.0,
      h: 60.0,
    };
    assert!(
      editor
        .preview(&frame, (200, 100), crop)
        .expect("empty preview")
        .is_none()
    );
    editor.toolbar_action(&controller, 3, false);
    drag(&mut editor, &mut controller, (30.0, 30.0), (90.0, 70.0));
    let preview = editor
      .preview(&frame, (200, 100), crop)
      .expect("preview")
      .expect("drawn");
    assert_eq!((preview.width, preview.height), (100, 60));
    assert!(
      preview
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[..3] != [255, 255, 255])
    );
  }

  #[test]
  fn a_selected_rectangle_shows_its_frame_and_handles() {
    let mut controller = confirmed(Rect {
      x: 0.0,
      y: 0.0,
      w: 300.0,
      h: 300.0,
    });
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 3, false);
    drag(&mut editor, &mut controller, (50.0, 50.0), (150.0, 150.0));
    let chrome = editor.chrome();
    assert_eq!(chrome.outlines.len(), 1);
    assert!(chrome.handles.len() >= 8);
    assert!(chrome.handles.iter().any(|h| h.2 == HandleKind::Rotation));
  }
}

#[cfg(test)]
mod timing {
  use super::*;
  use crate::overlay::selection::SelectionInteraction;

  /// Prints how long one preview frame takes on a 4K crop with a few drawings.
  #[test]
  #[ignore = "timing probe; run explicitly"]
  fn preview_timing_on_a_4k_crop() {
    let crop = Rect {
      x: 0.0,
      y: 0.0,
      w: 3840.0,
      h: 2160.0,
    };
    let mut controller = SelectionControllerState::new(3840, 2160, 0, 0);
    controller.interaction = SelectionInteraction::Confirmed {
      rect: crop,
      moving: None,
      resizing: None,
      from_snap: false,
    };
    let mut editor = LinuxEditor::new();
    for (action, from, to) in [
      (3, (100.0, 100.0), (900.0, 700.0)),
      (2, (1000.0, 1500.0), (2400.0, 400.0)),
      (8, (300.0, 1800.0), (3000.0, 1820.0)),
      (1, (2000.0, 900.0), (3500.0, 2000.0)),
      (16, (500.0, 300.0), (2500.0, 1500.0)),
    ] {
      editor.toolbar_action(&controller, action, false);
      controller.cursor_pos = from;
      assert!(editor.pointer_down(&controller));
      controller.cursor_pos = to;
      assert!(editor.pointer_move(&controller));
      assert!(editor.pointer_up(&controller));
    }
    let frame = vec![128u8; 3840 * 2160 * 4];
    let mut best = std::time::Duration::MAX;
    for _ in 0..10 {
      let started = std::time::Instant::now();
      let preview = editor.preview(&frame, (3840, 2160), crop).expect("preview");
      assert!(preview.is_some());
      best = best.min(started.elapsed());
    }
    println!("4K preview frame: {best:?}");
  }
}
