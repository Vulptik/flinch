//! Pointer and keyboard dispatch on the selection window owner thread.

use super::EditorModel;
use super::layout::{
  appearance_cell, color_cell, combine_bounds, contains, error_badge_rect, font_cell, invalidate,
  invalidate_region, style_menu_button, toolbar_bounds, toolbar_grip, toolbar_index, width_row,
};
use super::{AnnotationEditor, CanvasPress, DrawingLimit, KeyEffect, ToolbarEffect};
use crate::overlay::screenshot::model::dragged_wrap_width;
use crate::overlay::selection::{HitResult, hit_test};
use crate::overlay::selection_core::SelectionControllerState;
use crate::screenshot::annotations::{MAX_ANNOTATIONS, Tool};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
  GetCapture, GetKeyState, ReleaseCapture, SetCapture,
};
use windows::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

impl AnnotationEditor {
  pub fn pointer_move(
    &mut self,
    controller: &mut SelectionControllerState,
    hwnd: HWND,
    lparam: LPARAM,
  ) -> bool {
    if let Some((start, offset)) = self.toolbar_drag {
      controller.cursor_pos = (
        (lparam.0 & 0xffff) as i16 as f64,
        ((lparam.0 >> 16) & 0xffff) as i16 as f64,
      );
      if let Some(rect) = EditorModel::confirmed(controller) {
        let bounds = toolbar_bounds(controller, rect, &self.monitors);
        let left = (controller.cursor_pos.0.round() as i32 - offset.0).clamp(
          bounds.left,
          (bounds.right - (start.right - start.left)).max(bounds.left),
        );
        let top = (controller.cursor_pos.1.round() as i32 - offset.1).clamp(
          bounds.top,
          (bounds.bottom - (start.bottom - start.top)).max(bounds.top),
        );
        self.model.toolbar_position = Some((left, top));
      }
      // Windows sends no WM_SETCURSOR while the overlay holds capture, so the closed hand is
      // applied on every move of the drag.
      match self.grip_hand() {
        // SAFETY: the editor owns this live cursor on the overlay thread.
        Ok(cursor) => unsafe {
          windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(cursor));
        },
        Err(error) => tracing::warn!(%error, "Cannot load the toolbar grip hand"),
      }
      invalidate(hwnd);
      return true;
    }
    if self
      .text_edit
      .as_ref()
      .is_some_and(|edit| edit.moving.is_some())
    {
      controller.cursor_pos = (
        (lparam.0 & 0xffff) as i16 as f64,
        ((lparam.0 >> 16) & 0xffff) as i16 as f64,
      );
      if let Some(edit) = &mut self.text_edit
        && let Some((start, point)) = edit.moving
      {
        edit.point = (
          point.0 + controller.cursor_pos.0.round() as i32 - start.0,
          point.1 + controller.cursor_pos.1.round() as i32 - start.1,
        );
      }
      self.text_changed(controller, hwnd, None);
      return true;
    }
    if self
      .text_edit
      .as_ref()
      .is_some_and(|edit| edit.resizing.is_some())
    {
      controller.cursor_pos = (
        (lparam.0 & 0xffff) as i16 as f64,
        ((lparam.0 >> 16) & 0xffff) as i16 as f64,
      );
      if let Some(edit) = &mut self.text_edit
        && let Some((start, width)) = edit.resizing
      {
        edit.wrap_width =
          dragged_wrap_width(width, start, controller.cursor_pos.0, self.model.text_size);
      }
      self.text_changed(controller, hwnd, None);
      return true;
    }
    if self.model.draft.is_none()
      && self.model.moving.is_none()
      && !self.model.toolbar_press
      && EditorModel::confirmed(controller).is_some()
    {
      controller.cursor_pos = (
        (lparam.0 & 0xffff) as i16 as f64,
        ((lparam.0 >> 16) & 0xffff) as i16 as f64,
      );
      if self.hover_changed(controller)
        && let Some(rect) = EditorModel::confirmed(controller)
      {
        invalidate_region(hwnd, self.chrome_region(controller, rect));
        // Reaching Redact All Text starts detection, so the click usually finds it done.
        if self.model.blur_mode() && self.model.hover_key == Some(11) {
          self.prefetch_redaction(controller, hwnd);
        }
      }
      return true;
    }
    if self.model.draft.is_none() && self.model.moving.is_none() && !self.model.toolbar_press {
      return false;
    }
    controller.cursor_pos = (
      (lparam.0 & 0xffff) as i16 as f64,
      ((lparam.0 >> 16) & 0xffff) as i16 as f64,
    );
    if self.hover_changed(controller)
      && let Some(rect) = EditorModel::confirmed(controller)
    {
      invalidate_region(hwnd, self.chrome_region(controller, rect));
    }
    let old = self.active_bounds();
    self.model.update_draft(controller);
    self.model.update_move(controller);
    if let Some(damage) = combine_bounds(old, self.active_bounds()) {
      invalidate_region(hwnd, damage);
    } else if let Some(rect) = EditorModel::confirmed(controller) {
      invalidate_region(hwnd, self.chrome_region(controller, rect));
    }
    true
  }

  pub fn pointer_down(&mut self, controller: &SelectionControllerState, hwnd: HWND) -> bool {
    self.pointer_down_with(controller, hwnd, |hwnd| {
      // SAFETY: pointer capture is confined to this overlay owner thread.
      unsafe {
        SetCapture(hwnd);
        GetCapture() == hwnd
      }
    })
  }

  fn pointer_down_with(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    capture: impl Fn(HWND) -> bool,
  ) -> bool {
    self.model.reset_node_mode();
    let Some(rect) = EditorModel::confirmed(controller) else {
      return false;
    };
    if self.model.draft.is_some() || self.model.moving.is_some() || self.model.toolbar_press {
      return true;
    }
    let pos = controller.cursor_pos;
    let toolbar = self.toolbar_rect(controller, rect);
    let m = self.metrics(controller, rect);
    if self.model.toolbar_error().is_some_and(|(_, button)| {
      toolbar_index(toolbar, pos, m) == Some(button)
        || contains(error_badge_rect(toolbar, button, m), pos)
    }) {
      self.model.error_details_pinned = !self.model.error_details_pinned;
      self.model.toolbar_press = true;
      // SAFETY: capture belongs to this overlay thread and is released on up/cancellation.
      if !capture(hwnd) {
        self.model.toolbar_press = false;
        tracing::warn!("Error badge could not capture pointer");
      }
      invalidate(hwnd);
      return true;
    }
    self.model.error_details_pinned = false;
    if contains(toolbar_grip(toolbar, m), pos) {
      self.model.color_open = false;
      self.model.width_open = false;
      self.model.text_style_open = false;
      invalidate(hwnd);
      // SAFETY: this owner thread captures its own live overlay window.
      if capture(hwnd) {
        self.toolbar_drag = Some((
          toolbar,
          (
            pos.0.round() as i32 - toolbar.left,
            pos.1.round() as i32 - toolbar.top,
          ),
        ));
        self.model.toolbar_press = true;
      } else {
        tracing::warn!("Annotation toolbar could not capture pointer for dragging");
      }
      return true;
    }
    let formatting = contains(toolbar, pos)
      && matches!(toolbar_index(toolbar, pos, m), Some(7 | 11))
      || (self.model.width_open || self.model.color_open)
        && contains(self.picker_rect(controller, rect), pos);
    if self.model.press_path(
      pos,
      controller.modifiers.shift,
      contains(toolbar, pos) || formatting,
      self.text_edit.is_some(),
    ) {
      invalidate(hwnd);
      return true;
    }
    if self.text_resize_hit(pos) && !contains(toolbar, pos) && !formatting {
      if let Some(edit) = &mut self.text_edit {
        edit.resizing = Some((pos.0.round() as i32, edit.wrap_width));
      } else if let Some(index) = self.model.selected_index() {
        self.model.hold_drawing(index, pos);
        self.model.resizing_text = true;
      }
      self.model.toolbar_press = true;
      // SAFETY: thread-owned parent retains width dragging through mouse release.
      capture(hwnd);
      return true;
    }
    if self
      .text_selection_bounds()
      .is_some_and(|bounds| self.text_border_hit(bounds, pos))
      && self.model.group_selection.len() < 2
      && matches!(hit_test(&rect, pos), HitResult::Inside)
      && !contains(toolbar, pos)
      && !formatting
    {
      if let Some(edit) = &mut self.text_edit {
        edit.moving = Some(((pos.0.round() as i32, pos.1.round() as i32), edit.point));
      } else if let Some(index) = self.model.selected_index() {
        self.model.hold_drawing(index, pos);
      }
      self.model.toolbar_press = true;
      // SAFETY: border dragging is owned by this parent thread until mouse release/cancellation.
      capture(hwnd);
      return true;
    }
    if self.text_edit.is_some() && !formatting {
      self.complete_text(hwnd, true, None);
      if self.text_edit.is_some() {
        return true;
      }
      // Continue handling the same click, so switching tools requires only one click.
    }
    if self.model.color_open && contains(self.picker_rect(controller, rect), pos) {
      let panel = self.picker_rect(controller, rect);
      if let Some(index) = (0..12).find(|i| contains(color_cell(panel, *i, m), pos)) {
        self
          .model
          .choose_color(index as usize, self.text_edit.is_some());
      }
      self.model.toolbar_press = true;
    } else if self.model.width_open && contains(self.picker_rect(controller, rect), pos) {
      let panel = self.picker_rect(controller, rect);
      if self.font_mode() {
        if self.model.text_style_open {
          if let Some(index) = (0..3).find(|index| contains(appearance_cell(panel, *index, m), pos))
          {
            self.model.choose_text_appearance(index as usize);
          }
        } else if contains(style_menu_button(panel, m), pos) {
          self.model.text_style_open = true;
        } else if let Some(index) = (0..6).find(|index| contains(font_cell(panel, *index, m), pos))
        {
          self.model.choose_font_size(index as usize);
        }
        self.edit_selected_style();
      } else if let Some(index) = (0..3).find(|index| contains(width_row(panel, *index, m), pos)) {
        self
          .model
          .choose_width(index as usize, self.text_edit.is_some());
      }
      self.model.toolbar_press = true;
    } else if contains(toolbar, pos) {
      let action = toolbar_index(toolbar, pos, m);
      // Preserve only the clicked picker's toggle state, including clicks on panel spacing.
      if action != Some(7) {
        self.model.color_open = false;
      }
      if action != Some(11) {
        self.model.width_open = false;
      }
      if let Some(index) = action {
        match self.model.toolbar_action(index, controller.modifiers.shift) {
          ToolbarEffect::None => {},
          ToolbarEffect::Blocked => return true,
          ToolbarEffect::PrefetchRedaction => self.prefetch_redaction(controller, hwnd),
          ToolbarEffect::RedactAllText => self.redact_all_text(controller, hwnd),
          ToolbarEffect::RedactSensitiveText => self.redact_sensitive_text(controller, hwnd),
        }
      }
      self.model.toolbar_press = true;
    } else {
      match self.model.press_canvas(
        rect,
        pos,
        controller.modifiers.shift,
        self.text_edit.is_some(),
      ) {
        CanvasPress::Pass(consumed) => return consumed,
        CanvasPress::Done => {
          invalidate(hwnd);
          return true;
        },
        CanvasPress::Text => return self.press_text(controller, hwnd, pos),
        CanvasPress::ObjectText(index) => {
          if self.begin_text_object(controller, hwnd, index) {
            return true;
          }
          self.model.grab_object(index, pos);
          self.scene_cache.invalidate();
        },
        CanvasPress::Gesture { scene, prefetch } => {
          if scene {
            self.scene_cache.invalidate();
          }
          if prefetch {
            self.prefetch_redaction(controller, hwnd);
          }
        },
      }
    }
    // SAFETY: hwnd is this thread's live overlay. Capture is released on up/cancellation.
    capture(hwnd);
    if self.text_edit.is_some() {
      self.text_changed(controller, hwnd, None);
    }
    invalidate(hwnd);
    true
  }

  /// The Text tool pressed inside the crop: reopens the text drawing under the pointer, or opens
  /// the inline field for a new one.
  fn press_text(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    pos: (f64, f64),
  ) -> bool {
    if let Some(index) = self
      .model
      .hit_drawing(pos)
      .filter(|index| self.model.annotations[*index].tool == Tool::Text)
    {
      self.begin_text_object(controller, hwnd, index);
      return true;
    }
    if self.model.annotations.len() >= MAX_ANNOTATIONS {
      self.model.limited = Some(DrawingLimit::Drawings);
      invalidate(hwnd);
      return true;
    }
    if let Err(error) = self.start_text(controller, hwnd, None) {
      tracing::error!(%error,"Failed to open inline text field");
      self.model.report_render_failure();
      invalidate(hwnd);
    }
    true
  }

  /// Right-click cancels the drawing being made, or deletes the drawing under the
  /// pointer as one undoable step. Returns false when neither applies, leaving the click to the
  /// selection.
  pub fn secondary_click(&mut self, controller: &SelectionControllerState, hwnd: HWND) -> bool {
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
      self.cancel_gesture();
      self.scene_cache.invalidate();
      invalidate(hwnd);
      return true;
    }
    let pos = controller.cursor_pos;
    if !matches!(hit_test(&rect, pos), HitResult::Inside) || self.toolbar_cursor(controller) {
      return false;
    }
    if !self.model.delete_at(pos) {
      return false;
    }
    invalidate(hwnd);
    true
  }

  pub fn pointer_up(&mut self, controller: &SelectionControllerState, hwnd: HWND) -> bool {
    self.pointer_up_with(controller, hwnd, || {
      // SAFETY: release capture on its overlay owner thread.
      unsafe { ReleaseCapture() }
    })
  }

  fn pointer_up_with(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    release: impl Fn() -> windows::core::Result<()>,
  ) -> bool {
    if self.toolbar_drag.take().is_some() {
      self.model.toolbar_press = false;
      // SAFETY: release this thread's pointer capture after clearing the drag state.
      if let Err(error) = release() {
        tracing::warn!(%error, "Annotation toolbar capture release failed");
      }
      invalidate(hwnd);
      return true;
    }
    if let Some(edit) = &mut self.text_edit
      && let Some((start, point)) = edit.moving.take()
    {
      edit.point = (
        point.0 + controller.cursor_pos.0.round() as i32 - start.0,
        point.1 + controller.cursor_pos.1.round() as i32 - start.1,
      );
      self.text_changed(controller, hwnd, None);
    }
    if let Some(edit) = &mut self.text_edit
      && let Some((start, width)) = edit.resizing.take()
    {
      edit.wrap_width =
        dragged_wrap_width(width, start, controller.cursor_pos.0, self.model.text_size);
      self.text_changed(controller, hwnd, None);
    }
    if self.model.draft.is_none() && self.model.moving.is_none() && !self.model.toolbar_press {
      return false;
    }
    self.model.update_draft(controller);
    let frozen_size = self
      .frozen
      .as_ref()
      .map(|frozen| (frozen.width, frozen.height));
    self
      .model
      .snap_highlight(controller, &self.redaction, frozen_size);
    self.model.update_move(controller);
    self.model.finish_gesture();
    self.model.toolbar_press = false;
    // SAFETY: releases this thread's mouse capture, including outside-window mouse-up.
    if let Err(error) = release() {
      tracing::warn!(%error, "Annotation capture release failed");
    }
    invalidate(hwnd);
    if !self.model.width_open
      && !self.model.color_open
      && let Some(edit) = &self.text_edit
    {
      edit.field.focus();
    }
    true
  }

  fn history_shortcut(&mut self, controller: &SelectionControllerState, hwnd: HWND, redo: bool) {
    self.model.history_shortcut(controller, redo);
    invalidate(hwnd);
  }

  /// Back undoes and Forward redoes, under the same guards as Ctrl+Z and Ctrl+Y.
  pub fn side_button(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    button: u16,
  ) -> bool {
    if !matches!(button, XBUTTON1 | XBUTTON2) || EditorModel::confirmed(controller).is_none() {
      return false;
    }
    if self.text_edit.is_none() {
      self.history_shortcut(controller, hwnd, button == XBUTTON2);
    }
    true
  }

  pub fn keydown(&mut self, controller: &SelectionControllerState, hwnd: HWND, vk: u32) -> bool {
    if vk == 0x1b && self.model.moving.is_some() {
      self.cancel_gesture();
      self.model.toolbar_press = false;
      // SAFETY: only this overlay's active owner-thread drag is cancelled.
      if let Err(error) = unsafe { ReleaseCapture() } {
        tracing::warn!(%error,"Path drag cancellation capture release failed");
      }
      invalidate(hwnd);
      return true;
    }
    if vk == 0x1b && self.model.leave_node_mode() {
      invalidate(hwnd);
      return true;
    }
    if vk == 0x1b && self.redaction.busy() {
      // Esc stops a waiting redaction, not the overlay.
      self.redaction.cancel();
      invalidate(hwnd);
      return true;
    }
    if vk == 0x70 && self.model.toolbar_error().is_some() {
      self.model.error_details_pinned = !self.model.error_details_pinned;
      invalidate(hwnd);
      return true;
    }
    if vk == 0x1b && self.model.error_details_pinned {
      self.model.error_details_pinned = false;
      invalidate(hwnd);
      return true;
    }
    if self.text_edit.is_some() {
      // Focus may return to the parent after activation; Escape still cancels only text.
      if vk == 0x1b {
        self.complete_text(hwnd, false, None);
      }
      // SAFETY: parent and field use the same thread-local input queue after activation.
      if vk == 0x0d && unsafe { GetKeyState(0x11) >= 0 && GetKeyState(0x10) >= 0 } {
        self.complete_text(hwnd, true, None);
      }
      return true;
    }
    if EditorModel::confirmed(controller).is_none() {
      return false;
    }
    // SAFETY: GetKeyState reads the overlay thread's input queue; no shared mutation.
    let ctrl = unsafe { GetKeyState(0x11) } < 0;
    // SAFETY: reads the same thread-local input queue, including system ALT keys.
    let alt = unsafe { GetKeyState(0x12) } < 0;
    match self.model.key_shortcut(controller, vk, ctrl, alt) {
      KeyEffect::Pass(consumed) => consumed,
      KeyEffect::Repaint { prefetch } => {
        if prefetch {
          self.prefetch_redaction(controller, hwnd);
        }
        invalidate(hwnd);
        true
      },
      KeyEffect::Redact { sensitive } => {
        if sensitive {
          self.redact_sensitive_text(controller, hwnd);
        } else {
          self.redact_all_text(controller, hwnd);
        }
        invalidate(hwnd);
        true
      },
      KeyEffect::ReopenText(before) => {
        if let Err(error) = self.start_text(controller, hwnd, Some(before)) {
          tracing::error!(%error,"Failed to reopen annotation text");
          self.model.report_render_failure();
        }
        true
      },
    }
  }

  pub fn modifiers_changed(&mut self, controller: &SelectionControllerState, hwnd: HWND) {
    if self.model.draft.is_some() || self.model.geometry_handle.is_some() {
      let old = self.active_bounds();
      self.model.update_draft(controller);
      self.model.update_move(controller);
      if let Some(damage) = combine_bounds(old, self.active_bounds()) {
        invalidate_region(hwnd, damage);
      }
    }
  }
}

#[cfg(test)]
mod gesture_tests;
