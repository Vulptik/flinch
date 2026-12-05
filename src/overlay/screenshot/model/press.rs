//! What a press does: on a toolbar action, and on the canvas inside or around the crop. The
//! platform shell owns hit-testing its own toolbar, pointer capture, repainting, the text field and
//! text detection; these methods report which of those the press needs.

use super::{COLORS, DrawingLimit, EditorModel, ObjectMove, TOOLS};
use crate::overlay::selection::{HitResult, Rect, hit_test};
use crate::screenshot::annotations::{Annotation, MAX_ANNOTATIONS, Tool};

/// What the shell does after a toolbar action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::overlay::screenshot) enum ToolbarEffect {
  /// Nothing beyond the usual press handling.
  None,
  /// The action does not apply to a group; the press is consumed as is.
  Blocked,
  /// Start finding the crop's lines (Blur and the Highlighter use them).
  PrefetchRedaction,
  RedactAllText,
  RedactSensitiveText,
}

/// What the shell does after a press on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::overlay::screenshot) enum CanvasPress {
  /// The press belongs to the crop selection; `true` when the editor still consumes it.
  Pass(bool),
  /// Handled without a gesture: repaint and consume the press.
  Done,
  /// The Text tool pressed inside the crop: the shell's text field takes it.
  Text,
  /// A text drawing was pressed in object mode: the shell may open it for editing, otherwise
  /// `grab_object` moves it.
  ObjectText(usize),
  /// A gesture started: capture the pointer and repaint. `scene` drops the cached scene,
  /// `prefetch` starts finding the crop's lines.
  Gesture { scene: bool, prefetch: bool },
}

impl EditorModel {
  /// Leaves path-node editing when a press may change the selection.
  pub(in crate::overlay::screenshot) fn reset_node_mode(&mut self) {
    if !self.object_mode || self.node_mode.is_some() && self.node_mode != self.selected {
      self.node_mode = None;
      self.node_indices.clear();
      self.selected_node = None;
    }
  }

  /// Runs toolbar action `index` (the `ACTIONS` numbering).
  pub(in crate::overlay::screenshot) fn toolbar_action(
    &mut self,
    index: i32,
    shift: bool,
  ) -> ToolbarEffect {
    let mut effect = ToolbarEffect::None;
    if matches!(index, 0..=4 | 8 | 12..=14 | 16) && index != self.active_tool_button() {
      self.clear_toolbar_error();
    }
    if self.group_selection.len() > 1 && matches!(index, 7 | 11) {
      self.toolbar_press = true;
      return ToolbarEffect::Blocked;
    }
    if matches!(index, 0..=4 | 8 | 13 | 14 | 16) {
      self.group_selection.clear();
    }
    match index {
      0..=4 | 8 => {
        self.tool = if index == 8 {
          Tool::Highlighter
        } else {
          TOOLS[index as usize]
        };
        self.object_mode = false;
        self.selected = None;
        if self.tool == Tool::Highlighter {
          effect = ToolbarEffect::PrefetchRedaction;
        }
      },
      12 => {
        self.object_mode = true;
        self.tool = Tool::Select;
      },
      13 | 14 | 16 => {
        self.tool = match index {
          13 => Tool::Text,
          14 => Tool::Marker,
          _ => Tool::Blur,
        };
        self.object_mode = false;
        self.selected = None;
        self.width_open = false;
        if self.tool == Tool::Blur {
          effect = ToolbarEffect::PrefetchRedaction;
        }
      },
      5 => self.undo(),
      6 => self.redo(),
      7 if !self.blur_mode() => {
        self.color_open = !self.color_open;
        self.width_open = false;
        self.text_style_open = false;
      },
      11 if self.blur_mode() && shift => effect = ToolbarEffect::RedactSensitiveText,
      11 if self.blur_mode() => effect = ToolbarEffect::RedactAllText,
      11 if !self.marker_mode() => {
        self.width_open = !self.width_open;
        self.text_style_open = false;
      },
      _ => {},
    }
    effect
  }

  /// A press on the canvas, after the toolbar and its popovers had their turn.
  pub(in crate::overlay::screenshot) fn press_canvas(
    &mut self,
    rect: Rect,
    pos: (f64, f64),
    shift: bool,
    text_editing: bool,
  ) -> CanvasPress {
    if self.width_open || self.color_open {
      // The first outside click dismisses the popover without starting a gesture.
      self.width_open = false;
      self.text_style_open = false;
      self.color_open = false;
      self.toolbar_press = true;
      CanvasPress::Gesture {
        scene: false,
        prefetch: false,
      }
    } else if self.geometry_handle_hit(pos, text_editing).is_some() {
      if let Some((index, handle)) = self.geometry_handle_hit(pos, text_editing) {
        let before = self.annotations[index].clone();
        self.group_move.clear();
        self.geometry_handle = Some(handle);
        self.selected_node = if before.tool == Tool::Arrow {
          Some(handle)
        } else if before.tool.freehand() && handle >= 16 {
          Some(handle - 16)
        } else {
          None
        };
        self.moving = Some(ObjectMove {
          index,
          preview: before.clone(),
          before,
          start: (pos.0.round() as i32, pos.1.round() as i32),
        });
      }
      CanvasPress::Gesture {
        scene: true,
        prefetch: false,
      }
    } else if self.object_mode && matches!(hit_test(&rect, pos), HitResult::Inside) {
      if shift {
        if let Some(index) = self.hit_drawing(pos) {
          let id = self.annotations[index].id;
          self.toggle_selection(id);
        }
        self.toolbar_press = true;
        return CanvasPress::Done;
      }
      self.selected = self
        .hit_drawing(pos)
        .map(|index| self.annotations[index].id);
      if let Some(index) = self.hit_drawing(pos) {
        if !self.group_selection.contains(&self.annotations[index].id) {
          self.group_selection.clear();
        }
        if self.annotations[index].tool == Tool::Text && self.group_selection.len() < 2 {
          return CanvasPress::ObjectText(index);
        }
        self.grab_object(index, pos);
        CanvasPress::Gesture {
          scene: true,
          prefetch: false,
        }
      } else {
        self.group_selection.clear();
        self.toolbar_press = true;
        CanvasPress::Gesture {
          scene: false,
          prefetch: false,
        }
      }
    } else if matches!(hit_test(&rect, pos), HitResult::Inside)
      && let Some(index) = self.hit_own_drawing(pos)
    {
      // The active tool grabs its own kind of drawing instead of starting a new one.
      let before = self.annotations[index].clone();
      self.selected = Some(before.id);
      self.group_selection.clear();
      self.group_move.clear();
      if crate::screenshot::annotations::WIDTHS.contains(&before.width) {
        self.width = before.width;
      }
      if let Some(color) = COLORS.iter().position(|color| *color == before.color) {
        self.color = color;
      }
      self.moving = Some(ObjectMove {
        index,
        preview: before.clone(),
        before,
        start: (pos.0.round() as i32, pos.1.round() as i32),
      });
      CanvasPress::Gesture {
        scene: true,
        prefetch: false,
      }
    } else if self.tool == Tool::Text && matches!(hit_test(&rect, pos), HitResult::Inside) {
      CanvasPress::Text
    } else if self.tool == Tool::Marker && matches!(hit_test(&rect, pos), HitResult::Inside) {
      self.selected = None;
      self.place_marker((pos.0.round() as i32, pos.1.round() as i32));
      self.toolbar_press = true;
      CanvasPress::Gesture {
        scene: false,
        prefetch: false,
      }
    } else if self.tool != Tool::Select && matches!(hit_test(&rect, pos), HitResult::Inside) {
      let mut prefetch = false;
      if self.annotations.len() >= MAX_ANNOTATIONS {
        self.limited = Some(DrawingLimit::Drawings);
        self.toolbar_press = true;
        tracing::warn!("Screenshot annotation count limit reached");
      } else {
        let point = (pos.0.round() as i32, pos.1.round() as i32);
        // Pressing away from the selected drawing lets it go and starts the next one.
        self.selected = None;
        self.limited = None;
        self.pen_compactions = 0;
        self.draft = Some(Annotation {
          corner_radius: 0,
          rotation_millidegrees: 0,
          path_transform: crate::screenshot::path::IDENTITY,
          curve_controls: Vec::new(),
          pen_nodes: Vec::new(),
          label: None,
          id: 0,
          tool: self.tool,
          points: if self.tool.freehand() {
            vec![point]
          } else {
            vec![point, point]
          },
          color: COLORS[self.color],
          width: self.width,
        });
        // A new crop has no lines yet; most strokes outlast finding them.
        prefetch = self.tool == Tool::Highlighter;
      }
      CanvasPress::Gesture {
        scene: false,
        prefetch,
      }
    } else {
      // A press outside the crop starts a new one with every tool; crop movement and handles
      // belong exclusively to the crop tool.
      CanvasPress::Pass(
        !matches!(hit_test(&rect, pos), HitResult::Outside)
          && (self.tool != Tool::Select || self.object_mode),
      )
    }
  }

  /// Starts moving drawing `index` in object mode, with the rest of its group.
  pub(in crate::overlay::screenshot) fn grab_object(&mut self, index: usize, pos: (f64, f64)) {
    let before = self.annotations[index].clone();
    self.group_move = self
      .annotations
      .iter()
      .enumerate()
      .filter(|(other, a)| *other != index && self.group_selection.contains(&a.id))
      .map(|(index, a)| ObjectMove {
        index,
        before: a.clone(),
        preview: a.clone(),
        start: (pos.0.round() as i32, pos.1.round() as i32),
      })
      .collect();
    if crate::screenshot::annotations::WIDTHS.contains(&before.width) {
      self.width = before.width;
    }
    if let Some(color) = COLORS.iter().position(|color| *color == before.color) {
      self.color = color;
    }
    self.moving = Some(ObjectMove {
      index,
      preview: before.clone(),
      before,
      start: (pos.0.round() as i32, pos.1.round() as i32),
    });
  }
}

impl EditorModel {
  /// A double click on a pen, highlighter or arrow path in object mode enters or edits its nodes.
  /// `on_chrome` is a press on the toolbar or an open popover.
  pub(in crate::overlay::screenshot) fn press_path(
    &mut self,
    pos: (f64, f64),
    shift: bool,
    on_chrome: bool,
    text_editing: bool,
  ) -> bool {
    self.object_mode
      && !shift
      && !on_chrome
      && !self.width_open
      && !self.color_open
      && (self.geometry_handle_hit(pos, text_editing).is_none()
        || self.annotations.iter().any(|a| {
          Some(a.id) == self.selected && a.tool.freehand() && self.node_mode != self.selected
        }))
      && self.path_click(pos)
  }

  /// A colour picked from the colour popover: it becomes the colour and restyles the selection.
  pub(in crate::overlay::screenshot) fn choose_color(&mut self, index: usize, text_editing: bool) {
    self.color = index;
    self.restyle_selected(false, text_editing);
    self.color_open = false;
  }

  /// A row picked from the size popover (`WIDTHS` order).
  pub(in crate::overlay::screenshot) fn choose_width(&mut self, index: usize, text_editing: bool) {
    self.width = crate::screenshot::annotations::WIDTHS[index];
    self.restyle_selected(true, text_editing);
    self.width_open = false;
  }
}
