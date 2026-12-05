//! Native text editing, wrapping, formatting and numbered markers.

use super::EditorModel;
use super::layout::{
  invalidate, invalidate_region, text_border_hit, text_box_bounds, text_input_rect, toolbar_bounds,
};
use super::{AnnotationEditor, COLORS, TextEdit};
use crate::overlay::screenshot::model::{
  editing_bounds, initial_wrap_width, text_label, width_handle_hit,
};
use crate::overlay::screenshot::{cache, text_field};
use crate::overlay::selection::Rect;
use crate::overlay::selection_core::SelectionControllerState;
use crate::screenshot::annotations::{Annotation, Tool};
use anyhow::Result;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};

impl AnnotationEditor {
  pub(super) fn selected_text(&self) -> Option<&Annotation> {
    if let Some(edit) = &self.text_edit {
      return edit.preview.as_ref();
    }
    self
      .text_edit
      .as_ref()
      .and_then(|edit| edit.preview.as_ref())
      .or_else(|| self.model.moving.as_ref().map(|moving| &moving.preview))
      .or_else(|| {
        self
          .model
          .annotations
          .iter()
          .find(|drawing| Some(drawing.id) == self.model.selected)
      })
      .filter(|drawing| drawing.tool == Tool::Text)
  }

  pub(super) fn text_resize_hit(&self, pos: (f64, f64)) -> bool {
    let pos = if self.text_edit.is_none() {
      self
        .selected_text()
        .map_or(pos, |a| crate::screenshot::shape::rotate(a, pos, true))
    } else {
      pos
    };
    self.model.group_selection.len() < 2
      && self
        .text_selection_bounds()
        .is_some_and(|bounds| width_handle_hit(bounds, pos))
  }

  pub(super) fn text_selection_bounds(&self) -> Option<RECT> {
    if let Some(edit) = &self.text_edit {
      return Some(editing_bounds(edit.input_rect));
    }
    self.selected_text().and_then(text_box_bounds)
  }

  pub(super) fn text_border_hit(&self, bounds: RECT, pos: (f64, f64)) -> bool {
    let pos = if self.text_edit.is_none() {
      self
        .selected_text()
        .map_or(pos, |a| crate::screenshot::shape::rotate(a, pos, true))
    } else {
      pos
    };
    text_border_hit(bounds, pos)
  }

  pub(super) fn begin_text_object(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    index: usize,
  ) -> bool {
    let before = self.model.annotations[index].clone();
    let pos = controller.cursor_pos;
    let double = self.model.text_click(before.id, pos);
    self.model.selected = Some(before.id);
    self.model.reconcile_selection();
    if double {
      if let Err(error) = self.start_text(controller, hwnd, Some(before)) {
        tracing::error!(%error, "Failed to reopen text by double click");
        self.model.report_render_failure();
      }
    } else {
      self.model.hold_drawing(index, pos);
      // SAFETY: parent owns this bounded move gesture until mouse release/cancellation.
      unsafe { SetCapture(hwnd) };
    }
    invalidate(hwnd);
    true
  }

  pub(super) fn start_text(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    before: Option<Annotation>,
  ) -> Result<()> {
    let rect = EditorModel::confirmed(controller)
      .ok_or_else(|| anyhow::anyhow!("Text requires a confirmed crop"))?;
    let point = before
      .as_ref()
      .and_then(|a| a.points.first().copied())
      .unwrap_or((
        controller.cursor_pos.0.round() as i32,
        controller.cursor_pos.1.round() as i32,
      ));
    let existing = text_label(before.as_ref());
    let wrap_width = initial_wrap_width(rect, point, existing);
    let bounds = toolbar_bounds(
      controller,
      Rect {
        x: point.0 as f64,
        y: point.1 as f64,
        w: 1.0,
        h: 1.0,
      },
      &self.monitors,
    );
    let wrap_width = wrap_width.min((bounds.right - bounds.left).max(1));
    self.model.begin_text(before.as_ref());
    let size = self.model.text_size;
    let input_rect = text_input_rect(
      point,
      wrap_width,
      (1, size * 2),
      bounds,
      self.toolbar_rect(controller, rect),
    );
    let field = text_field::TextField::new(
      hwnd,
      input_rect,
      size,
      existing.map(|t| t.content.as_str()).unwrap_or(""),
    )?;
    self.text_edit = Some(TextEdit {
      field,
      before,
      point,
      wrap_width,
      preview: None,
      resizing: None,
      moving: None,
      input_rect,
      preview_point: point,
    });
    self.model.text_started();
    self.text_changed(controller, hwnd, None);
    invalidate(hwnd);
    Ok(())
  }

  pub fn text_changed(
    &mut self,
    controller: &SelectionControllerState,
    hwnd: HWND,
    child: Option<HWND>,
  ) {
    let Some(rect) = EditorModel::confirmed(controller) else {
      return;
    };
    let toolbar = self.toolbar_rect(controller, rect);
    let old_text_bounds = self.text_selection_bounds();
    let old_chrome = self.chrome_region(controller, rect);
    let Some(edit) = &mut self.text_edit else {
      return;
    };
    if child.is_some_and(|child| child != edit.field.hwnd) {
      return;
    }
    if edit.moving.is_some() {
      let previous = edit.preview_point;
      let (dx, dy) = (edit.point.0 - previous.0, edit.point.1 - previous.1);
      edit.input_rect = RECT {
        left: edit.input_rect.left + dx,
        right: edit.input_rect.right + dx,
        top: edit.input_rect.top + dy,
        bottom: edit.input_rect.bottom + dy,
      };
      if let Some(preview) = &mut edit.preview {
        preview.points = vec![edit.point];
      }
      edit.preview_point = edit.point;
      edit.field.suspend_for_move();
      let damage = cache::union(old_chrome, self.chrome_region(controller, rect));
      invalidate_region(hwnd, damage);
      return;
    }
    let result = (|| -> Result<()> {
      let content = edit.field.content()?;
      let bounds = toolbar_bounds(
        controller,
        Rect {
          x: edit.point.0 as f64,
          y: edit.point.1 as f64,
          w: 1.0,
          h: 1.0,
        },
        &self.monitors,
      );
      let (preview, extent) = self.model.text_preview(
        edit.preview.as_ref(),
        edit.before.as_ref(),
        edit.point,
        content,
        edit.wrap_width,
        edit.resizing.is_some(),
      )?;
      edit.preview = preview;
      edit.field.style(
        self.model.text_size,
        COLORS[self.model.color],
        self.model.text_appearance,
      )?;
      // Synchronize a child suspended during movement even if its model rect already matches.
      edit.field.synchronize_after_move(edit.input_rect)?;
      // Apply width before measuring native wraps, without changing height twice per keystroke.
      let input_rect = text_input_rect(
        edit.point,
        edit.wrap_width,
        (
          extent.0,
          (edit.input_rect.bottom - edit.input_rect.top - 8).max(1),
        ),
        bounds,
        toolbar,
      );
      if input_rect != edit.input_rect {
        edit.field.layout(input_rect)?;
        edit.input_rect = input_rect;
      }
      let input_rect = text_input_rect(
        edit.point,
        edit.wrap_width,
        (extent.0, edit.field.content_height()?),
        bounds,
        toolbar,
      );
      if input_rect != edit.input_rect {
        edit.field.layout(input_rect)?;
        edit.input_rect = input_rect;
      }
      edit.preview_point = edit.point;
      Ok(())
    })();
    match result {
      Ok(()) => self.model.clear_toolbar_error(),
      Err(error) => {
        tracing::warn!(%error, "Failed to update live text preview");
        self.model.text_error = true;
      },
    }
    let mut damage = cache::union(old_chrome, self.chrome_region(controller, rect));
    for bounds in [old_text_bounds, self.text_selection_bounds()]
      .into_iter()
      .flatten()
    {
      damage = cache::union(
        damage,
        RECT {
          left: bounds.left - 8,
          top: bounds.top - 8,
          right: bounds.right + 8,
          bottom: bounds.bottom + 8,
        },
      );
    }
    invalidate_region(hwnd, damage);
  }

  pub fn complete_text(&mut self, hwnd: HWND, commit: bool, child: Option<HWND>) {
    let Some(edit) = &self.text_edit else {
      return;
    };
    if child.is_some_and(|child| child != edit.field.hwnd) {
      return;
    }
    let prepared = if commit {
      match edit.field.content() {
        Ok(content) => match self.model.prepare_text(content, edit.wrap_width) {
          Ok(data) => data,
          Err(error) => {
            tracing::warn!(%error,"Failed to prepare annotation text");
            self.model.report_render_failure();
            invalidate(hwnd);
            return;
          },
        },
        Err(error) => {
          tracing::warn!(%error,"Inline annotation text exceeds input limit or could not be read");
          self.model.text_error = true;
          invalidate(hwnd);
          return;
        },
      }
    } else {
      None
    };
    let Some(edit) = self.text_edit.take() else {
      return;
    };
    if edit.resizing.is_some() || edit.moving.is_some() {
      self.model.toolbar_press = false;
      // SAFETY: this thread owns the active width gesture; completion releases its capture.
      if let Err(error) = unsafe { ReleaseCapture() } {
        tracing::warn!(%error, "Text resize capture release failed");
      }
    }
    let before = edit.before;
    if commit {
      self.model.commit_text(before, edit.point, prepared);
    }
    drop(edit.field);
    // SAFETY: restores input to this thread's live parent after child disposal.
    if let Err(error) = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd)) }
      && unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() } != hwnd
    {
      tracing::warn!(%error,"Failed to restore overlay text focus");
    }
    self.model.text_error = false;
    self.model.reconcile_selection();
    invalidate(hwnd);
  }
}
