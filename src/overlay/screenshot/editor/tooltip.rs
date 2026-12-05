//! Painting the hover tooltips (`model/tooltip.rs`) on Windows.

use super::layout::{Metrics, button_tooltip_rect, inset, toolbar_bounds};
use super::{ACTIONS, AnnotationEditor, ERROR_TOOLTIP_WIDTH};
use crate::overlay::selection::Rect;
use crate::overlay::selection_core::SelectionControllerState;
use crate::overlay::theme;
use anyhow::Result;
use std::time::Instant;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::HDC;

pub(super) use super::super::model::tooltip::ButtonTip;
#[cfg(test)]
pub(super) use super::super::model::tooltip::{RESHOW_GRACE, TOOLTIP_DELAY, tooltip_key};

impl AnnotationEditor {
  pub(super) fn update_button_tip(&mut self, controller: &SelectionControllerState, now: Instant) {
    let candidate =
      self
        .model
        .tip_candidate(controller, self.current_hover_key(controller), &ACTIONS);
    let animate = self.motion.enabled();
    self
      .button_tip
      .update(candidate, self.model.toolbar_press, now, animate);
  }

  pub(super) fn draw_button_tip(
    &mut self,
    controller: &SelectionControllerState,
    dc: HDC,
    rect: Rect,
    toolbar: RECT,
    m: Metrics,
  ) -> Result<()> {
    let Some(button) = self.button_tip.shown else {
      return Ok(());
    };
    let now = Instant::now();
    let fade = self.button_tip.fade.value(now);
    let alpha = (fade * 255.0).round() as u8;
    let key = self.model.tip_key(button);
    let Some(key) = key.filter(|_| alpha > 0) else {
      return Ok(());
    };
    let label = crate::i18n::native_settings(&self.lang, key).map_err(anyhow::Error::msg)?;
    let bounds = toolbar_bounds(controller, rect, &self.monitors);
    let max_width = m.px(ERROR_TOOLTIP_WIDTH).min(bounds.right - bounds.left);
    let (pad_x, pad_y) = (m.px(8), m.px(5));
    let style = crate::overlay::chrome::TextStyle::COORDINATES;
    let (width, height) = self.button_tip_chrome.measure_text_box(
      &label,
      style.scaled(m.scale),
      (max_width - pad_x * 2).max(1) as f32,
    )?;
    let panel = button_tooltip_rect(
      toolbar,
      button,
      bounds,
      (width.ceil() as i32 + pad_x * 2).min(max_width),
      height.ceil() as i32 + pad_y * 2,
      m,
    );
    let mut scene = crate::overlay::chrome::Scene::scaled(m.scale)?;
    scene.rounded(panel, m.radius(6.0), theme::OUTLINE, 255)?;
    scene.rounded(inset(panel, 1), m.radius(6.0) - 1.0, theme::SURFACE, 255)?;
    scene.styled_text(
      RECT {
        left: panel.left + pad_x,
        right: panel.right - pad_x,
        top: panel.top + pad_y,
        bottom: panel.bottom - pad_y,
      },
      &label,
      style,
      theme::TEXT,
    )?;
    let offset = ((1.0 - fade) * 4.0 * m.scale).round() as i32
      * if panel.bottom <= toolbar.top { 1 } else { -1 };
    self.button_tip_chrome.render_with_offset(
      dc,
      panel,
      &scene,
      alpha,
      offset.clamp(-panel.top.max(0), (controller.height - panel.bottom).max(0)),
    )
  }
}
