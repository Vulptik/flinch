//! The Text tool on Linux: the overlay's Slint field holds what is typed, and everything else is
//! the shared model's, routed as the Windows editor routes it (`editor/text.rs`, `editor/input.rs`):
//! where a field opens and wraps, the drawing it becomes, reopening by double click, dragging its
//! border or width handle, and committing it as one undo step.

use anyhow::{Result, anyhow};

use super::LinuxEditor;
use crate::overlay::screenshot::model::{
  DrawingLimit, EditorModel, dragged_wrap_width, editing_bounds, initial_wrap_width,
  text_border_hit, text_box_bounds, text_input_rect, text_label, width_handle_hit,
};
use crate::overlay::selection::controller::SelectionControllerState;
use crate::screenshot::annotations::{
  Annotation, MAX_ANNOTATIONS, RECT, TextAppearance, Tool, label_contrast,
};

/// An open text field.
pub(super) struct TextEdit {
  /// The text drawing being changed; `None` for a new one.
  pub(super) before: Option<Annotation>,
  pub(super) point: (i32, i32),
  pub(super) wrap_width: i32,
  /// The drawing the content makes now; `None` while it is blank.
  preview: Option<Annotation>,
  extent: (i32, i32),
  /// Pointer x and wrap width where a width drag started.
  pub(super) resizing: Option<(i32, i32)>,
  /// Pointer and anchor where a border drag started.
  pub(super) moving: Option<((i32, i32), (i32, i32))>,
  input_rect: RECT,
  content: String,
}

/// What the overlay draws for the open field, in capture pixels.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextField {
  /// Where the field sits; the text starts at its top-left corner.
  pub(crate) rect: RECT,
  pub(crate) size: i32,
  pub(crate) color: [u8; 3],
  /// The outline or background colour behind the text.
  pub(crate) contrast: [u8; 3],
  pub(crate) appearance: TextAppearance,
  /// The laid-out text's size, which a background covers.
  pub(crate) extent: (i32, i32),
}

/// The screen the field stays on: the frozen frame the overlay covers.
fn screen(controller: &SelectionControllerState) -> RECT {
  RECT {
    left: 0,
    top: 0,
    right: controller.width,
    bottom: controller.height,
  }
}

fn rounded(pos: (f64, f64)) -> (i32, i32) {
  (pos.0.round() as i32, pos.1.round() as i32)
}

impl LinuxEditor {
  pub(crate) fn text_editing(&self) -> bool {
    self.text_edit.is_some()
  }

  /// Changes every time a field opens, so the window loads each field's content once.
  pub(crate) fn text_serial(&self) -> u64 {
    self.text_serial
  }

  /// The content a field opened with.
  pub(crate) fn text_content(&self) -> Option<&str> {
    self.text_edit.as_ref().map(|edit| edit.content.as_str())
  }

  /// The drawing left out of the preview while its field is open.
  pub(crate) fn editing_id(&self) -> Option<u64> {
    self
      .text_edit
      .as_ref()
      .and_then(|edit| edit.before.as_ref())
      .map(|before| before.id)
  }

  pub(crate) fn text_field(&self) -> Option<TextField> {
    let edit = self.text_edit.as_ref()?;
    let color = super::COLORS[self.model.color.min(super::COLORS.len() - 1)];
    Some(TextField {
      rect: edit.input_rect,
      size: self.model.text_size,
      color,
      contrast: label_contrast(color),
      appearance: self.model.text_appearance,
      extent: edit.extent,
    })
  }

  /// The text drawing the selection chrome frames: the open field's, or the selected one.
  pub(super) fn selected_text(&self) -> Option<&Annotation> {
    if let Some(edit) = &self.text_edit {
      return edit.preview.as_ref();
    }
    self
      .model
      .moving
      .as_ref()
      .map(|moving| &moving.preview)
      .or_else(|| {
        self
          .model
          .annotations
          .iter()
          .find(|drawing| Some(drawing.id) == self.model.selected)
      })
      .filter(|drawing| drawing.tool == Tool::Text)
  }

  pub(super) fn text_selection_bounds(&self) -> Option<RECT> {
    if let Some(edit) = &self.text_edit {
      return Some(editing_bounds(edit.input_rect));
    }
    self.selected_text().and_then(text_box_bounds)
  }

  /// `pos` in the selected text's own frame, which may be rotated; the open field never is.
  fn text_frame_point(&self, pos: (f64, f64)) -> (f64, f64) {
    if self.text_edit.is_none() {
      self
        .selected_text()
        .map_or(pos, |a| crate::screenshot::shape::rotate(a, pos, true))
    } else {
      pos
    }
  }

  pub(super) fn text_resize_hit(&self, pos: (f64, f64)) -> bool {
    let pos = self.text_frame_point(pos);
    self.model.group_selection.len() < 2
      && self
        .text_selection_bounds()
        .is_some_and(|bounds| width_handle_hit(bounds, pos))
  }

  pub(super) fn text_border_hit(&self, bounds: RECT, pos: (f64, f64)) -> bool {
    text_border_hit(bounds, self.text_frame_point(pos))
  }

  /// A press on the text drawing at `index`: a double click reopens it, a single one holds it
  /// to move.
  pub(super) fn begin_text_object(&mut self, controller: &SelectionControllerState, index: usize) {
    let Some(before) = self.model.annotations.get(index).cloned() else {
      return;
    };
    let pos = controller.cursor_pos;
    let double = self.model.text_click(before.id, pos);
    self.model.selected = Some(before.id);
    self.model.reconcile_selection();
    if double {
      if let Err(error) = self.start_text(controller, Some(before)) {
        tracing::error!(%error, "Failed to reopen text by double click");
        self.model.report_render_failure();
      }
    } else {
      self.model.hold_drawing(index, pos);
    }
  }

  /// The Text tool pressed inside the crop: reopens the text drawing under the pointer, or opens
  /// a field for a new one.
  pub(super) fn press_text(&mut self, controller: &SelectionControllerState, pos: (f64, f64)) {
    if let Some(index) = self
      .model
      .hit_drawing(pos)
      .filter(|index| self.model.annotations[*index].tool == Tool::Text)
    {
      self.begin_text_object(controller, index);
      return;
    }
    if self.model.annotations.len() >= MAX_ANNOTATIONS {
      self.model.limited = Some(DrawingLimit::Drawings);
      return;
    }
    if let Err(error) = self.start_text(controller, None) {
      tracing::error!(%error, "Failed to open the text field");
      self.model.report_render_failure();
    }
  }

  pub(super) fn start_text(
    &mut self,
    controller: &SelectionControllerState,
    before: Option<Annotation>,
  ) -> Result<()> {
    let rect = EditorModel::confirmed(controller)
      .ok_or_else(|| anyhow!("Text requires a confirmed crop"))?;
    let point = before
      .as_ref()
      .and_then(|a| a.points.first().copied())
      .unwrap_or_else(|| rounded(controller.cursor_pos));
    let existing = text_label(before.as_ref());
    let screen = screen(controller);
    let wrap_width =
      initial_wrap_width(rect, point, existing).min((screen.right - screen.left).max(1));
    self.model.begin_text(before.as_ref());
    let content = existing.map(|t| t.content.clone()).unwrap_or_default();
    let size = self.model.text_size;
    self.text_edit = Some(TextEdit {
      before,
      point,
      wrap_width,
      preview: None,
      extent: (1, size),
      resizing: None,
      moving: None,
      input_rect: text_input_rect(point, wrap_width, (1, size * 2), screen, screen),
      content,
    });
    self.text_serial = self.text_serial.wrapping_add(1);
    self.model.text_started();
    self.refresh_text(controller);
    Ok(())
  }

  /// The field's content changed.
  pub(crate) fn text_edited(&mut self, controller: &SelectionControllerState, content: String) {
    if let Some(edit) = &mut self.text_edit {
      edit.content = content;
    }
    self.refresh_text(controller);
  }

  /// Lays the open field's content out again in the current size, style and wrap width.
  pub(super) fn refresh_text(&mut self, controller: &SelectionControllerState) {
    let screen = screen(controller);
    let Self {
      model, text_edit, ..
    } = self;
    let Some(edit) = text_edit else {
      return;
    };
    let result = model
      .text_preview(
        edit.preview.as_ref(),
        edit.before.as_ref(),
        edit.point,
        edit.content.clone(),
        edit.wrap_width,
        edit.resizing.is_some(),
      )
      .map(|(preview, extent)| {
        edit.preview = preview;
        edit.extent = extent;
        // An empty field still holds one line.
        let height = extent.1.max(model.text_size);
        edit.input_rect = text_input_rect(
          edit.point,
          edit.wrap_width,
          (extent.0, height),
          screen,
          screen,
        );
      });
    match result {
      Ok(()) => model.clear_toolbar_error(),
      Err(error) => {
        tracing::warn!(%error, "Failed to update live text preview");
        model.text_error = true;
      },
    }
  }

  /// Closes the field: `commit` keeps what was typed as one undo step, otherwise the text stays as
  /// it was. A text that cannot be laid out keeps the field open.
  pub(crate) fn complete_text(&mut self, commit: bool) {
    let Some(edit) = &self.text_edit else {
      return;
    };
    let prepared = if commit {
      match self
        .model
        .prepare_text(edit.content.clone(), edit.wrap_width)
      {
        Ok(data) => data,
        Err(error) => {
          tracing::warn!(%error, "Failed to prepare annotation text");
          self.model.report_render_failure();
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
    }
    if commit {
      self.model.commit_text(edit.before, edit.point, prepared);
    }
    self.model.text_error = false;
    self.model.reconcile_selection();
  }

  /// A press on the open field's border or width handle, or on a selected text's: starts that
  /// drag. False when the press is elsewhere.
  pub(super) fn press_text_box(
    &mut self,
    controller: &SelectionControllerState,
    rect: crate::overlay::selection::Rect,
  ) -> bool {
    let pos = controller.cursor_pos;
    if self.text_resize_hit(pos) {
      if let Some(edit) = &mut self.text_edit {
        edit.resizing = Some((pos.0.round() as i32, edit.wrap_width));
      } else if let Some(index) = self.model.selected_index() {
        self.model.hold_drawing(index, pos);
        self.model.resizing_text = true;
      }
      self.model.toolbar_press = true;
      return true;
    }
    let inside = matches!(
      crate::overlay::selection::hit_test(&rect, pos),
      crate::overlay::selection::HitResult::Inside
    );
    if self
      .text_selection_bounds()
      .is_some_and(|bounds| self.text_border_hit(bounds, pos))
      && self.model.group_selection.len() < 2
      && inside
    {
      if let Some(edit) = &mut self.text_edit {
        edit.moving = Some((rounded(pos), edit.point));
      } else if let Some(index) = self.model.selected_index() {
        self.model.hold_drawing(index, pos);
      }
      self.model.toolbar_press = true;
      return true;
    }
    false
  }

  /// Follows a border or width drag of the open field. False when none is under way.
  pub(super) fn drag_text(&mut self, controller: &SelectionControllerState, done: bool) -> bool {
    let pos = controller.cursor_pos;
    let size = self.model.text_size;
    let Some(edit) = &mut self.text_edit else {
      return false;
    };
    if let Some((start, point)) = edit.moving {
      edit.point = (
        point.0 + pos.0.round() as i32 - start.0,
        point.1 + pos.1.round() as i32 - start.1,
      );
      if done {
        edit.moving = None;
      }
    } else if let Some((start, width)) = edit.resizing {
      edit.wrap_width = dragged_wrap_width(width, start, pos.0, size);
      if done {
        edit.resizing = None;
      }
    } else {
      return false;
    }
    self.refresh_text(controller);
    true
  }

  /// Picks from the font popover: a size (`FONT_SIZES` order).
  pub(crate) fn choose_font_size(&mut self, controller: &SelectionControllerState, index: usize) {
    self.model.choose_font_size(index);
    self.text_restyled(controller);
  }

  /// Opens the text style list in the font popover.
  pub(crate) fn open_text_style(&mut self, controller: &SelectionControllerState) {
    self.model.text_style_open = true;
    self.text_restyled(controller);
  }

  /// Picks from the text style list: Plain, Outline or Background.
  pub(crate) fn choose_text_appearance(
    &mut self,
    controller: &SelectionControllerState,
    index: usize,
  ) {
    self.model.choose_text_appearance(index);
    self.text_restyled(controller);
  }

  /// As on Windows, a style pick restyles the selected drawing, or the open field.
  fn text_restyled(&mut self, controller: &SelectionControllerState) {
    self.model.restyle_selected(false, self.text_edit.is_some());
    self.refresh_text(controller);
  }

  /// The open popover's design size: colour (7), or the size button's (11).
  pub(crate) fn popover_size(&self) -> (i32, i32) {
    let button = if self.model.color_open { 7 } else { 11 };
    self.model.picker_size(button, self.text_edit.is_some())
  }

  pub(crate) fn font_mode(&self) -> bool {
    self.model.font_mode(self.text_edit.is_some())
  }

  pub(crate) fn text_style_open(&self) -> bool {
    self.model.text_style_open
  }

  pub(crate) fn text_size(&self) -> i32 {
    self.model.text_size
  }

  pub(crate) fn text_appearance(&self) -> TextAppearance {
    self.model.text_appearance
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::overlay::selection::{Rect, SelectionInteraction};
  use crate::screenshot::annotations::Label;

  fn confirmed() -> SelectionControllerState {
    let mut controller = SelectionControllerState::new(800, 600, 0, 0);
    controller.interaction = SelectionInteraction::Confirmed {
      rect: Rect {
        x: 0.0,
        y: 0.0,
        w: 800.0,
        h: 600.0,
      },
      moving: None,
      resizing: None,
      from_snap: false,
    };
    controller
  }

  fn click(editor: &mut LinuxEditor, controller: &mut SelectionControllerState, at: (f64, f64)) {
    controller.cursor_pos = at;
    assert!(editor.pointer_down(controller));
    assert!(!editor.gesture_active() || editor.pointer_up(controller));
  }

  fn content(editor: &LinuxEditor) -> Vec<String> {
    editor
      .annotations()
      .iter()
      .filter_map(|a| match &a.label {
        Some(Label::Text(data)) => Some(data.content.clone()),
        _ => None,
      })
      .collect()
  }

  #[test]
  fn typed_text_commits_as_one_undoable_drawing() {
    let mut controller = confirmed();
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 13, false);
    click(&mut editor, &mut controller, (100.0, 100.0));
    assert!(editor.text_editing());
    let serial = editor.text_serial();
    editor.text_edited(&controller, "Hello".into());
    let field = editor.text_field().expect("open field");
    assert_eq!((field.rect.left, field.rect.top), (100, 100));
    assert!(field.extent.0 > 1);
    assert!(
      editor.keydown(&controller, 0x5A, true, false),
      "keys stay with the text"
    );
    assert!(editor.annotations().is_empty());
    editor.complete_text(true);
    assert!(!editor.text_editing());
    assert_eq!(content(&editor), ["Hello"]);
    assert!(editor.keydown(&controller, 0x5A, true, false));
    assert!(editor.annotations().is_empty());
    assert!(editor.text_serial() == serial);
  }

  #[test]
  fn escape_and_blank_text_leave_nothing() {
    let mut controller = confirmed();
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 13, false);
    click(&mut editor, &mut controller, (50.0, 50.0));
    editor.text_edited(&controller, "Gone".into());
    assert!(editor.keydown(&controller, 0x1B, false, false));
    assert!(!editor.text_editing());
    assert!(editor.annotations().is_empty());
    click(&mut editor, &mut controller, (50.0, 50.0));
    editor.text_edited(&controller, "   ".into());
    editor.complete_text(true);
    assert!(editor.annotations().is_empty());
  }

  #[test]
  fn a_click_off_the_field_or_a_tool_button_commits_it() {
    let mut controller = confirmed();
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 13, false);
    click(&mut editor, &mut controller, (50.0, 50.0));
    editor.text_edited(&controller, "One".into());
    // The click commits the first text and opens a second field where it lands.
    click(&mut editor, &mut controller, (400.0, 400.0));
    assert_eq!(content(&editor), ["One"]);
    assert!(editor.text_editing());
    editor.text_edited(&controller, "Two".into());
    // Colour keeps the field open; a tool button commits it.
    editor.toolbar_action(&controller, 7, false);
    editor.choose_color(&controller, 2);
    assert!(editor.text_editing());
    editor.toolbar_action(&controller, 3, false);
    assert!(!editor.text_editing());
    assert_eq!(content(&editor), ["One", "Two"]);
    assert_eq!(
      editor.annotations()[1].color,
      crate::overlay::screenshot::model::COLORS[2]
    );
  }

  #[test]
  fn a_double_click_reopens_text_and_its_edit_replaces_it() {
    let mut controller = confirmed();
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 13, false);
    click(&mut editor, &mut controller, (100.0, 100.0));
    editor.text_edited(&controller, "Before".into());
    editor.complete_text(true);
    let id = editor.annotations()[0].id;
    click(&mut editor, &mut controller, (110.0, 105.0));
    assert!(!editor.text_editing());
    click(&mut editor, &mut controller, (110.0, 105.0));
    assert!(editor.text_editing());
    assert_eq!(editor.text_content(), Some("Before"));
    assert_eq!(editor.editing_id(), Some(id));
    editor.text_edited(&controller, "After".into());
    editor.complete_text(true);
    assert_eq!(content(&editor), ["After"]);
    assert_eq!(editor.annotations()[0].id, id);
  }

  #[test]
  fn the_width_handle_rewraps_the_open_field() {
    let mut controller = confirmed();
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 13, false);
    click(&mut editor, &mut controller, (100.0, 100.0));
    editor.text_edited(&controller, "Wrap me".into());
    let field = editor.text_field().expect("field");
    let width = field.rect.right - field.rect.left;
    let bounds = editing_bounds(field.rect);
    let handle = (
      f64::from(bounds.right),
      f64::from(bounds.top + bounds.bottom) / 2.0,
    );
    controller.cursor_pos = handle;
    assert!(editor.pointer_down(&controller));
    assert!(editor.text_editing(), "the handle does not commit");
    controller.cursor_pos = (handle.0 + 60.0, handle.1);
    assert!(editor.pointer_move(&controller));
    assert!(editor.pointer_up(&controller));
    let field = editor.text_field().expect("still open");
    assert_eq!(field.rect.right - field.rect.left, width + 60);
  }

  #[test]
  fn font_size_and_style_apply_to_the_open_field() {
    let mut controller = confirmed();
    let mut editor = LinuxEditor::new();
    editor.toolbar_action(&controller, 13, false);
    assert!(editor.font_mode());
    assert_eq!(editor.popover_size(), (192, 200));
    click(&mut editor, &mut controller, (100.0, 100.0));
    editor.text_edited(&controller, "Styled".into());
    editor.toolbar_action(&controller, 11, false);
    editor.choose_font_size(&controller, 4);
    assert_eq!(editor.width_label(), "48");
    editor.toolbar_action(&controller, 11, false);
    editor.open_text_style(&controller);
    assert_eq!(editor.popover_size(), (192, 128));
    editor.choose_text_appearance(&controller, 2);
    assert!(editor.text_editing());
    assert_eq!(
      editor.text_field().expect("field").appearance,
      TextAppearance::Background
    );
    editor.complete_text(true);
    let Some(Label::Text(data)) = &editor.annotations()[0].label else {
      panic!("text drawing");
    };
    assert_eq!(
      (data.size, data.appearance),
      (48, TextAppearance::Background)
    );
  }
}
