//! The XEmbed tray icon's right-click menu: an override-redirect X window painted with Skia, in
//! the recording toolbar's colours, with the native menu's rows (`tray::entries`). Capture Delay
//! opens in place, as GNOME shows submenus, rather than in a second window.

use anyhow::{Result, anyhow};
use skia_safe::{Font, FontMgr, Paint, PaintStyle, PathBuilder, Rect, Typeface};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
  ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
  GrabMode, GrabStatus, ImageFormat, StackMode, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::app::tray::Entry;
use crate::overlay::palette;

/// Space above the first row and below the last.
const PADDING: i32 = 5;
const ROW: i32 = 28;
const SEPARATOR: i32 = 9;
/// Space left and right of the rows' contents.
const SIDE: i32 = 10;
/// The check marks' column.
const GUTTER: i32 = 20;
/// How much further in a Capture Delay choice starts.
const NESTED: i32 = 12;
/// The expander's arrow column.
const ARROW: i32 = 22;
const MIN_WIDTH: i32 = 200;
const FONT_SIZE: f32 = 13.0;
/// How often the pointer grab is tried while the panel still holds the click's grab.
const GRAB_TRIES: u32 = 20;

/// One row of the menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Row {
  /// An action; a Capture Delay choice carries whether it is the current one.
  Item {
    id: String,
    label: String,
    checked: Option<bool>,
  },
  Separator,
  /// Capture Delay, its choices listed below it while open.
  Expander {
    label: String,
    open: bool,
  },
}

/// The menu's rows for the tray entries, Capture Delay's choices listed when `expanded`.
pub(super) fn rows(entries: &[Entry], recent: &str, expanded: bool) -> Vec<Row> {
  let mut rows = Vec::new();
  for entry in entries {
    match entry {
      Entry::Item { id, label } => rows.push(Row::Item {
        id: (*id).into(),
        label: (*label).into(),
        checked: None,
      }),
      Entry::Separator => rows.push(Row::Separator),
      // As in the native menu on Linux, Recent Captures opens its window.
      Entry::Recent => rows.push(Row::Item {
        id: "recent-window".into(),
        label: recent.into(),
        checked: None,
      }),
      Entry::Delay { label, choices } => {
        rows.push(Row::Expander {
          label: (*label).into(),
          open: expanded,
        });
        if expanded {
          rows.extend(choices.iter().map(|(id, label, checked)| Row::Item {
            id: id.clone(),
            label: (*label).into(),
            checked: Some(*checked),
          }));
        }
      },
    }
  }
  rows
}

/// Each row's top edge, and the menu's size.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layout {
  tops: Vec<i32>,
  width: i32,
  height: i32,
}

fn layout(rows: &[Row], measure: impl Fn(&str) -> f32) -> Layout {
  let mut tops = Vec::with_capacity(rows.len());
  let mut top = PADDING;
  let mut widest = 0;
  for row in rows {
    tops.push(top);
    top += match row {
      Row::Separator => SEPARATOR,
      Row::Item { .. } | Row::Expander { .. } => ROW,
    };
    let content = match row {
      Row::Item {
        label,
        checked: Some(_),
        ..
      } => NESTED + measure(label).ceil() as i32,
      Row::Item { label, .. } => measure(label).ceil() as i32,
      Row::Expander { label, .. } => measure(label).ceil() as i32 + ARROW,
      Row::Separator => 0,
    };
    widest = widest.max(content);
  }
  Layout {
    tops,
    width: (SIDE + GUTTER + widest + SIDE).max(MIN_WIDTH),
    height: top + PADDING,
  }
}

/// The row a point in the menu falls on, if it is one that acts.
fn row_at(layout: &Layout, rows: &[Row], (x, y): (i32, i32)) -> Option<usize> {
  if x < 0 || x >= layout.width {
    return None;
  }
  rows
    .iter()
    .zip(&layout.tops)
    .position(|(row, &top)| !matches!(row, Row::Separator) && (top..top + ROW).contains(&y))
}

/// Where the menu goes for a click at `at`: below and right of it when it fits, above it near the
/// bottom (a panel at the foot of the screen), always inside `area` (x, y, width, height).
fn place(at: (i32, i32), size: (i32, i32), area: (i32, i32, i32, i32)) -> (i32, i32) {
  let (left, top, width, height) = area;
  let (right, bottom) = (left + width, top + height);
  let x = at.0.min(right - size.0).max(left);
  let y = if at.1 + size.1 <= bottom {
    at.1
  } else {
    at.1 - size.1
  };
  (x, y.min(bottom - size.1).max(top))
}

/// The monitor the click is on (x, y, width, height), or the whole screen.
pub(super) fn area_around(
  at: (i32, i32),
  monitors: &[crate::x11::Monitor],
  screen: (i32, i32),
) -> (i32, i32, i32, i32) {
  monitors
    .iter()
    .map(|monitor| {
      (
        monitor.position.0,
        monitor.position.1,
        monitor.size.0 as i32,
        monitor.size.1 as i32,
      )
    })
    .find(|(x, y, width, height)| {
      (*x..x + width).contains(&at.0) && (*y..y + height).contains(&at.1)
    })
    .unwrap_or((0, 0, screen.0, screen.1))
}

/// Where the menu's windows go.
pub(super) struct Target {
  pub(super) root: Window,
  pub(super) depth: u8,
  pub(super) visual: Visualid,
}

/// The left button's press on the menu, whose release acts. X11 reports the wheel as buttons too
/// (4 to 7), so every other button is ignored.
#[derive(Debug, Default)]
struct Click {
  pressed: bool,
}

impl Click {
  fn down(&mut self, button: u8, inside: bool) {
    if button == super::BUTTON_LEFT {
      self.pressed = inside;
    }
  }

  /// Whether this release ends a click that began on the menu.
  fn up(&mut self, button: u8) -> bool {
    button == super::BUTTON_LEFT && std::mem::take(&mut self.pressed)
  }
}

pub(super) struct Popup {
  window: Window,
  gc: Gcontext,
  depth: u8,
  entries: Vec<Entry>,
  recent: String,
  rows: Vec<Row>,
  layout: Layout,
  at: (i32, i32),
  area: (i32, i32, i32, i32),
  hover: Option<usize>,
  click: Click,
  font: Font,
  pixels: Vec<u8>,
}

impl Popup {
  pub(super) fn open(
    connection: &RustConnection,
    target: Target,
    entries: Vec<Entry>,
    recent: &str,
    at: (i32, i32),
    area: (i32, i32, i32, i32),
  ) -> Result<Self> {
    let typeface: Typeface = FontMgr::new()
      .new_from_data(
        skia_safe::Data::new_copy(crate::screenshot::skia_text::INTER),
        None,
      )
      .ok_or_else(|| anyhow!("Cannot load the Inter font"))?;
    let font = Font::from_typeface(typeface, FONT_SIZE);
    let rows = rows(&entries, recent, false);
    let layout = layout(&rows, |label| font.measure_str(label, None).0);
    let (x, y) = place(at, (layout.width, layout.height), area);
    let window = connection.generate_id()?;
    let [red, green, blue] = palette::SURFACE;
    connection.create_window(
      target.depth,
      window,
      target.root,
      x as i16,
      y as i16,
      layout.width as u16,
      layout.height as u16,
      0,
      WindowClass::INPUT_OUTPUT,
      target.visual,
      &CreateWindowAux::new()
        .override_redirect(1)
        .background_pixel((u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue))
        .event_mask(
          EventMask::EXPOSURE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::KEY_PRESS,
        ),
    )?;
    let gc = connection.generate_id()?;
    connection.create_gc(gc, window, &CreateGCAux::new())?;
    connection.map_window(window)?;
    connection.configure_window(
      window,
      &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;
    let popup = Self {
      window,
      gc,
      depth: target.depth,
      entries,
      recent: recent.into(),
      rows,
      layout,
      at,
      area,
      hover: None,
      click: Click::default(),
      font,
      pixels: Vec::new(),
    };
    popup.grab(connection);
    Ok(popup)
  }

  /// Takes the pointer and keyboard, so a click elsewhere or Escape closes the menu. A panel may
  /// still hold the opening click's grab for a moment.
  fn grab(&self, connection: &RustConnection) {
    let mut status = None;
    for _ in 0..GRAB_TRIES {
      let reply = connection
        .grab_pointer(
          true,
          self.window,
          EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
          GrabMode::ASYNC,
          GrabMode::ASYNC,
          x11rb::NONE,
          x11rb::NONE,
          x11rb::CURRENT_TIME,
        )
        .map_err(anyhow::Error::from)
        .and_then(|cookie| Ok(cookie.reply()?.status));
      match reply {
        Ok(GrabStatus::SUCCESS) => {
          status = None;
          break;
        },
        Ok(other) => status = Some(format!("{other:?}")),
        Err(error) => status = Some(error.to_string()),
      }
      std::thread::sleep(std::time::Duration::from_millis(15));
    }
    if let Some(status) = status {
      tracing::warn!(%status, "Cannot take the pointer for the tray menu; a click elsewhere leaves it open");
    }
    let keyboard = connection
      .grab_keyboard(
        true,
        self.window,
        x11rb::CURRENT_TIME,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
      )
      .map_err(anyhow::Error::from)
      .and_then(|cookie| Ok(cookie.reply()?.status));
    match keyboard {
      Ok(GrabStatus::SUCCESS) => {},
      Ok(other) => tracing::warn!(status = ?other, "Cannot take the keyboard for the tray menu"),
      Err(error) => tracing::warn!(%error, "Cannot take the keyboard for the tray menu"),
    }
  }

  pub(super) fn window(&self) -> Window {
    self.window
  }

  /// `button` went down at `at`, in the menu's pixels: whether that is on the menu.
  pub(super) fn press(&mut self, button: u8, at: (i32, i32)) -> bool {
    let inside = (0..self.layout.width).contains(&at.0) && (0..self.layout.height).contains(&at.1);
    self.click.down(button, inside);
    inside
  }

  /// `button` came up: the chosen action, or None. Capture Delay opens or closes in place.
  pub(super) fn release(
    &mut self,
    connection: &RustConnection,
    button: u8,
    at: (i32, i32),
  ) -> Result<Option<String>> {
    if !self.click.up(button) {
      return Ok(None);
    }
    match row_at(&self.layout, &self.rows, at).and_then(|index| self.rows.get(index)) {
      Some(Row::Item { id, .. }) => Ok(Some(id.clone())),
      Some(Row::Expander { open, .. }) => {
        let expanded = !*open;
        self.rows = rows(&self.entries, &self.recent, expanded);
        self.layout = layout(&self.rows, |label| self.font.measure_str(label, None).0);
        let (x, y) = place(self.at, (self.layout.width, self.layout.height), self.area);
        connection.configure_window(
          self.window,
          &ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(self.layout.width as u32)
            .height(self.layout.height as u32),
        )?;
        self.hover = row_at(&self.layout, &self.rows, at);
        self.paint(connection)?;
        Ok(None)
      },
      Some(Row::Separator) | None => Ok(None),
    }
  }

  pub(super) fn hover(
    &mut self,
    connection: &RustConnection,
    at: Option<(i32, i32)>,
  ) -> Result<()> {
    let hover = at.and_then(|at| row_at(&self.layout, &self.rows, at));
    if hover != self.hover {
      self.hover = hover;
      self.paint(connection)?;
    }
    Ok(())
  }

  pub(super) fn paint(&mut self, connection: &RustConnection) -> Result<()> {
    let (width, height) = (self.layout.width, self.layout.height);
    self.pixels.clear();
    self.pixels.resize(width as usize * height as usize * 4, 0);
    {
      let mut surface = skia_safe::surfaces::wrap_pixels(
        &crate::overlay::skia_canvas::image_info(width, height),
        &mut self.pixels,
        width as usize * 4,
        None,
      )
      .ok_or_else(|| anyhow!("Cannot draw into the tray menu buffer"))?;
      draw(
        surface.canvas(),
        &self.rows,
        &self.layout,
        self.hover,
        &self.font,
      );
    }
    connection.put_image(
      ImageFormat::Z_PIXMAP,
      self.window,
      self.gc,
      width as u16,
      height as u16,
      0,
      0,
      0,
      self.depth,
      &self.pixels,
    )?;
    Ok(())
  }

  pub(super) fn close(self, connection: &RustConnection) {
    let steps = [
      connection.ungrab_pointer(x11rb::CURRENT_TIME).map(drop),
      connection.ungrab_keyboard(x11rb::CURRENT_TIME).map(drop),
      connection.free_gc(self.gc).map(drop),
      connection.destroy_window(self.window).map(drop),
    ];
    for error in steps.into_iter().filter_map(Result::err) {
      tracing::warn!(%error, "Cannot take the tray menu down");
    }
    if let Err(error) = connection.flush() {
      tracing::warn!(%error, "Cannot take the tray menu down");
    }
  }
}

fn color([red, green, blue]: [u8; 3]) -> Paint {
  let mut paint = Paint::default();
  paint.set_anti_alias(true);
  paint.set_color(skia_safe::Color::from_rgb(red, green, blue));
  paint
}

fn draw(
  canvas: &skia_safe::Canvas,
  rows: &[Row],
  layout: &Layout,
  hover: Option<usize>,
  font: &Font,
) {
  let width = layout.width as f32;
  canvas.clear(skia_safe::Color::from_rgb(
    palette::SURFACE[0],
    palette::SURFACE[1],
    palette::SURFACE[2],
  ));
  let mut outline = color(palette::OUTLINE);
  outline.set_style(PaintStyle::Stroke);
  canvas.draw_rect(
    Rect::from_xywh(0.5, 0.5, width - 1.0, layout.height as f32 - 1.0),
    &outline,
  );
  let (_, metrics) = font.metrics();
  // From a row's middle to the baseline that centres capitals and lowercase alike.
  let baseline = -(metrics.ascent + metrics.descent) / 2.0;
  let mut stroke = color(palette::TEXT);
  stroke.set_style(PaintStyle::Stroke);
  stroke.set_stroke_width(1.6);
  stroke.set_stroke_cap(skia_safe::paint::Cap::Round);
  for (index, (row, &top)) in rows.iter().zip(&layout.tops).enumerate() {
    let top = top as f32;
    if let Row::Separator = row {
      let middle = top + SEPARATOR as f32 / 2.0;
      canvas.draw_line(
        (SIDE as f32, middle),
        (width - SIDE as f32, middle),
        &color(palette::SEPARATOR),
      );
      continue;
    }
    if hover == Some(index) {
      canvas.draw_round_rect(
        Rect::from_xywh(4.0, top + 1.0, width - 8.0, ROW as f32 - 2.0),
        4.0,
        4.0,
        &color(palette::HOVER),
      );
    }
    let middle = top + ROW as f32 / 2.0;
    let mut text_left = (SIDE + GUTTER) as f32;
    match row {
      Row::Item { checked, .. } => {
        if checked.is_some() {
          text_left += NESTED as f32;
        }
        if *checked == Some(true) {
          let mut check = stroke.clone();
          check.set_color(skia_safe::Color::from_rgb(
            palette::ACCENT[0],
            palette::ACCENT[1],
            palette::ACCENT[2],
          ));
          let left = (SIDE + NESTED) as f32;
          let mut path = PathBuilder::new();
          path.move_to((left, middle));
          path.line_to((left + 3.5, middle + 3.5));
          path.line_to((left + 10.0, middle - 4.0));
          canvas.draw_path(&path.detach(), &check);
        }
      },
      Row::Expander { open, .. } => {
        let mut arrow = stroke.clone();
        arrow.set_color(skia_safe::Color::from_rgb(
          palette::MUTED[0],
          palette::MUTED[1],
          palette::MUTED[2],
        ));
        let centre = width - SIDE as f32 - 6.0;
        let mut path = PathBuilder::new();
        if *open {
          path.move_to((centre - 4.0, middle - 2.0));
          path.line_to((centre, middle + 2.0));
          path.line_to((centre + 4.0, middle - 2.0));
        } else {
          path.move_to((centre - 2.0, middle - 4.0));
          path.line_to((centre + 2.0, middle));
          path.line_to((centre - 2.0, middle + 4.0));
        }
        canvas.draw_path(&path.detach(), &arrow);
      },
      Row::Separator => {},
    }
    let label = match row {
      Row::Item { label, .. } | Row::Expander { label, .. } => label.as_str(),
      Row::Separator => "",
    };
    canvas.draw_str(
      label,
      (text_left, middle + baseline),
      font,
      &color(palette::TEXT),
    );
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Scrolling over the menu chose the row under the pointer, Quit included.
  #[test]
  fn only_the_left_button_chooses_a_row() {
    let mut click = Click::default();
    // Middle, right, then the wheel up, down, left and right.
    for button in 2..=7 {
      click.down(button, true);
      assert!(!click.up(button), "button {button}");
    }
    click.down(1, true);
    // A wheel turn while the left button is held neither acts nor ends the click.
    click.down(5, true);
    assert!(!click.up(5));
    assert!(click.up(1));
    assert!(!click.up(1), "one click acts once");
    click.down(1, false);
    assert!(!click.up(1), "a press off the menu does not act");
  }

  fn entries(paused: Option<bool>) -> Vec<Entry> {
    crate::app::tray::entries(crate::i18n::tray("fr"), paused, 5)
  }

  fn ids(rows: &[Row]) -> Vec<&str> {
    rows
      .iter()
      .map(|row| match row {
        Row::Item { id, .. } => id.as_str(),
        Row::Separator => "-",
        Row::Expander { .. } => "delay",
      })
      .collect()
  }

  #[test]
  fn the_menu_lists_the_native_menus_rows_with_delay_opening_in_place() {
    let labels = crate::i18n::tray("fr");
    let closed = rows(&entries(None), labels.recent, false);
    assert_eq!(
      ids(&closed),
      [
        "screenshot",
        "last-region",
        "capture-edit",
        "copy-text",
        "pick-color",
        "record",
        "-",
        "delay",
        "recent-window",
        "-",
        "hotkeys",
        "settings",
        "quit"
      ]
    );
    let open = rows(&entries(None), labels.recent, true);
    let choices: Vec<_> = open
      .iter()
      .filter_map(|row| match row {
        Row::Item {
          id,
          checked: Some(checked),
          ..
        } => Some((id.as_str(), *checked)),
        _ => None,
      })
      .collect();
    assert_eq!(
      choices,
      [
        ("delay-0", false),
        ("delay-3", false),
        ("delay-5", true),
        ("delay-10", false)
      ]
    );
    assert_eq!(open.len(), closed.len() + 4);
    assert_eq!(
      open[7],
      Row::Expander {
        label: labels.delay.into(),
        open: true
      }
    );
    // While recording, Pause sits next to Stop, in the order the state calls for.
    let recording = rows(&entries(Some(false)), labels.recent, false);
    let recording = ids(&recording)[5..7].to_vec();
    assert_eq!(recording, ["record", "pause"]);
    let paused = rows(&entries(Some(true)), labels.recent, false);
    let paused = ids(&paused)[5..7].to_vec();
    assert_eq!(paused, ["pause", "record"]);
  }

  #[test]
  fn a_point_finds_its_row_but_never_a_separator() {
    let rows = vec![
      Row::Item {
        id: "a".into(),
        label: "A".into(),
        checked: None,
      },
      Row::Separator,
      Row::Expander {
        label: "B".into(),
        open: false,
      },
    ];
    let layout = layout(&rows, |label| label.len() as f32 * 300.0);
    assert_eq!(
      layout.tops,
      [PADDING, PADDING + ROW, PADDING + ROW + SEPARATOR]
    );
    assert_eq!(layout.height, PADDING * 2 + ROW * 2 + SEPARATOR);
    assert_eq!(
      layout.width,
      SIDE + GUTTER + 300 + ARROW + SIDE,
      "the widest row sets it"
    );
    assert_eq!(row_at(&layout, &rows, (10, PADDING)), Some(0));
    assert_eq!(row_at(&layout, &rows, (10, PADDING + ROW + 2)), None);
    assert_eq!(
      row_at(&layout, &rows, (10, PADDING + ROW + SEPARATOR)),
      Some(2)
    );
    assert_eq!(
      row_at(&layout, &rows, (10, 0)),
      None,
      "the padding is no row"
    );
    assert_eq!(row_at(&layout, &rows, (-1, PADDING)), None);
    assert_eq!(row_at(&layout, &rows, (layout.width, PADDING)), None);
    let narrow = super::layout(&rows[..1], |_| 1.0);
    assert_eq!(narrow.width, MIN_WIDTH);
  }

  #[test]
  fn the_menu_opens_above_a_click_on_a_bottom_panel_and_stays_on_its_monitor() {
    let area = (1920, 0, 1366, 768);
    assert_eq!(place((2000, 100), (200, 300), area), (2000, 100));
    // A bottom panel: above the click, its right edge kept on screen.
    assert_eq!(place((3280, 760), (200, 300), area), (3086, 460));
    // A top panel near the left edge of the second monitor.
    assert_eq!(place((1900, 5), (200, 300), area), (1920, 5));
    // Taller than the monitor: its top stays visible.
    assert_eq!(place((2000, 700), (200, 900), area), (2000, 0));
  }

  #[test]
  fn the_click_picks_its_monitor_or_the_whole_screen() {
    let monitors = [
      crate::x11::Monitor {
        name: None,
        position: (0, 0),
        size: (1920, 1080),
        primary: false,
      },
      crate::x11::Monitor {
        name: None,
        position: (1920, 0),
        size: (1366, 768),
        primary: false,
      },
    ];
    assert_eq!(
      area_around((2000, 700), &monitors, (3286, 1080)),
      (1920, 0, 1366, 768)
    );
    assert_eq!(
      area_around((10, 10), &monitors, (3286, 1080)),
      (0, 0, 1920, 1080)
    );
    assert_eq!(
      area_around((2000, 900), &monitors, (3286, 1080)),
      (0, 0, 3286, 1080)
    );
  }
}
