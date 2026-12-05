//! Optional screenshot-only input and chrome, owned by the selection window thread.
//!
//! This module owns editor state and initialization. Its private `editor/` modules
//! implement document history, input, objects, text, toolbar and rendering.
//! All state and native resources remain on the selection window owner thread.

use windows::Win32::Foundation::RECT;

#[cfg(test)]
use crate::overlay::selection::Rect;
use crate::screenshot::annotations::Annotation;
#[cfg(test)]
use crate::screenshot::annotations::{TextAppearance, Tool};

#[cfg(test)]
use super::model::ObjectMove;
#[cfg(test)]
use super::model::TOOLS;
use super::model::{
  COLORS, CanvasPress, DrawingLimit, EditorModel, FONT_SIZES, KeyEffect, ToolbarEffect,
};

pub(crate) use redact::READY as REDACT_READY;

const CELL: i32 = 38;
const CELL_GAP: i32 = 4;
const BUTTONS: i32 = 14;
/// Toolbar order of the action indices; 8 is the Highlighter, added after the others were numbered.
const ACTIONS: [i32; 14] = [0, 12, 1, 8, 2, 3, 4, 16, 13, 14, 7, 11, 5, 6];
const GROUP_STARTS: [i32; 3] = [2, 10, 12];
const GROUP_GAP: i32 = 8;
/// The same as the vertical padding, so the end buttons sit as far from the edge as the others.
const PANEL_PAD: i32 = 6;
const GRIP_WIDTH: i32 = 32;
const TOOLBAR_VERTICAL_PAD: i32 = 6;
const ERROR_BADGE_SIZE: i32 = 18;
const ERROR_TOOLTIP_WIDTH: i32 = 300;
const ERROR_TOOLTIP_HEIGHT: i32 = 100;
struct TextEdit {
  field: super::text_field::TextField,
  before: Option<Annotation>,
  point: (i32, i32),
  wrap_width: i32,
  preview: Option<Annotation>,
  resizing: Option<(i32, i32)>,
  moving: Option<((i32, i32), (i32, i32))>,
  input_rect: RECT,
  preview_point: (i32, i32),
}

/// The capture under the drawings, which blur regions read.
pub(crate) struct FrozenPixels {
  pub(crate) rgba: std::sync::Arc<Vec<u8>>,
  pub(crate) width: u32,
  pub(crate) height: u32,
}

pub struct AnnotationEditor {
  frozen: Option<FrozenPixels>,
  pub(crate) model: EditorModel,
  text_edit: Option<TextEdit>,
  scene_cache: super::cache::SceneCache,
  motion: crate::overlay::motion::Motion,
  error_fade: crate::overlay::motion::Tween,
  error_chrome: crate::overlay::chrome::Renderer,
  button_tip: tooltip::ButtonTip,
  button_tip_chrome: crate::overlay::chrome::Renderer,
  toolbar_drag: Option<(RECT, (i32, i32))>,
  redaction: redact::Redaction,
  lang: String,
  monitors: Vec<crate::monitors::MonitorInfo>,
  cursors: Option<super::cursors::ToolCursors>,
  chrome: crate::overlay::chrome::Renderer,
  popup_chrome: crate::overlay::chrome::Renderer,
  handle_chrome: crate::overlay::chrome::Renderer,
  pub(crate) diagnostics: Option<super::performance::Diagnostics>,
  pub(crate) paint_sample: super::performance::PaintSample,
}

impl AnnotationEditor {
  pub(crate) fn with_frozen_pixels(mut self, frozen: FrozenPixels) -> Self {
    self.frozen = Some(frozen);
    self
  }

  pub fn new(lang: String) -> Self {
    let monitors = crate::monitors::list_monitors();
    if monitors.is_empty() {
      tracing::warn!("No monitor bounds available for annotation toolbar; using capture bounds");
    }
    Self {
      frozen: None,
      model: EditorModel::new(),
      text_edit: None,
      scene_cache: super::cache::SceneCache::default(),
      motion: crate::overlay::motion::Motion::new(),
      error_fade: crate::overlay::motion::Tween::new(
        0.0,
        std::time::Duration::from_millis(140),
        std::time::Instant::now(),
      ),
      error_chrome: crate::overlay::chrome::Renderer::default(),
      button_tip: tooltip::ButtonTip::new(),
      button_tip_chrome: crate::overlay::chrome::Renderer::default(),
      toolbar_drag: None,
      redaction: redact::Redaction::default(),
      lang,
      monitors,
      cursors: None,
      chrome: crate::overlay::chrome::Renderer::default(),
      popup_chrome: crate::overlay::chrome::Renderer::default(),
      handle_chrome: crate::overlay::chrome::Renderer::default(),
      diagnostics: super::performance::enabled().then(super::performance::Diagnostics::default),
      paint_sample: Default::default(),
    }
  }

  /// A new crop started from inside the editor. Gestures, selection and popovers end, while the
  /// drawings, undo history, tool and crop anchor stay, so the new crop is one undoable step.
  pub fn reselect(&mut self) {
    self.redaction.cancel();
    self.model.reselect();
    self.toolbar_drag = None;
    self.scene_cache.invalidate();
  }

  pub fn clear(&mut self) {
    self.redaction.cancel();
    self.model.clear();
    self.text_edit = None;
    self.scene_cache.invalidate();
    self.toolbar_drag = None;
  }
}

mod cursor;
mod document;
mod input;
mod layout;
mod objects;
mod redact;
mod render;
mod text;
mod toolbar;
mod tooltip;

#[cfg(test)]
#[path = "replay_frames.rs"]
mod replay_frames;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod label_editor_tests;

#[cfg(test)]
mod limit_tests;

#[cfg(test)]
mod tooltip_tests;
