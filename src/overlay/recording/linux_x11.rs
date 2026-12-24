//! The recording border and toolbar in an X11 session, which has no layer shell: unmanaged
//! (override-redirect) windows above the others, cut to shape with the X Shape extension, since
//! X11 without a compositor shows no transparency. The border is the accent colour cut to its
//! edges and corner marks, and lets the pointer through; the toolbar is painted with Skia
//! (`recording_bar.rs`), shown opaque and cut to its rounded shape. Both sit outside the recorded
//! area, as on Wayland, so the X11 recording (which reads the screen as shown) never includes
//! them. Placement, the border's marks and the grip's drag are the Wayland HUD's (`super`); only here
//! may the area cross monitors, since only X11 records several at once.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
  ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
  Cursor, EventMask, Gcontext, Rectangle, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::{
  FillsOutput, IDLE_TICK, MOTION_TICK, Placement, border_bounds, drag_target, overlaps, placement,
};
use crate::monitors::MonitorInfo;
use crate::overlay::recording_bar::{
  Click, HoverTarget, TOOLBAR_GAP, TimerTextStyle, ToolbarModel, paint_toolbar, toolbar_hover,
  toolbar_layout,
};
use crate::overlay::skia_canvas as canvas;
use crate::overlay::x11_window;
use crate::screenshot::annotations::RECT;

/// The primary button, as X11 numbers it.
const BUTTON_LEFT: u8 = 1;
/// The cursor font's arrow, open hand and moving hand (`X11/cursorfont.h`).
const GLYPH_ARROW: u16 = 68;
const GLYPH_HAND: u16 = 60;
const GLYPH_MOVE: u16 = 52;

/// The border's edges and corner marks inside `shown`, relative to it.
fn border_rects(outer: RECT, shown: RECT) -> Vec<Rectangle> {
  let edges = [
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
  ];
  edges
    .into_iter()
    .chain(crate::overlay::core::marks::selection_mark_rects(
      outer, false,
    ))
    .filter_map(|rect| {
      let left = rect.left.max(shown.left);
      let top = rect.top.max(shown.top);
      let right = rect.right.min(shown.right);
      let bottom = rect.bottom.min(shown.bottom);
      (right > left && bottom > top).then(|| Rectangle {
        x: (left - shown.left) as i16,
        y: (top - shown.top) as i16,
        width: (right - left) as u16,
        height: (bottom - top) as u16,
      })
    })
    .collect()
}

/// The accent colour as a TrueColor pixel.
fn accent_pixel() -> u32 {
  let [red, green, blue] = crate::overlay::palette::ACCENT;
  (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue)
}

/// Part of the X screen: its top-left and size.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Extent {
  origin: (i32, i32),
  size: (i32, i32),
}

impl Extent {
  /// `rect`, on the X screen, relative to this part.
  fn relative(&self, rect: RECT) -> RECT {
    RECT {
      left: rect.left - self.origin.0,
      top: rect.top - self.origin.1,
      right: rect.right - self.origin.0,
      bottom: rect.bottom - self.origin.1,
    }
  }
}

/// Where the border goes, and the monitors the toolbar may go on, the preferred one first. An area
/// on one monitor stays on it; an area across several is bordered over their bounding box, with
/// the toolbar whole on one of them, the one under the area's middle if it has room.
fn arrange(
  selection: (f64, f64, f64, f64),
  monitors: &[(Option<String>, MonitorInfo)],
) -> Result<(Placement, Vec<Extent>)> {
  let area = RECT {
    left: selection.0.floor() as i32,
    top: selection.1.floor() as i32,
    right: selection.2.ceil() as i32,
    bottom: selection.3.ceil() as i32,
  };
  let bounds = |monitor: &MonitorInfo| RECT {
    left: monitor.x,
    top: monitor.y,
    right: monitor.x + monitor.width as i32,
    bottom: monitor.y + monitor.height as i32,
  };
  let mut touched: Vec<RECT> = monitors
    .iter()
    .map(|(_, monitor)| bounds(monitor))
    .filter(|monitor| overlaps(*monitor, area))
    .collect();
  let extent = |rect: &RECT| Extent {
    origin: (rect.left, rect.top),
    size: (rect.right - rect.left, rect.bottom - rect.top),
  };
  let Some(whole) = touched
    .iter()
    .copied()
    .reduce(|a, b| RECT {
      left: a.left.min(b.left),
      top: a.top.min(b.top),
      right: a.right.max(b.right),
      bottom: a.bottom.max(b.bottom),
    })
    .filter(|_| touched.len() > 1)
  else {
    let placed = placement(selection, monitors)?;
    let on = Extent {
      origin: placed.origin,
      size: placed.size,
    };
    return Ok((placed, vec![on]));
  };
  let middle = (
    (area.left + area.right).div_euclid(2),
    (area.top + area.bottom).div_euclid(2),
  );
  touched.sort_by_key(|monitor| {
    !(monitor.left <= middle.0
      && middle.0 < monitor.right
      && monitor.top <= middle.1
      && middle.1 < monitor.bottom)
  });
  let screen = extent(&whole);
  let placed = Placement {
    output: String::new(),
    size: screen.size,
    region: screen.relative(area),
    origin: screen.origin,
  };
  Ok((placed, touched.iter().map(extent).collect()))
}

/// The first of `screens` with room for a toolbar of `size` off `avoid` (on the X screen), and
/// its place there.
fn toolbar_place(
  screens: &[Extent],
  avoid: RECT,
  size: (i32, i32),
) -> Option<(Extent, (i32, i32))> {
  screens.iter().find_map(|screen| {
    let mut avoid = screen.relative(avoid);
    if screens.len() > 1 {
      // Beside the part of the area this monitor shows.
      avoid.left = avoid.left.max(0);
      avoid.top = avoid.top.max(0);
      avoid.right = avoid.right.min(screen.size.0);
      avoid.bottom = avoid.bottom.min(screen.size.1);
    }
    crate::overlay::core::placement::toolbar_spot_outside(
      (0, 0, screen.size.0, screen.size.1),
      (avoid.left, avoid.top, avoid.right, avoid.bottom),
      size,
      TOOLBAR_GAP,
    )
    .map(|position| (*screen, position))
  })
}

/// A grip drag, in the output's pixels.
#[derive(Clone, Copy)]
struct Drag {
  pressed: (i32, i32),
  start: (i32, i32),
}

pub(super) struct Hud {
  connection: RustConnection,
  depth: u8,
  /// The top-left on the X screen of the output the toolbar is on; positions below are relative to
  /// it.
  origin: (i32, i32),
  output_size: (i32, i32),
  avoid: RECT,
  border: Window,
  toolbar: Option<Window>,
  gc: Gcontext,
  /// The toolbar's top-left on the output.
  position: (i32, i32),
  /// The size the toolbar's shape was cut for.
  shaped: (i32, i32),
  cursors: [Cursor; 3],
  model: ToolbarModel,
  kit: canvas::Kit,
  hover_at: Option<(i32, i32)>,
  drag: Option<Drag>,
  controls: Arc<crate::state::RecordingControls>,
  style: TimerTextStyle,
  /// The toolbar's pixels as painted, BGRA.
  pixels: Vec<u8>,
}

impl Hud {
  pub(super) fn open(
    selection: (f64, f64, f64, f64),
    start_time: Instant,
    controls: Arc<crate::state::RecordingControls>,
    lang: String,
    style: TimerTextStyle,
  ) -> Result<Self> {
    let (connection, number) = x11rb::connect(None).context("Cannot connect to the X display")?;
    x11_window::require_shapes(&connection)?;
    let screen = connection
      .setup()
      .roots
      .get(number)
      .ok_or_else(|| anyhow!("The X display has no screen {number}"))?;
    let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
    let monitors = crate::monitors::named_monitors().map_err(|error| anyhow!(error))?;
    let (placement, screens) = arrange(selection, &monitors)?;
    let (outer, shown) = border_bounds(placement.region, placement.size).ok_or(FillsOutput)?;

    let cursors = x11_window::font_cursors(&connection, [GLYPH_ARROW, GLYPH_HAND, GLYPH_MOVE])?;

    let border = connection.generate_id()?;
    let width = (shown.right - shown.left) as u16;
    let height = (shown.bottom - shown.top) as u16;
    connection.create_window(
      depth,
      border,
      root,
      (placement.origin.0 + shown.left) as i16,
      (placement.origin.1 + shown.top) as i16,
      width,
      height,
      0,
      WindowClass::INPUT_OUTPUT,
      visual,
      &CreateWindowAux::new()
        .override_redirect(1)
        .background_pixel(accent_pixel()),
    )?;
    connection
      .shape_rectangles(
        shape::SO::SET,
        shape::SK::BOUNDING,
        x11rb::protocol::xproto::ClipOrdering::UNSORTED,
        border,
        0,
        0,
        &border_rects(outer, shown),
      )?
      .check()
      .context("Cannot shape the recording border")?;
    // The pointer goes through the border to what is under it.
    connection
      .shape_rectangles(
        shape::SO::SET,
        shape::SK::INPUT,
        x11rb::protocol::xproto::ClipOrdering::UNSORTED,
        border,
        0,
        0,
        &[],
      )?
      .check()
      .context("Cannot let the pointer through the recording border")?;
    connection.map_window(border)?;

    let gc = connection.generate_id()?;
    connection.create_gc(gc, root, &CreateGCAux::new())?;
    let mut kit = canvas::Kit::new()?;
    let mut model = ToolbarModel::new(start_time, lang);
    if let Some(metrics) = model.refit(&mut kit, style)? {
      model.metrics = metrics;
    }
    let bordered = RECT {
      left: placement.origin.0 + outer.left,
      top: placement.origin.1 + outer.top,
      right: placement.origin.0 + outer.right,
      bottom: placement.origin.1 + outer.bottom,
    };
    let size = (model.metrics.width, model.metrics.height);
    let place = toolbar_place(&screens, bordered, size);
    let on = place.map_or(
      Extent {
        origin: placement.origin,
        size: placement.size,
      },
      |(screen, _)| screen,
    );
    let mut hud = Self {
      connection,
      depth,
      origin: on.origin,
      output_size: on.size,
      avoid: on.relative(bordered),
      border,
      toolbar: None,
      gc,
      position: (0, 0),
      shaped: (0, 0),
      cursors,
      model,
      kit,
      hover_at: None,
      drag: None,
      controls,
      style,
      pixels: Vec::new(),
    };
    match place {
      Some((_, position)) => {
        let toolbar = hud.connection.generate_id()?;
        hud.connection.create_window(
          depth,
          toolbar,
          root,
          (hud.origin.0 + position.0) as i16,
          (hud.origin.1 + position.1) as i16,
          size.0 as u16,
          size.1 as u16,
          0,
          WindowClass::INPUT_OUTPUT,
          visual,
          &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0)
            .cursor(hud.cursors[0])
            .event_mask(
              EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW,
            ),
        )?;
        hud.toolbar = Some(toolbar);
        hud.position = position;
        hud.paint_toolbar(true)?;
        hud.connection.map_window(toolbar)?;
      },
      None => tracing::info!("No room beside the recorded area for the recording toolbar"),
    }
    hud
      .connection
      .flush()
      .context("Cannot show the recording border")?;
    Ok(hud)
  }

  /// Paints the toolbar when it looks different (or `force`), cutting its shape when its size
  /// changed.
  fn paint_toolbar(&mut self, force: bool) -> Result<()> {
    if let Some(metrics) = self.model.refit(&mut self.kit, self.style)? {
      self.resize_toolbar(metrics.width, metrics.height)?;
      self.model.metrics = metrics;
    }
    let Some(toolbar) = self.toolbar else {
      return Ok(());
    };
    if !force && !self.model.needs_paint((0, 0)) {
      return Ok(());
    }
    let metrics = self.model.metrics;
    let size = (metrics.width, metrics.height);
    if self.shaped != size {
      // The shape comes from the toolbar at full opacity, before any fade.
      self.draw(size, false)?;
      x11_window::cut_to_shape(&self.connection, toolbar, &self.pixels, size)?;
      self.shaped = size;
    }
    self.draw(size, true)?;
    x11_window::show_pixels(
      &self.connection,
      toolbar,
      self.gc,
      self.depth,
      &self.pixels,
      size,
    )?;
    Ok(())
  }

  /// Draws the toolbar into `pixels`, fading it in when `animated`.
  fn draw(&mut self, size: (i32, i32), animated: bool) -> Result<()> {
    let metrics = self.model.metrics;
    self.pixels.clear();
    self.pixels.resize(size.0 as usize * size.1 as usize * 4, 0);
    let mut surface = skia_safe::surfaces::wrap_pixels(
      &canvas::image_info(size.0, size.1),
      &mut self.pixels,
      size.0 as usize * 4,
      None,
    )
    .ok_or_else(|| anyhow!("Cannot draw into the toolbar buffer"))?;
    let painter = surface.canvas();
    painter.clear(skia_safe::Color::TRANSPARENT);
    let now = Instant::now();
    let animation = self.model.animation(now);
    if animated {
      painter.save_layer_alpha(None, u32::from(animation.opacity));
    }
    paint_toolbar(
      &mut canvas::SkiaCanvas {
        canvas: painter,
        kit: &mut self.kit,
      },
      toolbar_layout(metrics, 0, 0),
      metrics,
      self.model.hover,
      self.model.is_paused(),
      self.model.elapsed(now),
      self.style,
      &self.model.lang,
      self.model.phase,
      self.model.pulse_alpha(now),
      self.model.pressed_target(now),
      &animation,
    )?;
    if animated {
      painter.restore();
    }
    Ok(())
  }

  /// Gives the toolbar a new size, keeping its right edge where it can, as Windows does.
  fn resize_toolbar(&mut self, width: i32, height: i32) -> Result<()> {
    let Some(toolbar) = self.toolbar else {
      return Ok(());
    };
    let old = self.model.metrics.width;
    let proposed = (self.position.0 + old - width, self.position.1);
    self.position = drag_target(proposed, (width, height), self.output_size, self.avoid)
      .or_else(|| {
        crate::overlay::core::placement::toolbar_spot_outside(
          (0, 0, self.output_size.0, self.output_size.1),
          (
            self.avoid.left,
            self.avoid.top,
            self.avoid.right,
            self.avoid.bottom,
          ),
          (width, height),
          TOOLBAR_GAP,
        )
      })
      .unwrap_or(self.position);
    self.connection.configure_window(
      toolbar,
      &ConfigureWindowAux::new()
        .x(self.origin.0 + self.position.0)
        .y(self.origin.1 + self.position.1)
        .width(width as u32)
        .height(height as u32),
    )?;
    Ok(())
  }

  fn target_at(&self, at: (i32, i32)) -> HoverTarget {
    toolbar_hover(at.0, at.1, toolbar_layout(self.model.metrics, 0, 0))
  }

  fn hover(&mut self, at: (i32, i32)) -> Result<()> {
    self.hover_at = Some(at);
    let target = self.target_at(at);
    self.model.update_hover(target);
    self.set_cursor()
  }

  /// A press on the toolbar at `at` (its pixels), with the pointer at `root` on the screen.
  fn press(&mut self, at: (i32, i32), root: (i32, i32)) -> Result<()> {
    self.hover_at = Some(at);
    let target = self.target_at(at);
    if target == HoverTarget::Drag {
      self.drag = Some(Drag {
        pressed: root,
        start: self.position,
      });
      return self.set_cursor();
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
    Ok(())
  }

  /// Moves the toolbar with the pointer, now at `root` on the screen.
  fn drag_to(&mut self, drag: Drag, root: (i32, i32)) -> Result<()> {
    let (Some(toolbar), size) = (
      self.toolbar,
      (self.model.metrics.width, self.model.metrics.height),
    ) else {
      return Ok(());
    };
    let proposed = (
      drag.start.0 + root.0 - drag.pressed.0,
      drag.start.1 + root.1 - drag.pressed.1,
    );
    if let Some(position) = drag_target(proposed, size, self.output_size, self.avoid)
      && position != self.position
    {
      self.position = position;
      self.connection.configure_window(
        toolbar,
        &ConfigureWindowAux::new()
          .x(self.origin.0 + position.0)
          .y(self.origin.1 + position.1),
      )?;
    }
    Ok(())
  }

  /// The arrow, or the hand over the grip, the moving hand while dragging.
  fn set_cursor(&self) -> Result<()> {
    let Some(toolbar) = self.toolbar else {
      return Ok(());
    };
    let cursor = if self.drag.is_some() {
      self.cursors[2]
    } else if self.model.hover == HoverTarget::Drag {
      self.cursors[1]
    } else {
      self.cursors[0]
    };
    self
      .connection
      .change_window_attributes(toolbar, &ChangeWindowAttributesAux::new().cursor(cursor))?;
    Ok(())
  }

  fn handle(&mut self, event: Event) -> Result<()> {
    match event {
      Event::Expose(_) => self.paint_toolbar(true)?,
      Event::Error(error) => {
        tracing::warn!(?error, "The X display refused a recording border request")
      },
      Event::MotionNotify(motion) => {
        let root = (i32::from(motion.root_x), i32::from(motion.root_y));
        match self.drag {
          Some(drag) => self.drag_to(drag, root)?,
          None => self.hover((i32::from(motion.event_x), i32::from(motion.event_y)))?,
        }
      },
      Event::LeaveNotify(_) => {
        self.hover_at = None;
        if self.drag.is_none() {
          self.model.update_hover(HoverTarget::None);
        }
      },
      Event::ButtonPress(press) if press.detail == BUTTON_LEFT => self.press(
        (i32::from(press.event_x), i32::from(press.event_y)),
        (i32::from(press.root_x), i32::from(press.root_y)),
      )?,
      Event::ButtonRelease(release) if release.detail == BUTTON_LEFT => {
        if let Some(drag) = self.drag.take() {
          self.drag_to(drag, (i32::from(release.root_x), i32::from(release.root_y)))?;
          self.set_cursor()?;
        }
      },
      _ => {},
    }
    Ok(())
  }

  /// Keeps the border and toolbar above windows raised since.
  fn raise(&self) -> Result<()> {
    let above = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
    self.connection.configure_window(self.border, &above)?;
    if let Some(toolbar) = self.toolbar {
      self.connection.configure_window(toolbar, &above)?;
    }
    Ok(())
  }

  /// Waits up to `timeout` for the X display, then handles what arrived.
  fn wait(&mut self, timeout: Duration) -> Result<()> {
    x11_window::wait(&self.connection, timeout)?;
    // Events read while waiting for a reply are queued too, so the queue is drained either way.
    while let Some(event) = self.connection.poll_for_event()? {
      self.handle(event)?;
    }
    Ok(())
  }

  /// Follows the recording until it stops, then takes the windows down.
  pub(super) fn run(mut self) {
    let mut raised = Instant::now();
    loop {
      let controls = &self.controls;
      if controls.stop_requested() || controls.pause_failed.load(Ordering::SeqCst) {
        break;
      }
      self.model.sync_controls(&self.controls);
      if let Err(error) = self.paint_toolbar(false) {
        tracing::warn!(error = %format!("{error:#}"), "Cannot paint the recording toolbar");
      }
      if raised.elapsed() >= IDLE_TICK {
        raised = Instant::now();
        if let Err(error) = self.raise() {
          tracing::warn!(error = %format!("{error:#}"), "Cannot keep the recording border on top");
        }
      }
      let tick = if self.model.motion.active()
        || self.model.pressed_target(Instant::now()) != HoverTarget::None
      {
        MOTION_TICK
      } else {
        IDLE_TICK
      };
      if let Err(error) = self.wait(tick) {
        tracing::warn!(error = %format!("{error:#}"), "Recording border lost the X display");
        break;
      }
    }
    let windows = self.toolbar.into_iter().chain([self.border]);
    for window in windows {
      if let Err(error) = self.connection.destroy_window(window) {
        tracing::debug!(%error, "Cannot take the recording border down cleanly");
      }
    }
    for cursor in self.cursors {
      let _ = self.connection.free_cursor(cursor);
    }
    let _ = self.connection.free_gc(self.gc);
    if let Err(error) = self.connection.flush() {
      tracing::debug!(%error, "Cannot take the recording border down cleanly");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_border_is_its_edges_and_marks_inside_what_shows() {
    let outer = RECT {
      left: -4,
      top: 10,
      right: 100,
      bottom: 80,
    };
    let shown = RECT { left: 0, ..outer };
    let rects = border_rects(outer, shown);
    assert!(!rects.is_empty());
    // Everything is inside the shown part, relative to it; the left edge is off screen.
    for rect in &rects {
      assert!(rect.x >= 0 && rect.y >= 0);
      assert!(i32::from(rect.x) + i32::from(rect.width) <= 100);
      assert!(i32::from(rect.y) + i32::from(rect.height) <= 70);
    }
    assert!(rects.iter().any(|r| (r.y, r.height) == (0, 1)), "top edge");
    assert!(
      rects
        .iter()
        .any(|r| (i32::from(r.x) + i32::from(r.width), r.width) == (100, 1)),
      "right edge"
    );
  }

  fn monitor(name: &str, x: i32, y: i32, width: u32, height: u32) -> (Option<String>, MonitorInfo) {
    (
      Some(name.to_owned()),
      MonitorInfo {
        id: name.to_owned(),
        name: name.to_owned(),
        x,
        y,
        width,
        height,
        is_primary: x == 0,
        dpi_scale: 1.0,
        logical_x: x,
        logical_y: y,
        logical_width: width,
        logical_height: height,
      },
    )
  }

  #[test]
  fn an_area_across_monitors_is_bordered_whole_with_its_toolbar_on_one() {
    let monitors = [
      monitor("left", 0, 0, 1366, 768),
      monitor("right", 1366, 0, 1920, 1080),
    ];
    let (left, right) = (
      Extent {
        origin: (0, 0),
        size: (1366, 768),
      },
      Extent {
        origin: (1366, 0),
        size: (1920, 1080),
      },
    );
    let (placed, screens) = arrange((1000.0, 100.0, 1800.0, 500.0), &monitors).unwrap();
    assert_eq!((placed.origin, placed.size), ((0, 0), (3286, 1080)));
    let region = placed.region;
    assert_eq!(
      (region.left, region.top, region.right, region.bottom),
      (1000, 100, 1800, 500)
    );
    assert_eq!(
      screens,
      [right, left],
      "the middle (1400) is on the right one"
    );
    let (outer, _) = border_bounds(placed.region, placed.size).unwrap();
    let (on, position) = toolbar_place(&screens, outer, (300, 46)).unwrap();
    assert_eq!(on, right);
    assert_eq!(
      position,
      (outer.right - 300 - 1366, outer.bottom + TOOLBAR_GAP)
    );

    // Covering all of the right monitor leaves room only on the left one, beside the area.
    let tall = RECT {
      left: 500,
      top: 0,
      right: 3286,
      bottom: 1080,
    };
    let place = toolbar_place(&screens, tall, (300, 46)).unwrap();
    assert_eq!(place, (left, (500 - TOOLBAR_GAP - 300, 768 - 46)));
  }

  #[test]
  fn an_area_on_one_monitor_keeps_to_it() {
    let monitors = [
      monitor("left", 0, 0, 1366, 768),
      monitor("right", 1366, 0, 1920, 1080),
    ];
    let selection = (1366.0, 100.0, 1800.0, 500.0);
    let (placed, screens) = arrange(selection, &monitors).unwrap();
    assert_eq!(placed, placement(selection, &monitors).unwrap());
    assert_eq!((placed.output.as_str(), screens.len()), ("right", 1));
    // Every monitor whole leaves the border no room.
    let (all, _) = arrange((0.0, 0.0, 3286.0, 1080.0), &monitors).unwrap();
    assert!(border_bounds(all.region, all.size).is_none());
    assert!(arrange((-90.0, 0.0, -10.0, 50.0), &monitors).is_err());
  }

  #[test]
  fn the_accent_is_a_true_colour_pixel() {
    assert_eq!(accent_pixel(), 0x00ef_4444);
  }
}
