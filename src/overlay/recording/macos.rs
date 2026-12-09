//! The recording border and toolbar on macOS, as the Windows recording overlay shows them. The
//! recording leaves Flinch's own windows out (the video worker's capture filter), so both sit
//! where Windows puts them: the border on the recorded area's edges, the shared toolbar
//! (`recording_bar.rs`, painted with Skia in `skia_canvas.rs`) beside the area or inside its
//! top-right corner when there is no room, a full-screen recording's included. The toolbar is
//! dragged by its grip anywhere on the display under the pointer.
//!
//! Both are panels of their own above other windows and on every Space. The toolbar is a
//! non-activating panel, so clicking it never takes the keyboard or the active look from the app
//! being recorded, as `WS_EX_NOACTIVATE` keeps the Windows toolbar. They live on the main
//! thread, where AppKit windows do, and close themselves when the recording stops.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use flinch_settings::slint;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{AllocAnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
  NSBezierPath, NSColor, NSCursor, NSEvent, NSImage, NSPanel, NSResponder, NSScreen,
  NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

use crate::overlay::panel_macos as panel;
use crate::overlay::recording_bar::{
  Click, HoverTarget, TOOLBAR_GAP, TOOLBAR_MARGIN, TimerTextStyle, ToolbarModel, paint_toolbar,
  toolbar_hover, toolbar_layout,
};
use crate::overlay::skia_canvas as canvas;
use crate::screenshot::annotations::RECT;

/// How often the toolbar follows the recorder while nothing moves.
const IDLE_TICK: Duration = Duration::from_millis(200);
/// How often it repaints while it animates.
const MOTION_TICK: Duration = Duration::from_millis(16);
/// The border's faint edges, as the Windows overlay draws them; the corner marks are solid.
const EDGE_ALPHA: f64 = 64.0 / 255.0;

thread_local! {
  /// The recording's border and toolbar while it records.
  static HUD: RefCell<Option<Hud>> = const { RefCell::new(None) };
}

/// Shows the border and toolbar for `selection` (left, top, right, bottom, in desktop pixels), or
/// for the display under the pointer when the whole display records, until the recording stops.
pub(super) async fn show(
  selection: Option<(f64, f64, f64, f64)>,
  start_time: Instant,
  controls: Arc<crate::state::RecordingControls>,
  lang: String,
  style: TimerTextStyle,
) -> Result<()> {
  crate::app::platform::on_main_thread(move |main| {
    open(main, selection, start_time, controls, lang, style)
  })
  .await?
}

/// A rectangle in the global display space's points (top-left origin, y down).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Points {
  left: f64,
  top: f64,
  right: f64,
  bottom: f64,
}

impl Points {
  /// Grown to whole points, so the border never falls inside recorded pixels' points.
  fn outward(self) -> RECT {
    RECT {
      left: self.left.floor() as i32,
      top: self.top.floor() as i32,
      right: self.right.ceil() as i32,
      bottom: self.bottom.ceil() as i32,
    }
  }
}

/// The recorded area and its display in points: desktop pixels over the desktop scale.
fn recorded(selection: Option<(f64, f64, f64, f64)>) -> Result<(Points, Points)> {
  let scale = crate::monitors::current_scale().map_err(|error| anyhow!(error))?;
  let points = |(left, top, right, bottom): (f64, f64, f64, f64)| Points {
    left: left / scale,
    top: top / scale,
    right: right / scale,
    bottom: bottom / scale,
  };
  let display_of = |x: f64, y: f64| {
    crate::monitors::list_monitors()
      .into_iter()
      .find(|monitor| monitor.contains_point(x.floor() as i32, y.floor() as i32))
      .or_else(crate::monitors::monitor_under_cursor)
      .map(|monitor| {
        points((
          f64::from(monitor.x),
          f64::from(monitor.y),
          f64::from(monitor.x) + f64::from(monitor.width),
          f64::from(monitor.y) + f64::from(monitor.height),
        ))
      })
      .ok_or_else(|| anyhow!("No display shows the recording"))
  };
  match selection {
    Some(area) => {
      let display = display_of((area.0 + area.2) / 2.0, (area.1 + area.3) / 2.0)?;
      Ok((points(area), display))
    },
    None => {
      let display = crate::monitors::monitor_under_cursor()
        .ok_or_else(|| anyhow!("No display under the pointer"))
        .map(|monitor| {
          points((
            f64::from(monitor.x),
            f64::from(monitor.y),
            f64::from(monitor.x) + f64::from(monitor.width),
            f64::from(monitor.y) + f64::from(monitor.height),
          ))
        })?;
      Ok((display, display))
    },
  }
}

fn open(
  main: MainThreadMarker,
  selection: Option<(f64, f64, f64, f64)>,
  start_time: Instant,
  controls: Arc<crate::state::RecordingControls>,
  lang: String,
  style: TimerTextStyle,
) -> Result<()> {
  if HUD.with_borrow(Option::is_some) {
    close();
  }
  let (area, display) = recorded(selection)?;
  let outline = area.outward();
  let size = (
    f64::from(outline.right - outline.left),
    f64::from(outline.bottom - outline.top),
  );

  let border_view = BorderView::new(main, size);
  let border = panel::panel(
    main,
    panel::frame(
      f64::from(outline.left),
      f64::from(outline.top),
      size.0,
      size.1,
    ),
    &border_view,
  );
  border.setIgnoresMouseEvents(true);
  border.orderFrontRegardless();

  let mut kit = canvas::Kit::new()?;
  let mut model = ToolbarModel::new(start_time, lang);
  if let Some(metrics) = model.refit(&mut kit, style)? {
    model.metrics = metrics;
  }
  let bounds = display.outward();
  let toolbar_size = (model.metrics.width, model.metrics.height);
  let position = crate::overlay::core::placement::toolbar_spot(
    (bounds.left, bounds.top, bounds.right, bounds.bottom),
    (outline.left, outline.top, outline.right, outline.bottom),
    toolbar_size,
    TOOLBAR_GAP,
    TOOLBAR_MARGIN,
  );
  let toolbar_view = ToolbarView::new(main, toolbar_size);
  let toolbar = panel::panel(
    main,
    panel::frame(
      f64::from(position.0),
      f64::from(position.1),
      f64::from(toolbar_size.0),
      f64::from(toolbar_size.1),
    ),
    &toolbar_view,
  );
  toolbar.orderFrontRegardless();

  HUD.with_borrow_mut(|hud| {
    *hud = Some(Hud {
      border,
      toolbar,
      view: toolbar_view,
      image: None,
      model,
      kit,
      position,
      drag: None,
      controls,
      timer: slint::Timer::default(),
      tick: IDLE_TICK,
      style,
    })
  });
  tick();
  Ok(())
}

/// A grip drag: the pointer's AppKit location and the toolbar's top-left when pressed.
#[derive(Clone, Copy)]
struct Drag {
  pressed: NSPoint,
  start: (i32, i32),
}

struct Hud {
  border: Retained<NSPanel>,
  toolbar: Retained<NSPanel>,
  view: Retained<ToolbarView>,
  /// The toolbar's last painting, which its view draws.
  image: Option<Retained<NSImage>>,
  model: ToolbarModel,
  kit: canvas::Kit,
  /// The toolbar's top-left in global points.
  position: (i32, i32),
  drag: Option<Drag>,
  controls: Arc<crate::state::RecordingControls>,
  timer: slint::Timer,
  tick: Duration,
  /// A video's elapsed time, or a GIF's against its length limit.
  style: TimerTextStyle,
}

impl Hud {
  /// Paints the toolbar when it looks different.
  fn paint(&mut self) -> Result<()> {
    if let Some(metrics) = self.model.refit(&mut self.kit, self.style)? {
      self.resize(metrics.width, metrics.height);
      self.model.metrics = metrics;
    }
    if !self.model.needs_paint((0, 0)) {
      return Ok(());
    }
    let metrics = self.model.metrics;
    let scale = self.toolbar.backingScaleFactor().max(1.0);
    let model = &self.model;
    let style = self.style;
    let image = panel::paint(
      &mut self.kit,
      (metrics.width, metrics.height),
      scale,
      |canvas, now| {
        let animation = model.animation(now);
        canvas
          .canvas
          .save_layer_alpha(None, u32::from(animation.opacity));
        paint_toolbar(
          canvas,
          toolbar_layout(metrics, 0, 0),
          metrics,
          model.hover,
          model.is_paused(),
          model.elapsed(now),
          style,
          &model.lang,
          model.phase,
          model.pulse_alpha(now),
          model.pressed_target(now),
          &animation,
        )?;
        canvas.canvas.restore();
        Ok(())
      },
    )?;
    self.image = Some(image);
    self.view.setNeedsDisplay(true);
    Ok(())
  }

  /// Gives the toolbar a new size, keeping its right edge where it can, as Windows does.
  fn resize(&mut self, width: i32, height: i32) {
    let old = self.model.metrics.width;
    let proposed = (self.position.0 + old - width, self.position.1);
    self.position = self.clamped(proposed, (width, height), None);
    self.toolbar.setFrame_display(
      panel::frame(
        f64::from(self.position.0),
        f64::from(self.position.1),
        f64::from(width),
        f64::from(height),
      ),
      true,
    );
  }

  /// `proposed` kept whole on the display holding `pointer` (AppKit coordinates), or the one
  /// holding the toolbar now.
  fn clamped(
    &self,
    proposed: (i32, i32),
    size: (i32, i32),
    pointer: Option<NSPoint>,
  ) -> (i32, i32) {
    let Some(main) = MainThreadMarker::new() else {
      return proposed;
    };
    let at = pointer.unwrap_or_else(|| self.toolbar.frame().origin);
    let screens = NSScreen::screens(main);
    let Some(screen) = screens
      .iter()
      .find(|screen| contains(screen.frame(), at))
      .or_else(|| screens.firstObject())
    else {
      return proposed;
    };
    let (left, top, right, bottom) = panel::points(screen.frame());
    let (left, top) = (left.round() as i32, top.round() as i32);
    let (right, bottom) = (right.round() as i32, bottom.round() as i32);
    (
      proposed.0.clamp(left, (right - size.0).max(left)),
      proposed.1.clamp(top, (bottom - size.1).max(top)),
    )
  }

  fn target_at(&self, at: (f64, f64)) -> HoverTarget {
    toolbar_hover(
      at.0.floor() as i32,
      at.1.floor() as i32,
      toolbar_layout(self.model.metrics, 0, 0),
    )
  }

  fn hover(&mut self, at: Option<(f64, f64)>) {
    if self.drag.is_some() {
      return;
    }
    let target = at.map_or(HoverTarget::None, |at| self.target_at(at));
    self.model.update_hover(target);
    cursor(target, false);
  }

  fn press(&mut self, at: (f64, f64)) {
    let target = self.target_at(at);
    if target == HoverTarget::Drag {
      self.drag = Some(Drag {
        pressed: NSEvent::mouseLocation(),
        start: self.position,
      });
      cursor(target, true);
      return;
    }
    if matches!(
      target,
      HoverTarget::Pause | HoverTarget::Stop | HoverTarget::Microphone
    ) {
      self.model.pressed = Some((target, Instant::now()));
    }
    match self.model.click(&self.controls, target) {
      Click::Stop => tracing::info!("Recording stopped from its toolbar"),
      Click::Changed | Click::Nothing => {},
    }
  }

  fn dragged(&mut self) {
    let Some(drag) = self.drag else {
      return;
    };
    let pointer = NSEvent::mouseLocation();
    // AppKit's y grows up; the toolbar's position grows down.
    let proposed = (
      drag.start.0 + (pointer.x - drag.pressed.x).round() as i32,
      drag.start.1 - (pointer.y - drag.pressed.y).round() as i32,
    );
    let size = (self.model.metrics.width, self.model.metrics.height);
    let position = self.clamped(proposed, size, Some(pointer));
    if position != self.position {
      self.position = position;
      self.toolbar.setFrame_display(
        panel::frame(
          f64::from(position.0),
          f64::from(position.1),
          f64::from(size.0),
          f64::from(size.1),
        ),
        true,
      );
    }
  }

  fn released(&mut self, at: Option<(f64, f64)>) {
    if self.drag.take().is_some() {
      let target = at.map_or(HoverTarget::None, |at| self.target_at(at));
      self.model.update_hover(target);
      cursor(target, false);
    }
  }
}

fn contains(rect: NSRect, point: NSPoint) -> bool {
  point.x >= rect.origin.x
    && point.x < rect.origin.x + rect.size.width
    && point.y >= rect.origin.y
    && point.y < rect.origin.y + rect.size.height
}

/// The open hand over the grip, closed while dragging, the arrow elsewhere.
fn cursor(target: HoverTarget, dragging: bool) {
  let cursor = if dragging {
    NSCursor::closedHandCursor()
  } else if target == HoverTarget::Drag {
    NSCursor::openHandCursor()
  } else {
    NSCursor::arrowCursor()
  };
  cursor.set();
}

/// Follows the recorder, repaints, and closes once it stops.
fn tick() {
  let stopped = HUD.with(|hud| {
    let Ok(mut hud) = hud.try_borrow_mut() else {
      return false;
    };
    let Some(hud) = hud.as_mut() else {
      return false;
    };
    if hud.controls.stop_requested() || hud.controls.pause_failed.load(Ordering::SeqCst) {
      return true;
    }
    hud.model.sync_controls(&hud.controls);
    if let Err(error) = hud.paint() {
      tracing::warn!(%error, "Cannot paint the recording toolbar");
    }
    let tick = if hud.model.motion.active()
      || hud.model.pressed_target(Instant::now()) != HoverTarget::None
    {
      MOTION_TICK
    } else {
      IDLE_TICK
    };
    if tick != hud.tick || !hud.timer.running() {
      hud.tick = tick;
      hud
        .timer
        .start(slint::TimerMode::Repeated, tick, tick_later);
    }
    false
  });
  if stopped {
    close();
  }
}

/// The timer's callback: the tick runs outside the timer's own call, which `close` stops.
fn tick_later() {
  slint::Timer::single_shot(Duration::ZERO, tick);
}

fn close() {
  let Some(hud) = HUD.with(|hud| hud.try_borrow_mut().ok().and_then(|mut hud| hud.take())) else {
    return;
  };
  hud.timer.stop();
  hud.toolbar.close();
  hud.border.close();
}

/// Runs `act` on the HUD unless it is already in use.
fn with_hud(act: impl FnOnce(&mut Hud)) {
  HUD.with(|hud| {
    if let Ok(mut hud) = hud.try_borrow_mut()
      && let Some(hud) = hud.as_mut()
    {
      act(hud);
    }
  });
}

define_class!(
  /// The recording border: faint edges with solid corner marks around the recorded area, as the
  /// Windows overlay draws them. Clicks pass through its panel.
  #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "FlinchRecordingBorder"]
  struct BorderView;

  unsafe impl NSObjectProtocol for BorderView {}

  impl BorderView {
    #[unsafe(method(isFlipped))]
    fn is_flipped(&self) -> bool {
      true
    }

    #[unsafe(method(drawRect:))]
    fn draw_rect(&self, _dirty: NSRect) {
      let bounds = self.bounds();
      let outer = RECT {
        left: 0,
        top: 0,
        right: bounds.size.width.round() as i32,
        bottom: bounds.size.height.round() as i32,
      };
      let accent = crate::overlay::palette::ACCENT;
      let color = |alpha: f64| {
        NSColor::colorWithSRGBRed_green_blue_alpha(
          f64::from(accent[0]) / 255.0,
          f64::from(accent[1]) / 255.0,
          f64::from(accent[2]) / 255.0,
          alpha,
        )
      };
      let fill = |rect: RECT| {
        NSBezierPath::fillRect(NSRect::new(
          NSPoint::new(f64::from(rect.left), f64::from(rect.top)),
          NSSize::new(
            f64::from(rect.right - rect.left),
            f64::from(rect.bottom - rect.top),
          ),
        ));
      };
      color(EDGE_ALPHA).set();
      for edge in edges(outer) {
        fill(edge);
      }
      color(1.0).set();
      for mark in crate::overlay::core::marks::selection_mark_rects(outer, false) {
        fill(mark);
      }
    }
  }
);

impl BorderView {
  fn new(main: MainThreadMarker, size: (f64, f64)) -> Retained<Self> {
    let this = Self::alloc(main).set_ivars(());
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.0, size.1));
    // SAFETY: NSView's designated initializer on a freshly allocated view.
    unsafe { msg_send![super(this), initWithFrame: frame] }
  }
}

/// A rectangle's four one-point edges.
fn edges(outer: RECT) -> [RECT; 4] {
  [
    RECT {
      bottom: outer.top + 1,
      ..outer
    },
    RECT {
      top: outer.bottom - 1,
      ..outer
    },
    RECT {
      right: outer.left + 1,
      ..outer
    },
    RECT {
      left: outer.right - 1,
      ..outer
    },
  ]
}

define_class!(
  /// The recording toolbar: draws its last painting and follows the pointer over it. It answers
  /// the first click, so a click works while another app is active.
  #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "FlinchRecordingToolbar"]
  struct ToolbarView;

  unsafe impl NSObjectProtocol for ToolbarView {}

  impl ToolbarView {
    #[unsafe(method(isFlipped))]
    fn is_flipped(&self) -> bool {
      true
    }

    #[unsafe(method(acceptsFirstMouse:))]
    fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
      true
    }

    #[unsafe(method(drawRect:))]
    fn draw_rect(&self, _dirty: NSRect) {
      let bounds = self.bounds();
      HUD.with(|hud| {
        if let Ok(hud) = hud.try_borrow()
          && let Some(image) = hud.as_ref().and_then(|hud| hud.image.as_ref())
        {
          panel::draw(image, bounds);
        }
      });
    }

    #[unsafe(method(mouseMoved:))]
    fn mouse_moved(&self, event: &NSEvent) {
      let at = self.at(event);
      with_hud(|hud| hud.hover(Some(at)));
    }

    #[unsafe(method(mouseEntered:))]
    fn mouse_entered(&self, event: &NSEvent) {
      let at = self.at(event);
      with_hud(|hud| hud.hover(Some(at)));
    }

    #[unsafe(method(mouseExited:))]
    fn mouse_exited(&self, _event: &NSEvent) {
      with_hud(|hud| hud.hover(None));
    }

    #[unsafe(method(mouseDown:))]
    fn mouse_down(&self, event: &NSEvent) {
      let at = self.at(event);
      with_hud(|hud| hud.press(at));
      tick();
    }

    #[unsafe(method(mouseDragged:))]
    fn mouse_dragged(&self, _event: &NSEvent) {
      with_hud(Hud::dragged);
    }

    #[unsafe(method(mouseUp:))]
    fn mouse_up(&self, event: &NSEvent) {
      let at = self.at(event);
      let inside = at.0 >= 0.0
        && at.1 >= 0.0
        && at.0 < self.bounds().size.width
        && at.1 < self.bounds().size.height;
      with_hud(|hud| hud.released(inside.then_some(at)));
    }
  }
);

impl ToolbarView {
  fn new(main: MainThreadMarker, size: (i32, i32)) -> Retained<Self> {
    let this = Self::alloc(main).set_ivars(());
    let frame = NSRect::new(
      NSPoint::new(0.0, 0.0),
      NSSize::new(f64::from(size.0), f64::from(size.1)),
    );
    // SAFETY: NSView's designated initializer on a freshly allocated view.
    let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
    // SAFETY: a new tracking area owned by this view, with no user info.
    let area = unsafe {
      NSTrackingArea::initWithRect_options_owner_userInfo(
        NSTrackingArea::alloc(),
        NSRect::ZERO,
        NSTrackingAreaOptions::MouseEnteredAndExited
          | NSTrackingAreaOptions::MouseMoved
          | NSTrackingAreaOptions::ActiveAlways
          | NSTrackingAreaOptions::InVisibleRect,
        Some(&**view as &AnyObject),
        None,
      )
    };
    view.addTrackingArea(&area);
    view
  }

  /// Where `event` happened in the toolbar, in points from its top-left corner.
  fn at(&self, event: &NSEvent) -> (f64, f64) {
    let point = self.convertPoint_fromView(event.locationInWindow(), None);
    (point.x, point.y)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_recorded_area_grows_to_whole_points() {
    let area = Points {
      left: 10.5,
      top: 20.25,
      right: 110.5,
      bottom: 80.75,
    };
    assert_eq!(
      area.outward(),
      RECT {
        left: 10,
        top: 20,
        right: 111,
        bottom: 81,
      }
    );
  }

  #[test]
  fn the_border_edges_are_one_point_inside_its_outline() {
    let outer = RECT {
      left: 0,
      top: 0,
      right: 100,
      bottom: 50,
    };
    let [top, bottom, left, right] = edges(outer);
    assert_eq!((top.top, top.bottom), (0, 1));
    assert_eq!((bottom.top, bottom.bottom), (49, 50));
    assert_eq!((left.left, left.right), (0, 1));
    assert_eq!((right.left, right.right), (99, 100));
  }
}
