//! Redact All Text: covers every text line the detector finds in the crop with a Blur drawing.
//! Shift+click (or Ctrl+Shift+B) redacts only sensitive text instead: the lines are read, and
//! each match `sensitive` finds gets its own cover, so the rest of the line stays readable.
//!
//! Detection runs on its own thread from the frozen capture, never on the overlay thread. Finding
//! every line starts as soon as Blur becomes the tool or the pointer reaches the button, so a
//! click usually finds the lines ready; reading for sensitive text starts on request. The job
//! reports its end through the shell's `Notify`; the overlay thread alone touches the editor. A job
//! belongs to one crop and mode: a different crop starts a new job and cancels the old one, as do
//! Esc while waiting and closing the overlay.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{COLORS, DrawingLimit, EditorModel};
use crate::ocr::{OcrError, OcrLimits, TextBox};
use crate::overlay::screenshot::history;
use crate::overlay::selection::controller::SelectionControllerState;
use crate::screenshot::annotations::{Annotation, MAX_ANNOTATIONS, Tool};

/// Extra cover around each detected line, in capture pixels.
const PAD: i32 = 2;
pub(in crate::overlay::screenshot) const DEADLINE: Duration = Duration::from_secs(30);

/// Left, top, right (exclusive) and bottom (exclusive), in capture pixels.
pub(in crate::overlay::screenshot) type Bounds = [i32; 4];

/// Tells the overlay thread that the job with this id ended; called on the job's thread.
pub(in crate::overlay::screenshot) type Notify = Arc<dyn Fn(u64) + Send + Sync>;

/// The frozen capture the jobs read: its pixels, width and height.
pub(in crate::overlay::screenshot) type Frozen<'a> = (&'a Arc<Vec<u8>>, u32, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::overlay::screenshot) enum Failure {
  TooLarge,
  Failed,
}

/// What a request covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::overlay::screenshot) enum Mode {
  /// Every detected line.
  All,
  /// Only the sensitive parts of read lines.
  Sensitive,
}

pub(in crate::overlay::screenshot) type Outcome = Result<Vec<TextBox>, Failure>;

pub(in crate::overlay::screenshot) struct Job {
  pub(in crate::overlay::screenshot) id: u64,
  crop: Bounds,
  pub(in crate::overlay::screenshot) cancel: Arc<AtomicBool>,
  result: Arc<Mutex<Option<Outcome>>>,
}

#[derive(Default)]
pub(in crate::overlay::screenshot) struct Redaction {
  /// Finds every line.
  pub(in crate::overlay::screenshot) job: Option<Job>,
  /// Reads lines for sensitive text.
  pub(in crate::overlay::screenshot) sensitive: Option<Job>,
  jobs: u64,
  /// The covers the user asked for; they are added when that job ends.
  pending: Option<Mode>,
}

impl Redaction {
  pub(in crate::overlay::screenshot) fn busy(&self) -> bool {
    self.pending.is_some()
  }

  /// The redaction waiting for its job.
  #[cfg(all(test, windows))]
  pub(in crate::overlay::screenshot) fn waiting_for(&self) -> Option<Mode> {
    self.pending
  }

  pub(in crate::overlay::screenshot) fn cancel(&mut self) {
    for job in [self.job.take(), self.sensitive.take()]
      .into_iter()
      .flatten()
    {
      job.cancel.store(true, Ordering::Release);
    }
    self.pending = None;
  }

  fn slot(&mut self, mode: Mode) -> &mut Option<Job> {
    match mode {
      Mode::All => &mut self.job,
      Mode::Sensitive => &mut self.sensitive,
    }
  }

  fn job(&self, mode: Mode) -> Option<&Job> {
    match mode {
      Mode::All => self.job.as_ref(),
      Mode::Sensitive => self.sensitive.as_ref(),
    }
  }

  /// The every-line job's outcome, once it ended.
  #[cfg(all(test, windows))]
  pub(in crate::overlay::screenshot) fn finished(&self) -> Option<Outcome> {
    self.outcome(Mode::All)
  }

  /// The lines the every-line job found in `crop`, in crop pixels, once it ended well.
  pub(in crate::overlay::screenshot) fn lines_in(&self, crop: Bounds) -> Option<Vec<TextBox>> {
    self
      .job
      .as_ref()
      .filter(|job| job.crop == crop)
      .and_then(|_| self.outcome(Mode::All))
      .and_then(Result::ok)
  }

  pub(in crate::overlay::screenshot) fn outcome(&self, mode: Mode) -> Option<Outcome> {
    let job = self.job(mode)?;
    let slot = match job.result.lock() {
      Ok(slot) => slot,
      Err(poisoned) => poisoned.into_inner(),
    };
    slot.clone()
  }

  /// The confirmed crop in whole capture pixels, inside the frozen capture.
  pub(in crate::overlay::screenshot) fn crop(
    controller: &SelectionControllerState,
    frozen_size: Option<(u32, u32)>,
  ) -> Option<Bounds> {
    let rect = EditorModel::confirmed(controller)?;
    let (width, height) = frozen_size?;
    let (width, height) = (width as f64, height as f64);
    let left = rect.x.round().clamp(0.0, width) as i32;
    let top = rect.y.round().clamp(0.0, height) as i32;
    let right = (rect.x + rect.w).round().clamp(0.0, width) as i32;
    let bottom = (rect.y + rect.h).round().clamp(0.0, height) as i32;
    (right > left && bottom > top).then_some([left, top, right, bottom])
  }

  /// Starts a job for the crop in the background, unless that crop's job already runs.
  /// Finding every line serves Redact All Text and the Highlighter's snapping.
  pub(in crate::overlay::screenshot) fn start(
    &mut self,
    controller: &SelectionControllerState,
    frozen: Option<Frozen<'_>>,
    mode: Mode,
    notify: Notify,
  ) {
    let Some(crop) = Self::crop(controller, frozen.map(|(_, width, height)| (width, height)))
    else {
      return;
    };
    if self.job(mode).is_some_and(|job| job.crop == crop) {
      return;
    }
    if let Some(old) = self.slot(mode).take() {
      old.cancel.store(true, Ordering::Release);
    }
    let Some((pixels, frozen_width, _)) = frozen else {
      return;
    };
    self.jobs = self.jobs.wrapping_add(1);
    let job = Job {
      id: self.jobs,
      crop,
      cancel: Arc::new(AtomicBool::new(false)),
      result: Arc::new(Mutex::new(None)),
    };
    let pixels = Arc::clone(pixels);
    let [left, top, right, bottom] = crop;
    let text_scale = crate::monitors::smallest_scale_in(
      &crate::monitors::list_monitors(),
      controller.vd_offset_x.saturating_add(left),
      controller.vd_offset_y.saturating_add(top),
      (right - left).unsigned_abs(),
      (bottom - top).unsigned_abs(),
    );
    let (id, cancel, result) = (job.id, Arc::clone(&job.cancel), Arc::clone(&job.result));
    let spawned = std::thread::Builder::new()
      .name("redact-text".into())
      .spawn(move || {
        let started = Instant::now();
        let limits = OcrLimits {
          cancel,
          deadline: started + DEADLINE,
          text_scale,
        };
        let (outcome, operation) = match mode {
          Mode::All => (
            detect(&pixels, frozen_width, crop, &limits),
            "screenshot.redact.detect",
          ),
          Mode::Sensitive => (
            detect_sensitive(&pixels, frozen_width, crop, &limits),
            "screenshot.redact.sensitive",
          ),
        };
        let Some(outcome) = outcome else {
          return;
        };
        crate::commands::log_speed_snapshot(operation, started.elapsed());
        store(&result, outcome);
        notify(id);
      });
    if let Err(error) = spawned {
      tracing::error!(%error, "Cannot start text redaction");
      store(&job.result, Err(Failure::Failed));
    }
    *self.slot(mode) = Some(job);
  }

  /// Redact All Text (`Mode::All`) or only sensitive text: covers the lines once the job ends.
  pub(in crate::overlay::screenshot) fn request(
    &mut self,
    model: &mut EditorModel,
    controller: &SelectionControllerState,
    frozen: Option<Frozen<'_>>,
    mode: Mode,
    notify: Notify,
  ) {
    model.clear_toolbar_error();
    self.start(controller, frozen, mode, notify);
    if self.job(mode).is_none() {
      return;
    }
    self.pending = Some(mode);
    self.finish(model, controller, frozen);
  }

  /// A detection job ended; `id` tells stale jobs apart. False for a job this editor no longer
  /// knows, which needs no repaint.
  pub(in crate::overlay::screenshot) fn ready(
    &mut self,
    model: &mut EditorModel,
    controller: &SelectionControllerState,
    frozen: Option<Frozen<'_>>,
    id: u64,
    notify: Notify,
  ) -> bool {
    let Some(crop) = [Mode::All, Mode::Sensitive]
      .into_iter()
      .filter_map(|mode| self.job(mode))
      .find(|job| job.id == id)
      .map(|job| job.crop)
    else {
      return false;
    };
    let frozen_size = frozen.map(|(_, width, height)| (width, height));
    if Self::crop(controller, frozen_size) != Some(crop) {
      // The crop changed while detecting; a waiting request follows the new crop.
      let pending = self.pending;
      self.cancel();
      if let Some(mode) = pending {
        self.request(model, controller, frozen, mode, notify);
      }
    } else {
      self.finish(model, controller, frozen);
    }
    true
  }

  fn finish(
    &mut self,
    model: &mut EditorModel,
    controller: &SelectionControllerState,
    frozen: Option<Frozen<'_>>,
  ) {
    let Some(mode) = self.pending else {
      return;
    };
    let Some(outcome) = self.outcome(mode) else {
      return;
    };
    self.pending = None;
    let Some(crop) = self.job(mode).map(|job| job.crop) else {
      return;
    };
    let frozen_size = frozen.map(|(_, width, height)| (width, height));
    if Some(crop) != Self::crop(controller, frozen_size) {
      return;
    }
    match outcome {
      Ok(lines) if lines.is_empty() && mode == Mode::Sensitive => {
        model.redact_notice = Some("annotation_error_redact_none_sensitive");
      },
      Ok(lines) => model.cover_lines(&lines, crop),
      Err(Failure::TooLarge) => model.redact_notice = Some("annotation_error_redact_large"),
      Err(Failure::Failed) => model.redact_notice = Some("annotation_error_redact_failed"),
    }
  }
}

impl Drop for Redaction {
  fn drop(&mut self) {
    self.cancel();
  }
}

impl EditorModel {
  /// Adds one Blur drawing per line, as one undo step. Lines a Blur already covers are skipped,
  /// so pressing again adds nothing, and after an undo or delete only the missing covers return.
  pub(in crate::overlay::screenshot) fn cover_lines(&mut self, lines: &[TextBox], crop: Bounds) {
    if lines.is_empty() {
      self.redact_notice = Some("annotation_error_redact_none");
      return;
    }
    let existing: Vec<Bounds> = self.annotations.iter().filter_map(blur_bounds).collect();
    let uncovered: Vec<TextBox> = lines
      .iter()
      .filter(|line| {
        padded(line, crop).is_none_or(|cover| !existing.iter().any(|blur| contains(blur, &cover)))
      })
      .cloned()
      .collect();
    if uncovered.is_empty() {
      return;
    }
    let lines = uncovered.as_slice();
    let capacity = MAX_ANNOTATIONS.saturating_sub(self.annotations.len());
    if capacity == 0 {
      self.limited = Some(DrawingLimit::Drawings);
      return;
    }
    let covers = plan(lines, crop, capacity);
    let Some(next) = self.next_id.checked_add(covers.len() as u64) else {
      self.limited = Some(DrawingLimit::Identifier);
      tracing::error!("Screenshot annotation identifier limit reached");
      return;
    };
    let start = self.annotations.len();
    let changes = covers
      .iter()
      .enumerate()
      .map(|(offset, [left, top, right, bottom])| history::Change {
        counter: None,
        index: start + offset,
        before: None,
        after: Some(Annotation {
          corner_radius: 0,
          rotation_millidegrees: 0,
          path_transform: crate::screenshot::path::IDENTITY,
          curve_controls: Vec::new(),
          pen_nodes: Vec::new(),
          label: None,
          id: self.next_id + offset as u64,
          tool: Tool::Blur,
          points: vec![(*left, *top), (*right, *bottom)],
          color: COLORS[self.color],
          width: self.width,
        }),
      })
      .collect();
    match self.history.commit_batch(&mut self.annotations, changes) {
      Ok(true) => {
        self.next_id = next;
        self.selected = None;
        self.group_selection.clear();
        self.document_changed();
        tracing::debug!(
          lines = lines.len(),
          covers = covers.len(),
          "Text redaction added"
        );
      },
      Ok(false) => {},
      Err(error) => {
        tracing::error!(%error, "Failed to add text redaction");
        self.report_render_failure();
      },
    }
  }
}

fn store(slot: &Mutex<Option<Outcome>>, outcome: Outcome) {
  match slot.lock() {
    Ok(mut slot) => *slot = Some(outcome),
    Err(poisoned) => *poisoned.into_inner() = Some(outcome),
  }
}

/// Copies the crop out of the frozen capture and finds its lines. `None` when cancelled.
pub(in crate::overlay::screenshot) fn detect(
  pixels: &[u8],
  frozen_width: u32,
  crop: Bounds,
  limits: &OcrLimits,
) -> Option<Outcome> {
  let (rgba, width, height) = match crop_pixels(pixels, frozen_width, crop) {
    Ok(crop) => crop,
    Err(failure) => return Some(Err(failure)),
  };
  settle(crate::ocr::detect_lines(&rgba, width, height, limits))
}

/// Copies the crop out of the frozen capture, reads its lines and covers the sensitive parts,
/// each match on its own. `None` when cancelled.
pub(in crate::overlay::screenshot) fn detect_sensitive(
  pixels: &[u8],
  frozen_width: u32,
  crop: Bounds,
  limits: &OcrLimits,
) -> Option<Outcome> {
  let (rgba, width, height) = match crop_pixels(pixels, frozen_width, crop) {
    Ok(crop) => crop,
    Err(failure) => return Some(Err(failure)),
  };
  settle(
    crate::ocr::read_lines(&rgba, width, height, limits).map(|lines| {
      lines
        .iter()
        .flat_map(|line| {
          crate::overlay::screenshot::sensitive::find(&line.text)
            .into_iter()
            .filter_map(|range| line.cover(range, width, height))
        })
        .collect()
    }),
  )
}

fn settle(found: Result<Vec<TextBox>, OcrError>) -> Option<Outcome> {
  match found {
    Ok(lines) => Some(Ok(lines)),
    Err(OcrError::Cancelled) => None,
    Err(OcrError::TooLarge) => Some(Err(Failure::TooLarge)),
    Err(error) => {
      tracing::warn!(%error, "Text redaction failed");
      Some(Err(Failure::Failed))
    },
  }
}

/// The crop's pixels, width and height.
fn crop_pixels(
  pixels: &[u8],
  frozen_width: u32,
  crop: Bounds,
) -> Result<(Vec<u8>, u32, u32), Failure> {
  let [left, top, right, bottom] = crop;
  let (width, height) = ((right - left) as usize, (bottom - top) as usize);
  let stride = frozen_width as usize * 4;
  let mut rgba = Vec::new();
  if rgba.try_reserve_exact(width * height * 4).is_err() {
    tracing::error!(width, height, "Cannot allocate the text redaction image");
    return Err(Failure::Failed);
  }
  for row in top as usize..bottom as usize {
    let start = row * stride + left as usize * 4;
    let Some(line) = pixels.get(start..start + width * 4) else {
      tracing::error!("Text redaction crop lies outside the frozen capture");
      return Err(Failure::Failed);
    };
    rgba.extend_from_slice(line);
  }
  Ok((rgba, width as u32, height as u32))
}

/// Turns lines found in the crop into covers in capture pixels: padded, kept inside the crop,
/// overlaps joined, and neighbors merged into blocks until they fit `capacity` drawings.
pub(in crate::overlay::screenshot) fn plan(
  lines: &[TextBox],
  crop: Bounds,
  capacity: usize,
) -> Vec<Bounds> {
  let [left, top, right, bottom] = crop;
  let mut covers: Vec<Bounds> = lines.iter().filter_map(|line| padded(line, crop)).collect();
  merge_near(&mut covers, 0);
  let mut gap = 4;
  while covers.len() > capacity.max(1) {
    merge_near(&mut covers, gap);
    if gap > (right - left).max(bottom - top) {
      // Everything is one block now; nothing stays uncovered.
      break;
    }
    gap = gap.saturating_mul(2);
  }
  covers.sort_by_key(|[l, t, ..]| (*t, *l));
  covers
}

/// One line's cover in capture pixels: padded and kept inside the crop. `None` when empty.
fn padded(line: &TextBox, crop: Bounds) -> Option<Bounds> {
  let [left, top, right, bottom] = crop;
  let cover = [
    (left + line.left - PAD).max(left),
    (top + line.top - PAD).max(top),
    (left + line.right + PAD).min(right),
    (top + line.bottom + PAD).min(bottom),
  ];
  (cover[2] > cover[0] && cover[3] > cover[1]).then_some(cover)
}

/// The area a Blur drawing fully hides, when it is an upright, square-cornered rectangle.
pub(in crate::overlay::screenshot) fn blur_bounds(annotation: &Annotation) -> Option<Bounds> {
  if annotation.tool != Tool::Blur
    || annotation.rotation_millidegrees != 0
    || annotation.corner_radius != 0
  {
    return None;
  }
  let [(x0, y0), (x1, y1)] = [*annotation.points.first()?, *annotation.points.get(1)?];
  Some([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
}

fn contains(outer: &Bounds, inner: &Bounds) -> bool {
  outer[0] <= inner[0] && outer[1] <= inner[1] && outer[2] >= inner[2] && outer[3] >= inner[3]
}

/// Joins covers that overlap or lie within `gap` pixels of each other, until none do.
fn merge_near(covers: &mut Vec<Bounds>, gap: i32) {
  let near = |a: &Bounds, b: &Bounds| {
    let across = (b[0] - a[2]).max(a[0] - b[2]);
    let down = (b[1] - a[3]).max(a[1] - b[3]);
    across <= gap && down <= gap && (across < 0 || down < 0 || gap > 0)
  };
  let mut merged = true;
  while merged {
    merged = false;
    let mut index = 0;
    while index < covers.len() {
      let mut other = index + 1;
      while other < covers.len() {
        if near(&covers[index], &covers[other]) {
          let joined = covers.swap_remove(other);
          let cover = &mut covers[index];
          *cover = [
            cover[0].min(joined[0]),
            cover[1].min(joined[1]),
            cover[2].max(joined[2]),
            cover[3].max(joined[3]),
          ];
          merged = true;
        } else {
          other += 1;
        }
      }
      index += 1;
    }
  }
}
