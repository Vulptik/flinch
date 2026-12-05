//! Which drawings a frame shows: the settled ones, and the previews of the gesture in progress.

use super::EditorModel;
#[cfg(not(windows))]
use crate::screenshot::annotations::RECT;
use crate::screenshot::annotations::{Annotation, Tool};
#[cfg(windows)]
use windows::Win32::Foundation::RECT;

impl EditorModel {
  /// Settled drawings in order, without the ones a gesture is moving or the text field (`editing`)
  /// has open; their previews are drawn on top instead.
  pub(in crate::overlay::screenshot) fn completed_drawings(
    &self,
    editing: Option<u64>,
  ) -> Vec<&Annotation> {
    self
      .annotations
      .iter()
      .filter(|drawing| {
        editing.is_none_or(|id| id != drawing.id)
          && self
            .moving
            .as_ref()
            .is_none_or(|moving| moving.before.id != drawing.id)
          && !self
            .group_move
            .iter()
            .any(|moving| moving.before.id == drawing.id)
      })
      .collect()
  }

  /// The moved drawing, its group and the draft, as they would be released now.
  pub(in crate::overlay::screenshot) fn gesture_previews(
    &self,
  ) -> impl Iterator<Item = &Annotation> {
    self
      .moving
      .iter()
      .map(|moving| &moving.preview)
      .chain(self.group_move.iter().map(|moving| &moving.preview))
      .chain(self.draft.iter())
  }
}

/// The selected drawing's edit handles, in capture pixels.
pub(in crate::overlay::screenshot) struct SelectionHandles {
  /// Arrow ends and bend (or a curved arrow's points).
  pub(in crate::overlay::screenshot) geometry: Option<Vec<(f64, f64)>>,
  /// A shape's rotated frame: corners and edge midpoints.
  pub(in crate::overlay::screenshot) shape: Option<[(f64, f64); 8]>,
  pub(in crate::overlay::screenshot) radius: Option<(f64, f64)>,
  pub(in crate::overlay::screenshot) rotation: Option<(f64, f64)>,
  /// A pen or highlighter path's editable nodes in node mode.
  pub(in crate::overlay::screenshot) pen_nodes: Option<Vec<(f64, f64)>>,
  pub(in crate::overlay::screenshot) selected_node: Option<(f64, f64)>,
}

/// The outline drawn around a selected drawing; Blur's soft edge stays outside it.
pub(in crate::overlay::screenshot) fn chrome_bounds(drawing: &Annotation) -> Option<RECT> {
  let bounds = drawing.paint_bounds()?;
  if drawing.tool != Tool::Blur {
    return Some(bounds);
  }
  let edge = crate::screenshot::blur::SOFT_EDGE;
  Some(RECT {
    left: bounds.left + edge,
    top: bounds.top + edge,
    right: bounds.right - edge,
    bottom: bounds.bottom - edge,
  })
}

impl EditorModel {
  /// Outlines of the other drawings in an object-mode group, as they are being moved.
  pub(in crate::overlay::screenshot) fn group_chrome(&self) -> Vec<RECT> {
    self
      .group_selection
      .iter()
      .filter(|_| self.object_mode)
      .filter(|id| Some(**id) != self.selected)
      .filter_map(|id| {
        self
          .group_move
          .iter()
          .find(|m| m.before.id == *id)
          .map(|m| &m.preview)
          .or_else(|| self.annotations.iter().find(|a| a.id == *id))
      })
      .filter_map(chrome_bounds)
      .collect()
  }

  /// The selected drawing as it shows now: its move preview while it is being moved.
  pub(in crate::overlay::screenshot) fn selected_preview(&self) -> Option<&Annotation> {
    self
      .moving
      .as_ref()
      .map(|moving| &moving.preview)
      .or_else(|| {
        self
          .annotations
          .iter()
          .find(|drawing| Some(drawing.id) == self.selected)
      })
  }

  /// The handles the selected drawing offers; none for a group. No rotation handle while the text
  /// field (`text_editing`) is open.
  pub(in crate::overlay::screenshot) fn selection_handles(
    &self,
    text_editing: bool,
  ) -> SelectionHandles {
    let selected = self.selected_preview();
    let geometry_handles = if self.group_selection.len() < 2 {
      selected
        .and_then(crate::screenshot::arrow::Arrow::from_annotation)
        .map(|arrow| {
          if let Some(a) = selected.filter(|a| !a.curve_controls.is_empty()) {
            a.points
              .iter()
              .map(|&(x, y)| (x as f64, y as f64))
              .collect::<Vec<_>>()
          } else {
            arrow.handles().to_vec()
          }
        })
    } else {
      None
    };
    let shape_handles = if self.group_selection.len() < 2 {
      selected
        .filter(|a| self.node_mode != Some(a.id))
        .and_then(crate::screenshot::shape::handles)
    } else {
      None
    };
    let radius_handle = if self.group_selection.len() < 2 {
      selected.and_then(crate::screenshot::shape::radius_handle)
    } else {
      None
    };
    let rotation_handle = if self.group_selection.len() < 2 && !text_editing {
      selected
        .filter(|a| self.node_mode != Some(a.id))
        .and_then(crate::screenshot::shape::rotation_handle)
    } else {
      None
    };
    let pen_nodes = selected
      .filter(|a| {
        a.tool.freehand() && self.node_mode == Some(a.id) && self.group_selection.len() < 2
      })
      .map(|a| {
        self
          .node_indices
          .iter()
          .filter_map(|i| a.points.get(*i))
          .map(|&(x, y)| crate::screenshot::path::world(a, (x as f64, y as f64)))
          .collect::<Vec<_>>()
      });
    let selected_node_point = selected.and_then(|a| {
      self.selected_node.and_then(|i| {
        if a.tool == Tool::Arrow && a.curve_controls.is_empty() {
          crate::screenshot::arrow::Arrow::from_annotation(a)?
            .handles()
            .get(i)
            .copied()
        } else {
          let &(x, y) = a.points.get(i)?;
          Some(crate::screenshot::path::world(a, (x as f64, y as f64)))
        }
      })
    });
    SelectionHandles {
      geometry: geometry_handles,
      shape: shape_handles,
      radius: radius_handle,
      rotation: rotation_handle,
      pen_nodes,
      selected_node: selected_node_point,
    }
  }
}
