//! Tool modes and numbered markers.

use super::{COLORS, DrawingLimit, EditorModel};
use crate::overlay::screenshot::history;
use crate::screenshot::annotations::{Annotation, Label, MAX_ANNOTATIONS, Tool};

impl EditorModel {
  /// Blur regions have no color or stroke to change.
  pub(in crate::overlay::screenshot) fn blur_mode(&self) -> bool {
    self.tool == Tool::Blur
      || self.selected.is_some_and(|id| {
        self
          .annotations
          .iter()
          .any(|a| a.id == id && a.tool == Tool::Blur)
      })
  }

  /// The size picker shows the Highlighter's painted thicknesses instead of the pen's.
  pub(in crate::overlay::screenshot) fn highlighter_mode(&self) -> bool {
    self.tool == Tool::Highlighter
      || self.selected.is_some_and(|id| {
        self
          .annotations
          .iter()
          .any(|a| a.id == id && a.tool == Tool::Highlighter)
      })
  }

  pub(in crate::overlay::screenshot) fn marker_mode(&self) -> bool {
    self.tool == Tool::Marker
      || self.selected.is_some_and(|id| {
        self
          .annotations
          .iter()
          .any(|a| a.id == id && a.tool == Tool::Marker)
      })
  }

  pub(in crate::overlay::screenshot) fn place_marker(&mut self, point: (i32, i32)) {
    let Some(next_id) = self.next_id.checked_add(1) else {
      self.limited = Some(DrawingLimit::Identifier);
      tracing::error!("Annotation identifier limit reached");
      return;
    };
    let Some(number) = self.history.next_marker() else {
      self.limited = Some(DrawingLimit::Marker);
      return;
    };
    if self.annotations.len() >= MAX_ANNOTATIONS {
      self.limited = Some(DrawingLimit::Drawings);
      return;
    }
    let annotation = Annotation {
      corner_radius: 0,
      rotation_millidegrees: 0,
      path_transform: crate::screenshot::path::IDENTITY,
      curve_controls: Vec::new(),
      pen_nodes: Vec::new(),
      label: Some(Label::Number(number)),
      id: self.next_id,
      tool: Tool::Marker,
      points: vec![point],
      color: COLORS[self.color],
      width: 3,
    };
    let id = annotation.id;
    if self.apply_change(history::Change {
      counter: Some((number - 1, number)),
      index: self.annotations.len(),
      before: None,
      after: Some(annotation),
    }) {
      self.next_id = next_id;
      self.selected = Some(id);
    }
  }
}
