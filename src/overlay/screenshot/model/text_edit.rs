//! Text editing shared by every platform's text field: where a new text box wraps, the drawing
//! shown while typing, and the committed drawing with its undo step. The field itself (a native
//! edit control on Windows) only supplies the typed content.

use super::{COLORS, EditorModel, ObjectMove};
use crate::overlay::screenshot::history;
use crate::overlay::selection::Rect;
use crate::screenshot::annotations::{
  Annotation, Label, TextAppearance, TextData, Tool, text_data,
};
use anyhow::Result;

/// The font popover's sizes, in its order.
pub(in crate::overlay::screenshot) const FONT_SIZES: [i32; 6] = [12, 16, 24, 32, 48, 64];
/// The style popover's appearances, in its order.
const APPEARANCES: [TextAppearance; 3] = [
  TextAppearance::Plain,
  TextAppearance::Outline,
  TextAppearance::Background,
];

/// The text a drawing holds, if it is a text drawing.
pub(in crate::overlay::screenshot) fn text_label(
  annotation: Option<&Annotation>,
) -> Option<&TextData> {
  annotation.and_then(|a| match &a.label {
    Some(Label::Text(t)) => Some(t),
    _ => None,
  })
}

/// A reopened text keeps its wrap width; a new one wraps before the crop's right edge, between
/// 120 and 320 pixels wide.
pub(in crate::overlay::screenshot) fn initial_wrap_width(
  crop: Rect,
  point: (i32, i32),
  existing: Option<&TextData>,
) -> i32 {
  existing
    .map(|t| t.wrap_width)
    .unwrap_or(((crop.x + crop.w) as i32 - point.0 - 3).clamp(120, 320))
}

impl EditorModel {
  /// The size button picks a font size and the text style while text is being edited, the Text
  /// tool is active or a text drawing is selected.
  pub(in crate::overlay::screenshot) fn font_mode(&self, editing: bool) -> bool {
    editing
      || self.tool == Tool::Text
      || self.selected.is_some_and(|id| {
        self
          .annotations
          .iter()
          .any(|a| a.id == id && a.tool == Tool::Text)
      })
  }

  /// Design size at 100% of the popover `button` opens: colour (7), or size (11), which picks a
  /// font size and the text style in font mode.
  pub(in crate::overlay::screenshot) fn picker_size(
    &self,
    button: i32,
    editing: bool,
  ) -> (i32, i32) {
    if button == 11 && self.font_mode(editing) {
      (192, if self.text_style_open { 128 } else { 200 })
    } else {
      (176, 128)
    }
  }

  /// A size picked from the font popover (`FONT_SIZES` order); the popover closes.
  pub(in crate::overlay::screenshot) fn choose_font_size(&mut self, index: usize) {
    if let Some(size) = FONT_SIZES.get(index) {
      self.text_size = *size;
      self.width_open = false;
    }
  }

  /// A style picked from the text style popover (Plain, Outline, Background); the popover closes.
  pub(in crate::overlay::screenshot) fn choose_text_appearance(&mut self, index: usize) {
    if let Some(appearance) = APPEARANCES.get(index) {
      self.text_appearance = *appearance;
      self.width_open = false;
    }
  }

  /// The selected drawing's place in the stack.
  pub(in crate::overlay::screenshot) fn selected_index(&self) -> Option<usize> {
    self
      .annotations
      .iter()
      .position(|a| Some(a.id) == self.selected)
  }

  /// Holds the drawing at `index` for a drag from `pos`: a move, or with `resizing_text` a text
  /// width change.
  pub(in crate::overlay::screenshot) fn hold_drawing(&mut self, index: usize, pos: (f64, f64)) {
    let Some(before) = self.annotations.get(index).cloned() else {
      return;
    };
    self.moving = Some(ObjectMove {
      index,
      preview: before.clone(),
      before,
      start: (pos.0.round() as i32, pos.1.round() as i32),
    });
  }

  /// A press on text drawing `id` at `pos`: true when it completes a double click, which reopens
  /// the text; otherwise it is remembered as the first click.
  pub(in crate::overlay::screenshot) fn text_click(&mut self, id: u64, pos: (f64, f64)) -> bool {
    let interval = super::double_click_ms();
    let double = self.last_text_click.is_some_and(|(old, time, point)| {
      old == id
        && time.elapsed().as_millis() <= interval
        && (point.0 - pos.0).abs() <= 4.0
        && (point.1 - pos.1).abs() <= 4.0
    });
    self.last_text_click = if double {
      None
    } else {
      Some((id, std::time::Instant::now(), pos))
    };
    double
  }

  /// Before the field opens: a reopened text brings back its size, style and color and stays
  /// selected; a new one clears the selection.
  pub(in crate::overlay::screenshot) fn begin_text(&mut self, before: Option<&Annotation>) {
    self.group_selection.clear();
    let existing = text_label(before);
    let size = existing.map(|t| t.size).unwrap_or(self.text_size);
    self.text_size = size;
    if let Some(data) = existing {
      self.text_appearance = data.appearance;
    }
    if let Some(drawing) = before {
      self.selected = Some(drawing.id);
      if let Some(index) = COLORS.iter().position(|color| *color == drawing.color) {
        self.color = index;
      }
    } else {
      self.selected = None;
    }
  }

  /// Once the field is open, the Text tool is active and its popovers are closed.
  pub(in crate::overlay::screenshot) fn text_started(&mut self) {
    self.tool = Tool::Text;
    self.object_mode = false;
    self.width_open = false;
    self.text_style_open = false;
    self.text_error = false;
  }

  /// The drawing shown while typing, `None` while the field holds only whitespace, and the
  /// laid-out text's extent. `previous` is the drawing shown before this keystroke; its layout is
  /// kept while the content, size and wrap width are unchanged, or while the width is dragged.
  pub(in crate::overlay::screenshot) fn text_preview(
    &self,
    previous: Option<&Annotation>,
    before: Option<&Annotation>,
    point: (i32, i32),
    content: String,
    wrap_width: i32,
    resizing: bool,
  ) -> Result<(Option<Annotation>, (i32, i32))> {
    let mut data = match text_label(previous) {
      Some(data)
        if data.content == content
          && data.size == self.text_size
          && (data.wrap_width == wrap_width || resizing) =>
      {
        data.clone()
      },
      _ => text_data(content.clone(), self.text_size, wrap_width)?,
    };
    data.appearance = self.text_appearance;
    let extent = data.extent;
    let preview = (!content.trim().is_empty()).then(|| Annotation {
      id: before.map(|drawing| drawing.id).unwrap_or(self.next_id),
      tool: Tool::Text,
      points: vec![point],
      color: COLORS[self.color],
      width: 3,
      label: Some(Label::Text(data)),
      corner_radius: 0,
      rotation_millidegrees: 0,
      path_transform: crate::screenshot::path::IDENTITY,
      curve_controls: Vec::new(),
      pen_nodes: Vec::new(),
    });
    Ok((preview, extent))
  }

  /// The text to commit, laid out in the current size and style; `None` for blank content, which
  /// removes a reopened text.
  pub(in crate::overlay::screenshot) fn prepare_text(
    &self,
    content: String,
    wrap_width: i32,
  ) -> Result<Option<TextData>> {
    if content.trim().is_empty() {
      return Ok(None);
    }
    let mut data = text_data(content, self.text_size, wrap_width)?;
    data.appearance = self.text_appearance;
    Ok(Some(data))
  }

  /// Records the finished text as one undo step: a new drawing, a changed one in place of
  /// `before`, or `before` removed when `prepared` is `None`. The result stays selected.
  pub(in crate::overlay::screenshot) fn commit_text(
    &mut self,
    before: Option<Annotation>,
    point: (i32, i32),
    prepared: Option<TextData>,
  ) {
    let index = before
      .as_ref()
      .and_then(|a| self.annotations.iter().position(|item| item.id == a.id))
      .unwrap_or(self.annotations.len());
    let id = before.as_ref().map(|a| a.id).unwrap_or(self.next_id);
    let rotation = before.as_ref().map_or(0, |a| a.rotation_millidegrees);
    let after = prepared.map(|data| Annotation {
      corner_radius: 0,
      rotation_millidegrees: rotation,
      path_transform: crate::screenshot::path::IDENTITY,
      curve_controls: Vec::new(),
      pen_nodes: Vec::new(),
      label: Some(Label::Text(data)),
      id,
      tool: Tool::Text,
      points: vec![point],
      color: COLORS[self.color],
      width: 3,
    });
    let is_new = before.is_none() && after.is_some();
    if self.apply_change(history::Change {
      counter: None,
      index,
      before,
      after,
    }) && is_new
    {
      self.next_id = self.next_id.saturating_add(1);
    }
    self.selected = self
      .annotations
      .iter()
      .find(|drawing| drawing.id == id)
      .map(|drawing| drawing.id);
  }
}
