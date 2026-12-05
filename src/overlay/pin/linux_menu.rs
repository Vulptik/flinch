//! A pin's menu on Linux: the Windows pin menu's commands and shortcut hints, laid out in logical
//! pixels and painted with Skia into the menu's own popup surface (`xdg_popup`, opened by
//! `linux.rs`), in the settings windows' dark colors.

use anyhow::Result;

use crate::overlay::palette;
use crate::overlay::recording_bar::{MeasureText, ToolbarCanvas};
use crate::overlay::skia_canvas::SkiaCanvas;
use crate::overlay::text_style::TextStyle;
use crate::screenshot::annotations::RECT;

/// What a menu row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Command {
  Copy,
  Save,
  OriginalSize,
  Close,
  CloseAll,
}

/// The rows, as the Windows menu lists them; `None` is a separator. Click-Through is Windows
/// only: Wayland lets no window pass clicks on and take them back while Ctrl is held.
const ROWS: [Option<(Command, &str, Option<&str>)>; 6] = [
  Some((Command::Copy, "pin_copy", Some("pin_copy_shortcut"))),
  Some((Command::Save, "pin_save", None)),
  Some((Command::OriginalSize, "pin_original_size", None)),
  None,
  Some((Command::Close, "pin_close", Some("pin_close_shortcut"))),
  Some((Command::CloseAll, "pin_close_all", None)),
];

const TEXT: TextStyle = TextStyle {
  size: 13.0,
  semibold: false,
  leading: true,
};
/// Around the rows, inside the border.
const PAD: i32 = 4;
const ROW_HEIGHT: i32 = 30;
const SEPARATOR_HEIGHT: i32 = 9;
/// Text inset from a row's sides.
const INSET: i32 = 12;
/// Between a label and its shortcut.
const SHORTCUT_GAP: i32 = 32;
const MIN_WIDTH: i32 = 180;
const RADIUS: f32 = 8.0;
const ROW_RADIUS: f32 = 5.0;

/// One laid-out row: a command with its label and shortcut, or a separator, and its top.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Row {
  pub(super) item: Option<(Command, String, Option<String>)>,
  top: i32,
  height: i32,
}

/// The menu in logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Layout {
  pub(super) width: i32,
  pub(super) height: i32,
  pub(super) rows: Vec<Row>,
}

/// Lays the menu out in `lang`, measuring its text with `measure`.
pub(super) fn layout(lang: &str, measure: &mut impl MeasureText) -> Result<Layout> {
  let text = |key: &str| crate::i18n::native_settings(lang, key).map_err(anyhow::Error::msg);
  let mut rows = Vec::with_capacity(ROWS.len());
  let mut top = PAD;
  let mut widest = 0.0f32;
  for row in ROWS {
    let item = match row {
      Some((command, label, shortcut)) => {
        let label = text(label)?;
        let shortcut = shortcut.map(text).transpose()?;
        let mut width = measure.measure_text(&label, TEXT)?;
        if let Some(shortcut) = &shortcut {
          width += SHORTCUT_GAP as f32 + measure.measure_text(shortcut, TEXT)?;
        }
        widest = widest.max(width);
        Some((command, label, shortcut))
      },
      None => None,
    };
    let height = if item.is_some() {
      ROW_HEIGHT
    } else {
      SEPARATOR_HEIGHT
    };
    rows.push(Row { item, top, height });
    top += height;
  }
  Ok(Layout {
    width: (widest.ceil() as i32 + 2 * (PAD + INSET)).max(MIN_WIDTH),
    height: top + PAD,
    rows,
  })
}

impl Layout {
  /// The command row under logical point `at`, by index.
  pub(super) fn row_at(&self, at: (f64, f64)) -> Option<usize> {
    if at.0 < f64::from(PAD) || at.0 >= f64::from(self.width - PAD) {
      return None;
    }
    self.rows.iter().position(|row| {
      row.item.is_some() && at.1 >= f64::from(row.top) && at.1 < f64::from(row.top + row.height)
    })
  }

  /// The next command row from `from` in `direction` (1 down, -1 up), wrapping as menus do.
  pub(super) fn step(&self, from: Option<usize>, direction: i32) -> Option<usize> {
    let count = self.rows.len() as i32;
    let start = match from {
      Some(index) => index as i32,
      None if direction > 0 => -1,
      None => count,
    };
    (1..=count)
      .map(|offset| (start + direction * offset).rem_euclid(count) as usize)
      .find(|index| self.rows[*index].item.is_some())
  }

  pub(super) fn command(&self, index: usize) -> Option<Command> {
    self
      .rows
      .get(index)
      .and_then(|row| row.item.as_ref())
      .map(|(command, ..)| *command)
  }

  /// Paints the menu, `hovered` highlighted, at the canvas's logical scale.
  pub(super) fn paint(&self, canvas: &mut SkiaCanvas<'_>, hovered: Option<usize>) -> Result<()> {
    let bounds = RECT {
      left: 0,
      top: 0,
      right: self.width,
      bottom: self.height,
    };
    canvas.rounded(bounds, RADIUS, palette::OUTLINE, 255)?;
    canvas.rounded(
      RECT {
        left: 1,
        top: 1,
        right: self.width - 1,
        bottom: self.height - 1,
      },
      RADIUS - 1.0,
      palette::SURFACE,
      255,
    )?;
    for (index, row) in self.rows.iter().enumerate() {
      let Some((_, label, shortcut)) = &row.item else {
        let middle = row.top + row.height / 2;
        canvas.fill(
          RECT {
            left: PAD + INSET / 2,
            top: middle,
            right: self.width - PAD - INSET / 2,
            bottom: middle + 1,
          },
          palette::SEPARATOR,
        )?;
        continue;
      };
      let area = RECT {
        left: PAD,
        top: row.top,
        right: self.width - PAD,
        bottom: row.top + row.height,
      };
      if hovered == Some(index) {
        canvas.rounded(area, ROW_RADIUS, palette::HOVER, 255)?;
      }
      let text = RECT {
        left: area.left + INSET,
        right: area.right - INSET,
        ..area
      };
      canvas.text(text, label, TEXT, palette::TEXT)?;
      if let Some(shortcut) = shortcut {
        let width = canvas.measure_text(shortcut, TEXT)?.ceil() as i32;
        canvas.text(
          RECT {
            left: text.right - width,
            ..text
          },
          shortcut,
          TEXT,
          palette::SECONDARY_TEXT,
        )?;
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Every character 7 pixels wide.
  struct Fixed;
  impl MeasureText for Fixed {
    fn measure_text(&mut self, label: &str, _: TextStyle) -> Result<f32> {
      Ok(label.chars().count() as f32 * 7.0)
    }
  }

  #[test]
  fn the_menu_lists_the_windows_commands_with_their_shortcuts() {
    let menu = layout("en", &mut Fixed).expect("layout");
    let commands: Vec<_> = (0..menu.rows.len()).map(|row| menu.command(row)).collect();
    assert_eq!(
      commands,
      [
        Some(Command::Copy),
        Some(Command::Save),
        Some(Command::OriginalSize),
        None,
        Some(Command::Close),
        Some(Command::CloseAll),
      ]
    );
    let shortcut = |row: usize| menu.rows[row].item.as_ref().and_then(|item| item.2.clone());
    assert_eq!(shortcut(0).as_deref(), Some("Ctrl+C"));
    assert_eq!(shortcut(4).as_deref(), Some("Esc"));
    assert_eq!(menu.height, PAD * 2 + ROW_HEIGHT * 5 + SEPARATOR_HEIGHT);
    // "Close All Pins" (14 characters) is the widest row.
    assert_eq!(menu.width, MIN_WIDTH.max(14 * 7 + 2 * (PAD + INSET)));
  }

  #[test]
  fn rows_are_found_by_place_and_stepped_through_past_the_separator() {
    let menu = layout("en", &mut Fixed).expect("layout");
    let middle = |row: usize| f64::from(menu.rows[row].top + menu.rows[row].height / 2);
    assert_eq!(menu.row_at((20.0, middle(1))), Some(1));
    assert_eq!(menu.row_at((20.0, middle(3))), None, "the separator");
    assert_eq!(menu.row_at((1.0, middle(1))), None, "the border");
    assert_eq!(menu.step(None, 1), Some(0));
    assert_eq!(menu.step(None, -1), Some(5));
    assert_eq!(menu.step(Some(2), 1), Some(4));
    assert_eq!(menu.step(Some(4), -1), Some(2));
    assert_eq!(menu.step(Some(5), 1), Some(0), "wraps around");
  }
}
