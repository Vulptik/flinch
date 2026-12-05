//! The selection gesture controller: pointer, button and key handling over the shared selection
//! state, with no windowing calls. Each platform's overlay feeds it overlay-local physical
//! positions and Windows virtual-key codes, then repaints when told to.

use crate::overlay::core::window_snapshot::{
  DetectedWindow, detect_window_in_snapshot_at_overlay_point,
};
use crate::overlay::render_state::SnapAnimationState;
use crate::overlay::selection::{
  DRAG_THRESHOLD_PX, HitResult, Modifiers, NudgeDirection, OverlayState, Rect, Selection,
  SelectionInteraction, distance, finalize_rect_at_least, hit_test, nudge, start_move,
  start_resize, update_move, update_resize,
};

pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_BACK: u32 = 0x08;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_MENU: u32 = 0x12;
pub const VK_LEFT: u32 = 0x25;
pub const VK_UP: u32 = 0x26;
pub const VK_RIGHT: u32 = 0x27;
pub const VK_DOWN: u32 = 0x28;
pub const VK_SPACE: u32 = 0x20;
pub const VK_ALT: u32 = VK_MENU;

pub struct SelectionControllerState {
  pub overlay_state: OverlayState,
  pub interaction: SelectionInteraction,
  pub cursor_pos: (f64, f64),
  pub modifiers: Modifiers,
  pub snap_anim: SnapAnimationState,
  pub width: i32,
  pub height: i32,
  pub vd_offset_x: i32,
  pub vd_offset_y: i32,
  pub overlay_hwnd: Option<isize>,
  pub window_snapshot: Vec<DetectedWindow>,
  /// Smallest width and height a selection may confirm with; recordings need more than screenshots.
  pub minimum_size: f64,
  /// Keep the selection on release so the editor opens, as holding Alt does.
  pub hold_on_release: bool,
  /// Set when the last gesture ended below the minimum size; the host takes and clears it.
  pub rejected_too_small: bool,
  /// Muted hint under the dimensions while dragging, teaching Alt-to-edit. Only the screenshot
  /// editor sets it, and never for Capture and Edit, which already opens the editor.
  pub edit_hint: Option<&'static str>,
}

impl SelectionControllerState {
  pub fn new(width: u32, height: u32, vd_offset_x: i32, vd_offset_y: i32) -> Self {
    let fullscreen_rect = Rect {
      x: 0.0,
      y: 0.0,
      w: width as f64,
      h: height as f64,
    };

    Self {
      overlay_state: OverlayState::new_idle(),
      interaction: SelectionInteraction::Idle {
        snapped_window: Some(fullscreen_rect),
      },
      cursor_pos: (width as f64 / 2.0, height as f64 / 2.0),
      modifiers: Modifiers::default(),
      snap_anim: SnapAnimationState::new(),
      width: width as i32,
      height: height as i32,
      vd_offset_x,
      vd_offset_y,
      overlay_hwnd: None,
      window_snapshot: Vec::new(),
      minimum_size: crate::overlay::selection::MIN_SELECTION_SIZE,
      hold_on_release: false,
      rejected_too_small: false,
      edit_hint: None,
    }
  }

  /// The edit hint, from opening until a click or release would finish the selection: snapping
  /// a window or the screen and dragging an area all accept Alt.
  pub fn visible_edit_hint(&self) -> Option<&'static str> {
    self
      .edit_hint
      .filter(|_| !self.hold_on_release)
      .filter(|_| !matches!(self.interaction, SelectionInteraction::Confirmed { .. }))
  }
}

pub enum SelectionMouseUpOutcome {
  None,
  Confirm(Selection),
}

pub enum SelectionKeyOutcome {
  None,
  Confirm(Selection),
  CancelOverlay,
}

pub fn selection_hit_for_cursor(controller: &SelectionControllerState) -> HitResult {
  if let OverlayState::OnHold { ref rect, .. } = controller.overlay_state {
    hit_test(rect, controller.cursor_pos)
  } else {
    HitResult::Outside
  }
}

pub fn should_invalidate_selection_timer(controller: &SelectionControllerState) -> bool {
  controller.snap_anim.is_animating()
    || matches!(
      controller.interaction,
      SelectionInteraction::Idle { .. } | SelectionInteraction::PendingDecision { .. }
    ) && controller.snap_anim.get_current_rect().is_some()
}

pub(crate) fn update_selection_pointer(
  controller: &mut SelectionControllerState,
  position: (f64, f64),
) {
  controller.cursor_pos = position;
  let pos = controller.cursor_pos;
  let mods = controller.modifiers;
  let ww = controller.width as f64;
  let wh = controller.height as f64;

  match controller.interaction.clone() {
    SelectionInteraction::Idle { .. } => {
      let snapped = resolve_idle_snap_rect(controller, pos).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        w: ww,
        h: wh,
      });
      controller.snap_anim.update_target(Some(snapped));
      controller.interaction = SelectionInteraction::Idle {
        snapped_window: Some(snapped),
      };
    },
    SelectionInteraction::PendingDecision {
      press_pos,
      snapped_window,
    } => {
      if distance(pos, press_pos) > DRAG_THRESHOLD_PX {
        controller.interaction = SelectionInteraction::FreeDraw {
          start: press_pos,
          current: pos,
        };
        controller.overlay_state = OverlayState::Drawing {
          start: press_pos,
          current: pos,
        };
      } else {
        controller.interaction = SelectionInteraction::PendingDecision {
          press_pos,
          snapped_window,
        };
      }
    },
    SelectionInteraction::FreeDraw { start, .. } => {
      controller.interaction = SelectionInteraction::FreeDraw {
        start,
        current: pos,
      };
      controller.overlay_state = OverlayState::Drawing {
        start,
        current: pos,
      };
    },
    SelectionInteraction::Confirmed {
      rect,
      from_snap,
      moving: Some(offset),
      resizing: None,
    } => {
      let new_rect = update_move(rect, offset, pos, ww, wh);
      controller.interaction = SelectionInteraction::Confirmed {
        rect: new_rect,
        from_snap,
        moving: Some(offset),
        resizing: None,
      };
      controller.overlay_state = OverlayState::OnHold { rect: new_rect };
    },
    SelectionInteraction::Confirmed {
      rect,
      from_snap,
      moving: None,
      resizing: Some((handle, start_rect)),
    } => {
      let new_rect = update_resize(rect, handle, start_rect, pos, mods, ww, wh);
      controller.interaction = SelectionInteraction::Confirmed {
        rect: new_rect,
        from_snap,
        moving: None,
        resizing: Some((handle, start_rect)),
      };
      controller.overlay_state = OverlayState::OnHold { rect: new_rect };
    },
    SelectionInteraction::Confirmed {
      moving: None,
      resizing: None,
      ..
    } => {},
    _ => {},
  }
}

pub(crate) fn begin_selection_gesture(controller: &mut SelectionControllerState) {
  let pos = controller.cursor_pos;

  match controller.interaction.clone() {
    SelectionInteraction::Idle { snapped_window } => {
      controller.interaction = SelectionInteraction::PendingDecision {
        press_pos: pos,
        snapped_window,
      };
    },
    SelectionInteraction::PendingDecision { .. } | SelectionInteraction::FreeDraw { .. } => {},
    SelectionInteraction::Confirmed {
      rect,
      moving: None,
      resizing: None,
      from_snap,
    } => match hit_test(&rect, pos) {
      HitResult::Outside => {
        let snapped = resolve_idle_snap_rect(controller, pos);
        controller.interaction = SelectionInteraction::PendingDecision {
          press_pos: pos,
          snapped_window: snapped,
        };
        controller.overlay_state = OverlayState::new_idle();
      },
      HitResult::Inside => {
        let offset = start_move(&rect, pos);
        controller.interaction = SelectionInteraction::Confirmed {
          rect,
          from_snap,
          moving: Some(offset),
          resizing: None,
        };
        controller.overlay_state = OverlayState::OnHold { rect };
      },
      HitResult::Handle(h) => {
        let (handle, start_rect) = start_resize(rect, h, pos);
        controller.interaction = SelectionInteraction::Confirmed {
          rect,
          from_snap,
          moving: None,
          resizing: Some((handle, start_rect)),
        };
        controller.overlay_state = OverlayState::OnHold { rect };
      },
    },
    SelectionInteraction::Confirmed { .. } => {},
  }
}

pub(crate) fn resolve_idle_snap_rect(
  controller: &mut SelectionControllerState,
  pos: (f64, f64),
) -> Option<Rect> {
  detect_window_in_snapshot_at_overlay_point(
    &controller.window_snapshot,
    pos.0 as i32,
    pos.1 as i32,
    controller.vd_offset_x,
    controller.vd_offset_y,
  )
  .and_then(|window| {
    // DWM frame bounds can extend beyond the capture desktop. Intersect rather
    // than move the rectangle: snapping must retain only the visible portion.
    let bounds = window.bounds;
    let left = bounds.x.max(0.0);
    let top = bounds.y.max(0.0);
    let right = (bounds.x + bounds.w).min(controller.width as f64);
    let bottom = (bounds.y + bounds.h).min(controller.height as f64);
    (right > left && bottom > top).then_some(Rect {
      x: left,
      y: top,
      w: right - left,
      h: bottom - top,
    })
  })
}

pub(crate) fn finish_selection_gesture(
  controller: &mut SelectionControllerState,
) -> SelectionMouseUpOutcome {
  let hold = controller.modifiers.alt || controller.hold_on_release;
  let ww = controller.width as f64;
  let wh = controller.height as f64;

  match controller.interaction.clone() {
    SelectionInteraction::PendingDecision {
      snapped_window: Some(rect),
      ..
    } => {
      if hold {
        controller.interaction = SelectionInteraction::Confirmed {
          rect,
          from_snap: true,
          moving: None,
          resizing: None,
        };
        controller.overlay_state = OverlayState::OnHold { rect };
        SelectionMouseUpOutcome::None
      } else if let Some(sel) = finalize_rect_at_least(rect, ww, wh, controller.minimum_size) {
        SelectionMouseUpOutcome::Confirm(sel)
      } else {
        controller.rejected_too_small = true;
        reset_selection_to_idle(controller);
        SelectionMouseUpOutcome::None
      }
    },
    SelectionInteraction::PendingDecision {
      snapped_window: None,
      ..
    } => {
      reset_selection_to_idle(controller);
      SelectionMouseUpOutcome::None
    },
    SelectionInteraction::FreeDraw { start, current } => {
      let rect = Rect::from_x1y1x2y2(start.0, start.1, current.0, current.1);
      if rect.w >= controller.minimum_size && rect.h >= controller.minimum_size {
        if hold {
          controller.interaction = SelectionInteraction::Confirmed {
            rect,
            from_snap: false,
            moving: None,
            resizing: None,
          };
          controller.overlay_state = OverlayState::OnHold { rect };
          SelectionMouseUpOutcome::None
        } else if let Some(sel) = finalize_rect_at_least(rect, ww, wh, controller.minimum_size) {
          SelectionMouseUpOutcome::Confirm(sel)
        } else {
          controller.rejected_too_small = true;
          reset_selection_to_idle(controller);
          SelectionMouseUpOutcome::None
        }
      } else {
        controller.rejected_too_small = true;
        reset_selection_to_idle(controller);
        SelectionMouseUpOutcome::None
      }
    },
    SelectionInteraction::Confirmed {
      rect,
      from_snap,
      moving: Some(_),
      resizing: None,
    } => {
      controller.interaction = SelectionInteraction::Confirmed {
        rect,
        from_snap,
        moving: None,
        resizing: None,
      };
      controller.overlay_state = OverlayState::OnHold { rect };
      SelectionMouseUpOutcome::None
    },
    SelectionInteraction::Confirmed {
      rect,
      from_snap,
      moving: None,
      resizing: Some(_),
    } => {
      controller.interaction = SelectionInteraction::Confirmed {
        rect,
        from_snap,
        moving: None,
        resizing: None,
      };
      controller.overlay_state = OverlayState::OnHold { rect };
      SelectionMouseUpOutcome::None
    },
    _ => SelectionMouseUpOutcome::None,
  }
}

pub(crate) fn selection_keydown(
  controller: &mut SelectionControllerState,
  vk: u32,
  mut invalidate: impl FnMut(),
) -> SelectionKeyOutcome {
  let ww = controller.width as f64;
  let wh = controller.height as f64;

  if vk == VK_ESCAPE {
    return SelectionKeyOutcome::CancelOverlay;
  }

  if vk == VK_RETURN {
    if let SelectionInteraction::Confirmed {
      rect,
      moving: None,
      resizing: None,
      ..
    } = &controller.interaction
      && let Some(sel) = finalize_rect_at_least(*rect, ww, wh, controller.minimum_size)
    {
      return SelectionKeyOutcome::Confirm(sel);
    }
    return SelectionKeyOutcome::None;
  }

  if vk == VK_BACK {
    if !matches!(controller.interaction, SelectionInteraction::Idle { .. }) {
      reset_selection_to_idle(controller);
      invalidate();
    }
    return SelectionKeyOutcome::None;
  }

  if vk == VK_SHIFT {
    controller.modifiers.shift = true;
    return SelectionKeyOutcome::None;
  }

  if vk == VK_MENU {
    controller.modifiers.alt = true;
    return SelectionKeyOutcome::None;
  }

  let dir = match vk {
    VK_UP => Some(NudgeDirection::Up),
    VK_DOWN => Some(NudgeDirection::Down),
    VK_LEFT => Some(NudgeDirection::Left),
    VK_RIGHT => Some(NudgeDirection::Right),
    _ => None,
  };

  if let Some(d) = dir
    && let SelectionInteraction::Confirmed {
      rect,
      from_snap,
      moving: None,
      resizing: None,
    } = &controller.interaction
  {
    let new_rect = nudge(*rect, d, controller.modifiers.shift, ww, wh);
    controller.interaction = SelectionInteraction::Confirmed {
      rect: new_rect,
      from_snap: *from_snap,
      moving: None,
      resizing: None,
    };
    controller.overlay_state = OverlayState::OnHold { rect: new_rect };
    invalidate();
  }

  SelectionKeyOutcome::None
}

pub fn handle_selection_keyup(controller: &mut SelectionControllerState, vk: u32) {
  if vk == VK_SHIFT {
    controller.modifiers.shift = false;
  }
  if vk == VK_MENU {
    controller.modifiers.alt = false;
  }
}

pub fn reset_selection_to_idle(controller: &mut SelectionControllerState) {
  let fullscreen = Rect {
    x: 0.0,
    y: 0.0,
    w: controller.width as f64,
    h: controller.height as f64,
  };
  controller.interaction = SelectionInteraction::Idle {
    snapped_window: Some(fullscreen),
  };
  controller.overlay_state = OverlayState::new_idle();
  controller.snap_anim.update_target(Some(fullscreen));
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Instant;

  fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect { x, y, w, h }
  }

  #[test]
  fn resolve_idle_snap_rect_uses_frozen_window_snapshot() {
    let mut controller = SelectionControllerState::new(1920, 1080, 0, 0);
    controller.window_snapshot = vec![DetectedWindow {
      hwnd: 1,
      bounds: rect(50.0, 50.0, 200.0, 200.0),
      source_app: Some("Code".to_string()),
    }];

    let snapped = resolve_idle_snap_rect(&mut controller, (100.0, 100.0))
      .expect("snapshot should contain a matching window");

    assert_eq!(snapped.x, 50.0);
    assert_eq!(snapped.y, 50.0);
    assert_eq!(snapped.w, 200.0);
    assert_eq!(snapped.h, 200.0);
  }

  #[test]
  fn resolve_idle_snap_rect_returns_none_without_match() {
    let mut controller = SelectionControllerState::new(1920, 1080, 0, 0);
    controller.window_snapshot = vec![DetectedWindow {
      hwnd: 1,
      bounds: rect(50.0, 50.0, 200.0, 200.0),
      source_app: Some("Code".to_string()),
    }];

    assert!(resolve_idle_snap_rect(&mut controller, (10.0, 10.0)).is_none());
  }
  #[test]
  fn feedback_clock_animates_snap_but_direct_manipulation_is_pointer_driven() {
    let mut controller = SelectionControllerState::new(800, 600, 0, 0);
    assert!(!should_invalidate_selection_timer(&controller));
    controller
      .snap_anim
      .update_target(Some(rect(10.0, 10.0, 90.0, 70.0)));
    controller.snap_anim.start_time = Some(Instant::now() - std::time::Duration::from_secs(1));
    assert!(!controller.snap_anim.is_animating());
    assert!(should_invalidate_selection_timer(&controller));
    controller.interaction = SelectionInteraction::FreeDraw {
      start: (10.0, 10.0),
      current: (100.0, 80.0),
    };
    assert!(!should_invalidate_selection_timer(&controller));
    controller.interaction = SelectionInteraction::Confirmed {
      rect: rect(10.0, 10.0, 90.0, 70.0),
      from_snap: false,
      moving: None,
      resizing: None,
    };
    assert!(!should_invalidate_selection_timer(&controller));
    controller.interaction = SelectionInteraction::Confirmed {
      rect: rect(10.0, 10.0, 90.0, 70.0),
      from_snap: false,
      moving: Some((1.0, 1.0)),
      resizing: None,
    };
    assert!(!should_invalidate_selection_timer(&controller));
  }
  #[test]
  fn snap_intersects_each_capture_edge_without_shifting_visible_content() {
    for (window, cursor, expected) in [
      (
        rect(-40.0, 50.0, 200.0, 100.0),
        (10.0, 60.0),
        rect(0.0, 50.0, 160.0, 100.0),
      ),
      (
        rect(700.0, 50.0, 200.0, 100.0),
        (750.0, 60.0),
        rect(700.0, 50.0, 100.0, 100.0),
      ),
      (
        rect(50.0, -40.0, 100.0, 200.0),
        (60.0, 10.0),
        rect(50.0, 0.0, 100.0, 160.0),
      ),
      (
        rect(50.0, 500.0, 100.0, 200.0),
        (60.0, 550.0),
        rect(50.0, 500.0, 100.0, 100.0),
      ),
      (
        rect(-100.0, -100.0, 1000.0, 800.0),
        (60.0, 60.0),
        rect(0.0, 0.0, 800.0, 600.0),
      ),
    ] {
      let mut controller = SelectionControllerState::new(800, 600, 0, 0);
      controller.window_snapshot = vec![DetectedWindow {
        hwnd: 1,
        bounds: window,
        source_app: None,
      }];
      let actual = resolve_idle_snap_rect(&mut controller, cursor).expect("visible window");
      assert_eq!(
        (actual.x, actual.y, actual.w, actual.h),
        (expected.x, expected.y, expected.w, expected.h)
      );
      let selection =
        crate::overlay::selection::finalize_rect(actual, 800.0, 600.0).expect("clipped selection");
      assert_eq!(
        (selection.x, selection.y, selection.width, selection.height),
        (
          expected.x as u32,
          expected.y as u32,
          expected.w as u32,
          expected.h as u32
        )
      );
    }
  }

  #[test]
  fn snap_preserves_cross_monitor_window_with_negative_desktop_origin() {
    let mut controller = SelectionControllerState::new(3840, 1080, -1920, 0);
    controller.window_snapshot = vec![DetectedWindow {
      hwnd: 1,
      bounds: rect(-100.0, 50.0, 300.0, 200.0),
      source_app: None,
    }];
    let actual = resolve_idle_snap_rect(&mut controller, (1870.0, 60.0))
      .expect("window spans monitor boundary");
    assert_eq!(
      (actual.x, actual.y, actual.w, actual.h),
      (1820.0, 50.0, 300.0, 200.0)
    );
  }
}
