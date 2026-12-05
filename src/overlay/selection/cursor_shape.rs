//! Which pointer shape a selection overlay shows. Platform-free: each overlay maps the shape to
//! its own cursor (Win32 cursor ids on Windows, Slint cursors on Linux).

use super::state::{Handle as ResizeHandle, HitResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
  Crosshair,
  Move,
  ResizeNwse,
  ResizeNesw,
  ResizeNs,
  ResizeWe,
}

/// `is_idle` is true while no selection has been confirmed yet.
pub fn cursor_shape_for_hit(hit: HitResult, is_idle: bool) -> CursorShape {
  if is_idle {
    CursorShape::Crosshair
  } else {
    match hit {
      // A press outside a confirmed selection starts a new one.
      HitResult::Outside => CursorShape::Crosshair,
      HitResult::Inside => CursorShape::Move,
      HitResult::Handle(h) => match h {
        ResizeHandle::NW | ResizeHandle::SE => CursorShape::ResizeNwse,
        ResizeHandle::NE | ResizeHandle::SW => CursorShape::ResizeNesw,
        ResizeHandle::N | ResizeHandle::S => CursorShape::ResizeNs,
        ResizeHandle::W | ResizeHandle::E => CursorShape::ResizeWe,
      },
    }
  }
}
