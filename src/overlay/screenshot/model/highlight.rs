//! Text snapping for the Highlighter: a stroke drawn along a line of text becomes, on release, a
//! straight band exactly as tall as that line, from where the stroke started to where it ended,
//! like a highlighter in a book. Lines come from the every-line detection job Redact All Text uses,
//! started when the Highlighter is chosen; a stroke released before it ends, a stroke elsewhere,
//! and any stroke drawn with Alt held stay freehand.

use super::EditorModel;
use super::redact::{Bounds, Redaction};
use crate::overlay::selection::controller::SelectionControllerState;
use crate::screenshot::annotations::{HIGHLIGHTER_SCALE, MAX_HIGHLIGHTER_WIDTH, Tool};

/// Strokes shorter than this along the line are dots or taps, not highlights.
const MIN_LENGTH: i32 = 8;

impl EditorModel {
  /// Snaps the drafted highlighter stroke to the text line under it, if there is one. The lines
  /// come from `redaction`'s every-line job over a frozen capture of `frozen_size`.
  pub(in crate::overlay::screenshot) fn snap_highlight(
    &mut self,
    controller: &SelectionControllerState,
    redaction: &Redaction,
    frozen_size: Option<(u32, u32)>,
  ) {
    if controller.modifiers.alt
      || self
        .draft
        .as_ref()
        .is_none_or(|draft| draft.tool != Tool::Highlighter)
    {
      return;
    }
    let Some(crop) = Redaction::crop(controller, frozen_size) else {
      return;
    };
    let Some(lines) = redaction.lines_in(crop) else {
      return;
    };
    let lines: Vec<Bounds> = lines
      .iter()
      .map(|line| {
        [
          crop[0] + line.left,
          crop[1] + line.top,
          crop[0] + line.right,
          crop[1] + line.bottom,
        ]
      })
      .collect();
    let Some(draft) = &mut self.draft else {
      return;
    };
    if let Some((points, width)) = snap(&draft.points, &lines) {
      draft.points = points;
      draft.width = width;
    }
  }
}

/// The straight band for a stroke along one of `lines`: its points and stored width. `None` when
/// the stroke is too short, wanders beyond a line's height (circling a word, say) or misses text.
fn snap(points: &[(i32, i32)], lines: &[Bounds]) -> Option<(Vec<(i32, i32)>, i32)> {
  let (first, rest) = points.split_first()?;
  let (mut left, mut right, mut top, mut bottom) = (first.0, first.0, first.1, first.1);
  for point in rest {
    left = left.min(point.0);
    right = right.max(point.0);
    top = top.min(point.1);
    bottom = bottom.max(point.1);
  }
  if right - left < MIN_LENGTH {
    return None;
  }
  let middle = points.iter().map(|point| i64::from(point.1)).sum::<i64>() / points.len() as i64;
  let middle = middle as i32;
  let line = lines
    .iter()
    .filter(|line| {
      let height = line[3] - line[1];
      let overlap = right.min(line[2]) - left.max(line[0]);
      (line[1]..line[3]).contains(&middle)
        && bottom - top <= height
        && overlap * 2 >= (right - left).min(line[2] - line[0])
    })
    .min_by_key(|line| ((line[1] + line[3]) / 2 - middle).abs())?;
  let height = line[3] - line[1];
  // Ends within a line's height of the text's own ends reach them, as a hand-drawn stroke rarely
  // starts on the first letter.
  let start = if left.max(line[0]) - line[0] <= height {
    line[0]
  } else {
    left.max(line[0])
  };
  let end = if line[2] - right.min(line[2]) <= height {
    line[2]
  } else {
    right.min(line[2])
  };
  // Detected boxes of neighbouring lines can overlap. Each band stops halfway into that overlap, so
  // bands on adjacent lines meet instead of stacking into a lighter or darker seam.
  let (mut top, mut bottom) = (line[1], line[3]);
  for other in lines {
    if other == line || other[2].min(end) <= other[0].max(start) {
      continue;
    }
    if other[1] < line[1] && other[3] > line[1] {
      top = top.max((line[1] + other[3] + 1) / 2);
    }
    if other[3] > line[3] && other[1] < line[3] {
      bottom = bottom.min((line[3] + other[1]) / 2);
    }
  }
  let trimmed = (top, bottom) != (line[1], line[3]);
  // A free band rounds up so it never leaves text uncovered; a trimmed one rounds down so it never
  // reaches back into its neighbour, even by the half pixel an odd height centers on.
  let units = if trimmed {
    (bottom - top - (bottom - top) % 2) / HIGHLIGHTER_SCALE
  } else {
    (bottom - top + HIGHLIGHTER_SCALE - 1) / HIGHLIGHTER_SCALE
  };
  let width = units.clamp(1, MAX_HIGHLIGHTER_WIDTH);
  // Round caps reach half the band beyond each point; a quarter keeps the ends on the text.
  let inset = width * HIGHLIGHTER_SCALE / 4;
  let level = (top + bottom) / 2;
  // Text no wider than the band is covered by one round dot.
  let points = if end - start > width * HIGHLIGHTER_SCALE {
    vec![(start + inset, level), (end - inset, level)]
  } else {
    vec![((start + end) / 2, level)]
  };
  Some((points, width))
}

#[cfg(test)]
#[path = "highlight_tests.rs"]
mod tests;
