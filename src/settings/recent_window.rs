//! The Recent Captures window: every listed capture as a tile, newest first, grouped by day. The
//! window and what it shows stay on the UI owner thread; a worker lists the captures (their files
//! may sit on a slow drive) and reads their previews, delivering each as it is ready.

use super::placement;
use crate::app::context::AppHandle;
use crate::recent_captures::{self, Action, CaptureKind, RecentCapture, previews};
use flinch_settings::slint::{
  self, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString,
  VecModel,
};
use flinch_settings::ui::{RecentCapturesWindow, RecentHeading, RecentTile};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A capture and its save time, the key its preview is kept under.
type Key = (PathBuf, i64);

struct View {
  window: RecentCapturesWindow,
  app: AppHandle,
  /// Everything listed, newest first.
  captures: Vec<RecentCapture>,
  /// The captures the current filter shows, in tile order.
  shown: Vec<RecentCapture>,
  /// The kind each filter chip shows; `None` is All. Empty when only one kind is listed.
  filters: Vec<Option<CaptureKind>>,
  filter: Option<CaptureKind>,
  previews: HashMap<Key, Image>,
  tiles: Rc<VecModel<RecentTile>>,
  /// Each tile's place, for moving up and down by row.
  positions: Vec<(f32, f32)>,
}

thread_local! { static VIEW: RefCell<Option<View>> = const { RefCell::new(None) }; }
/// Each listing gets a number; a worker's late results for an older one are dropped.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Opens the window, or brings it back with a fresh list when it is already open.
pub(crate) fn open(app: &AppHandle) -> Result<(), String> {
  let app = app.clone();
  slint::invoke_from_event_loop(move || {
    if let Err(error) = show(&app) {
      tracing::error!(%error, "Cannot open Recent Captures");
      let labels = crate::i18n::tray(&crate::i18n::get_lang(&app));
      crate::notifications::show_error(&app, labels.recent, "recent_error_open");
    }
  })
  .map_err(|error| error.to_string())
}

/// A capture was saved or left the list: an open window lists again. Runs on the UI thread.
pub(crate) fn refresh() {
  let app = VIEW.with(|view| {
    view
      .borrow()
      .as_ref()
      .filter(|view| view.window.window().is_visible())
      .map(|view| view.app.clone())
  });
  if let Some(app) = app {
    list(&app);
  }
}

pub(super) fn shutdown() {
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().take()
      && let Err(error) = view.window.hide()
    {
      tracing::debug!(%error, "Recent Captures already hidden");
    }
  });
}

fn show(app: &AppHandle) -> Result<(), String> {
  let window = VIEW.with(|view| {
    let mut view = view.borrow_mut();
    if let Some(current) = view.as_ref() {
      return Ok::<_, String>(current.window.clone_strong());
    }
    let window = create(app)?;
    let tiles = Rc::new(VecModel::default());
    window.set_tiles(ModelRc::from(tiles.clone()));
    *view = Some(View {
      window: window.clone_strong(),
      app: app.clone(),
      captures: Vec::new(),
      shown: Vec::new(),
      filters: Vec::new(),
      filter: None,
      previews: HashMap::new(),
      tiles,
      positions: Vec::new(),
    });
    Ok(window)
  })?;
  set_labels(app, &window);
  if !window.window().is_visible() {
    #[cfg(not(windows))]
    window.set_chrome_inset(super::chrome::inset());
    let inset = window.get_chrome_inset();
    placement::center_on_pointer(
      window.window(),
      window.get_panel_width() + 2.0 * inset,
      window.get_panel_height() + 2.0 * inset,
    )?;
    window.set_selected(-1);
  }
  window.window().set_minimized(false);
  window.show().map_err(|error| error.to_string())?;
  window.invoke_focus_grid();
  list(app);
  Ok(())
}

fn create(app: &AppHandle) -> Result<RecentCapturesWindow, String> {
  let window = RecentCapturesWindow::new().map_err(|error| error.to_string())?;
  flinch_settings::windows::configure_recent_captures(&window)
    .map_err(|error| error.to_string())?;
  window.on_close_request(close);
  window.window().on_close_requested(|| {
    close();
    slint::CloseRequestResponse::KeepWindowShown
  });
  let acting = app.clone();
  window.on_act(move |index, action| act(&acting, index, action.as_str()));
  window.on_filter_chosen(choose_filter);
  window.on_neighbor(|index, down| {
    VIEW.with(|view| {
      let view = view.borrow();
      let Some(view) = view.as_ref() else {
        return index;
      };
      usize::try_from(index).ok().map_or(index, |from| {
        vertical_neighbor(&view.positions, from, down) as i32
      })
    })
  });
  let folder = app.clone();
  window.on_folder(move || {
    crate::app::runtime::spawn(recent_captures::open_folder(folder.clone()));
  });
  Ok(window)
}

fn set_labels(app: &AppHandle, window: &RecentCapturesWindow) {
  let language = crate::i18n::get_lang(app);
  let labels = crate::i18n::tray(&language);
  window.set_window_title(labels.recent.into());
  window.set_empty_label(labels.recent_empty.into());
  window.set_copy_label(labels.recent_copy.into());
  window.set_show_label(labels.recent_show.into());
  window.set_pin_label(labels.pin.into());
  window.set_remove_label(labels.recent_remove.into());
  window.set_folder_label(labels.recent_folder.into());
  let close = crate::i18n::native_settings(&language, "native_settings_close")
    .unwrap_or_else(|_| "Close".to_owned());
  window.set_close_label(close.into());
}

/// Hidden windows keep nothing: previews are read again from disk on the next open.
fn close() {
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().as_mut() {
      GENERATION.fetch_add(1, Ordering::AcqRel);
      view.previews.clear();
      view.captures.clear();
      view.shown.clear();
      view.tiles.set_vec(Vec::new());
      if let Err(error) = view.window.hide() {
        tracing::error!(%error, "Cannot hide Recent Captures");
      }
    }
  });
}

/// Lists the captures on a worker, then reads the previews the window does not hold yet.
fn list(app: &AppHandle) {
  let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
  let known: HashSet<Key> = VIEW.with(|view| {
    view
      .borrow()
      .as_ref()
      .map(|view| view.previews.keys().cloned().collect())
      .unwrap_or_default()
  });
  let folder = recent_captures::preview_folder(app);
  let app = app.clone();
  let spawned = std::thread::Builder::new()
    .name("recent-window".into())
    .spawn(move || {
      let captures = recent_captures::list(&app);
      let wanted: Vec<RecentCapture> = captures
        .iter()
        .filter(|capture| !known.contains(&key(capture)))
        .cloned()
        .collect();
      if let Err(error) = slint::invoke_from_event_loop(move || listed(generation, captures)) {
        tracing::warn!(%error, "Cannot deliver the recent captures");
        return;
      }
      for capture in wanted {
        if GENERATION.load(Ordering::Acquire) != generation {
          return;
        }
        let pixels = match read_preview(folder.as_deref(), &capture) {
          Ok(pixels) => pixels,
          Err(error) => {
            tracing::debug!(%error, path = %capture.path.display(), "No preview for a recent capture");
            continue;
          },
        };
        let key = key(&capture);
        if let Err(error) = slint::invoke_from_event_loop(move || previewed(key, pixels)) {
          tracing::warn!(%error, "Cannot deliver a recent capture preview");
          return;
        }
      }
    });
  if let Err(error) = spawned {
    tracing::error!(%error, "Cannot start the Recent Captures worker");
  }
}

fn key(capture: &RecentCapture) -> Key {
  (capture.path.clone(), capture.saved_at)
}

/// The saved preview, or one made now from the file (the Windows Shell's thumbnail, or the decoded
/// image on Linux) and saved for next time.
fn read_preview(
  folder: Option<&Path>,
  capture: &RecentCapture,
) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
  let cached = folder.map(|folder| previews::file(folder, capture));
  if let Some(cached) = cached.as_deref().filter(|cached| cached.is_file()) {
    match image::open(cached) {
      Ok(image) => return Ok(buffer(image.into_rgba8())),
      Err(error) => tracing::debug!(%error, "Unreadable preview; making a new one"),
    }
  }
  let mut pixels = crate::thumbnails::extract_now(&capture.path, previews::SIDE)?;
  crate::thumbnails::unpremultiply(&mut pixels.rgba);
  let source = previews::Source {
    rgba: std::sync::Arc::new(pixels.rgba),
    width: pixels.width,
    height: pixels.height,
    premultiplied: false,
  };
  if let Some(cached) = cached
    && let Err(error) = previews::write(&cached, &source)
  {
    tracing::debug!(%error, "Cannot save a recent capture preview");
  }
  let image = image::RgbaImage::from_raw(source.width, source.height, source.rgba.to_vec())
    .ok_or("Thumbnail pixels do not form an image")?;
  Ok(buffer(image))
}

fn buffer(image: image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
  SharedPixelBuffer::clone_from_slice(image.as_raw(), image.width(), image.height())
}

fn listed(generation: u64, captures: Vec<RecentCapture>) {
  if GENERATION.load(Ordering::Acquire) != generation {
    return;
  }
  VIEW.with(|view| {
    let mut view = view.borrow_mut();
    let Some(view) = view.as_mut() else {
      return;
    };
    let listed: HashSet<Key> = captures.iter().map(key).collect();
    view.previews.retain(|key, _| listed.contains(key));
    view.captures = captures;
    let kinds: Vec<CaptureKind> = [
      CaptureKind::Screenshot,
      CaptureKind::Recording,
      CaptureKind::Gif,
    ]
    .into_iter()
    .filter(|kind| view.captures.iter().any(|capture| capture.kind == *kind))
    .collect();
    view.filters = if kinds.len() > 1 {
      std::iter::once(None)
        .chain(kinds.into_iter().map(Some))
        .collect()
    } else {
      Vec::new()
    };
    if !view.filters.contains(&view.filter) {
      view.filter = None;
    }
    let labels = crate::i18n::tray(&crate::i18n::get_lang(&view.app));
    let chips: Vec<SharedString> = view
      .filters
      .iter()
      .map(|filter| filter_label(labels, *filter).into())
      .collect();
    view.window.set_filters(ModelRc::new(VecModel::from(chips)));
    let chosen = view
      .filters
      .iter()
      .position(|filter| *filter == view.filter)
      .unwrap_or(0);
    view.window.set_filter(chosen as i32);
    fill(view);
  });
}

fn filter_label(labels: &crate::i18n::TrayLabels, filter: Option<CaptureKind>) -> &'static str {
  match filter {
    None => labels.recent_filters[0],
    Some(CaptureKind::Screenshot) => labels.recent_filters[1],
    Some(CaptureKind::Recording) => labels.recent_filters[2],
    Some(CaptureKind::Gif) => labels.recent_filters[3],
  }
}

fn choose_filter(index: i32) {
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().as_mut() {
      view.filter = usize::try_from(index)
        .ok()
        .and_then(|index| view.filters.get(index).copied())
        .flatten();
      fill(view);
    }
  });
}

/// Rebuilds the tiles and headings for the current filter.
fn fill(view: &mut View) {
  let filter = view.filter;
  view.shown = view
    .captures
    .iter()
    .filter(|capture| filter.is_none_or(|kind| capture.kind == kind))
    .cloned()
    .collect();
  let today = chrono::Local::now().date_naive();
  let days: Vec<Day> = view
    .shown
    .iter()
    .map(|capture| day(capture.saved_at, today))
    .collect();
  let window = &view.window;
  let grid = Grid {
    columns: window.get_columns().max(1) as usize,
    width: window.get_grid_width(),
    tile_width: window.get_tile_width(),
    tile_height: window.get_tile_height(),
  };
  let placed = layout(&days, &grid);
  let name_width = window.get_name_width();
  let fit = |name: &str| {
    recent_captures::fit_middle(name, name_width, |text| {
      window.set_measure_text(text.into());
      window.get_measured_width()
    })
  };
  let labels = crate::i18n::tray(&crate::i18n::get_lang(&view.app));
  let headings: Vec<RecentHeading> = placed
    .headings
    .iter()
    .map(|(day, y)| RecentHeading {
      label: labels.recent_days[*day as usize].into(),
      y: *y,
    })
    .collect();
  let tiles: Vec<RecentTile> = view
    .shown
    .iter()
    .zip(&placed.tiles)
    .zip(&days)
    .map(|((capture, (x, y)), day)| {
      let preview = view.previews.get(&key(capture)).cloned();
      RecentTile {
        name: fit(
          &capture
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        )
        .into(),
        // Today and Yesterday say the day in their heading; Earlier tiles need the date.
        time: if *day == Day::Earlier {
          recent_captures::saved_label(capture.saved_at)
        } else {
          recent_captures::clock_label(capture.saved_at)
        }
        .into(),
        kind: kind_name(capture.kind).into(),
        has_preview: preview.is_some(),
        preview: preview.unwrap_or_default(),
        x: *x,
        y: *y,
      }
    })
    .collect();
  view.positions = placed.tiles;
  view.tiles.set_vec(tiles);
  window.set_headings(ModelRc::new(VecModel::from(headings)));
  window.set_rows_height(placed.height);
  let last = view.shown.len() as i32 - 1;
  if window.get_selected() > last {
    window.set_selected(last);
  }
}

fn kind_name(kind: CaptureKind) -> &'static str {
  match kind {
    CaptureKind::Screenshot => "image",
    CaptureKind::Recording => "video",
    CaptureKind::Gif => "gif",
  }
}

fn previewed(key: Key, pixels: SharedPixelBuffer<Rgba8Pixel>) {
  VIEW.with(|view| {
    let mut view = view.borrow_mut();
    let Some(view) = view.as_mut() else {
      return;
    };
    if !view
      .captures
      .iter()
      .any(|capture| self::key(capture) == key)
    {
      return;
    }
    let image = Image::from_rgba8(pixels);
    if let Some(row) = view
      .shown
      .iter()
      .position(|capture| self::key(capture) == key)
      && let Some(mut tile) = view.tiles.row_data(row)
    {
      tile.preview = image.clone();
      tile.has_preview = true;
      view.tiles.set_row_data(row, tile);
    }
    view.previews.insert(key, image);
  });
}

fn act(app: &AppHandle, index: i32, action: &str) {
  let capture = VIEW.with(|view| {
    view.borrow().as_ref().and_then(|view| {
      usize::try_from(index)
        .ok()
        .and_then(|index| view.shown.get(index).cloned())
    })
  });
  let Some(capture) = capture else {
    return;
  };
  let action = match action {
    "open" => Action::Open,
    "copy" => Action::Copy,
    "show" => Action::Show,
    "pin" if capture.kind == CaptureKind::Screenshot => Action::Pin,
    "remove" => {
      let app = app.clone();
      crate::app::runtime::spawn_blocking(move || {
        recent_captures::forget(&app, &capture.path);
        crate::app::tray::update_tray_recording_state(&app);
      });
      return;
    },
    _ => return,
  };
  crate::app::runtime::spawn(recent_captures::act(app.clone(), capture, action));
}

/// Which day heading a capture goes under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Day {
  Today = 0,
  Yesterday = 1,
  Earlier = 2,
}

fn day(saved_at: i64, today: chrono::NaiveDate) -> Day {
  use chrono::TimeZone;
  let Some(saved) = chrono::Local.timestamp_opt(saved_at, 0).single() else {
    return Day::Earlier;
  };
  let date = saved.date_naive();
  if date >= today {
    Day::Today
  } else if today.pred_opt() == Some(date) {
    Day::Yesterday
  } else {
    Day::Earlier
  }
}

/// The window's grid, in logical pixels.
struct Grid {
  columns: usize,
  width: f32,
  tile_width: f32,
  tile_height: f32,
}

const HEADING_HEIGHT: f32 = 28.0;
const ROW_GAP: f32 = 12.0;

struct Placed {
  /// Each day's heading and its top.
  headings: Vec<(Day, f32)>,
  /// Each tile's left and top, in order.
  tiles: Vec<(f32, f32)>,
  height: f32,
}

/// The tile in the row above or below, nearest across: days start their own rows, so moving by the
/// column count would skip around. The tile itself when there is no such row.
fn vertical_neighbor(positions: &[(f32, f32)], from: usize, down: bool) -> usize {
  let Some(&(x, y)) = positions.get(from) else {
    return from;
  };
  let row = positions
    .iter()
    .map(|position| position.1)
    .filter(|top| if down { *top > y } else { *top < y })
    .reduce(|best, top| if down { best.min(top) } else { best.max(top) });
  let Some(row) = row else {
    return from;
  };
  positions
    .iter()
    .enumerate()
    .filter(|(_, position)| position.1 == row)
    .min_by(|(_, a), (_, b)| (a.0 - x).abs().total_cmp(&(b.0 - x).abs()))
    .map_or(from, |(index, _)| index)
}

/// Tiles fill rows left to right under their day's heading; a new day starts a new row.
fn layout(days: &[Day], grid: &Grid) -> Placed {
  let columns = grid.columns.max(1);
  let gap = if columns > 1 {
    ((grid.width - columns as f32 * grid.tile_width) / (columns - 1) as f32).max(0.0)
  } else {
    0.0
  };
  let mut placed = Placed {
    headings: Vec::new(),
    tiles: Vec::with_capacity(days.len()),
    height: 0.0,
  };
  let mut y = 0.0;
  let mut column = 0;
  let mut current: Option<Day> = None;
  for day in days {
    if current != Some(*day) {
      if column > 0 {
        y += grid.tile_height + ROW_GAP;
      }
      column = 0;
      placed.headings.push((*day, y));
      y += HEADING_HEIGHT;
      current = Some(*day);
    } else if column == columns {
      column = 0;
      y += grid.tile_height + ROW_GAP;
    }
    placed
      .tiles
      .push((column as f32 * (grid.tile_width + gap), y));
    column += 1;
  }
  if column > 0 {
    y += grid.tile_height + ROW_GAP;
  }
  placed.height = y;
  placed
}

#[cfg(test)]
mod tests {
  use super::*;

  fn grid() -> Grid {
    Grid {
      columns: 4,
      width: 688.0,
      tile_width: 163.0,
      tile_height: 132.0,
    }
  }

  #[test]
  fn days_start_their_own_rows_under_a_heading() {
    let days = [
      Day::Today,
      Day::Today,
      Day::Today,
      Day::Today,
      Day::Today,
      Day::Yesterday,
      Day::Earlier,
    ];
    let placed = layout(&days, &grid());
    let row = 132.0 + ROW_GAP;
    assert_eq!(
      placed.headings,
      [
        (Day::Today, 0.0),
        (Day::Yesterday, HEADING_HEIGHT + 2.0 * row),
        (Day::Earlier, 2.0 * HEADING_HEIGHT + 3.0 * row),
      ]
    );
    // Four across with 12 px between them, filling the grid's width exactly.
    assert_eq!(placed.tiles[1], (175.0, HEADING_HEIGHT));
    assert_eq!(placed.tiles[3].0 + 163.0, 688.0);
    assert_eq!(placed.tiles[4], (0.0, HEADING_HEIGHT + row));
    assert_eq!(placed.tiles[5], (0.0, 2.0 * HEADING_HEIGHT + 2.0 * row));
    assert_eq!(placed.height, 3.0 * HEADING_HEIGHT + 4.0 * row);
  }

  #[test]
  fn up_and_down_go_to_the_nearest_tile_of_the_next_row_even_across_days() {
    // Two today, then five yesterday (four and one).
    let days = [
      Day::Today,
      Day::Today,
      Day::Yesterday,
      Day::Yesterday,
      Day::Yesterday,
      Day::Yesterday,
      Day::Yesterday,
    ];
    let tiles = layout(&days, &grid()).tiles;
    assert_eq!(vertical_neighbor(&tiles, 0, true), 2);
    assert_eq!(vertical_neighbor(&tiles, 1, true), 3);
    assert_eq!(vertical_neighbor(&tiles, 5, true), 6);
    assert_eq!(vertical_neighbor(&tiles, 6, false), 2);
    assert_eq!(vertical_neighbor(&tiles, 4, false), 1, "the nearest above");
    assert_eq!(vertical_neighbor(&tiles, 0, false), 0, "nothing above");
    assert_eq!(vertical_neighbor(&tiles, 6, true), 6, "nothing below");
    assert_eq!(vertical_neighbor(&tiles, 9, true), 9);
  }

  #[test]
  fn an_empty_list_has_no_height() {
    let placed = layout(&[], &grid());
    assert!(placed.headings.is_empty() && placed.tiles.is_empty());
    assert_eq!(placed.height, 0.0);
  }

  #[test]
  fn captures_fall_under_today_yesterday_or_earlier() {
    use chrono::TimeZone;
    let now = chrono::Local
      .with_ymd_and_hms(2026, 12, 4, 15, 0, 0)
      .single()
      .unwrap();
    let today = now.date_naive();
    let at = |days: i64, hour: u32| {
      (now - chrono::Duration::days(days))
        .date_naive()
        .and_hms_opt(hour, 0, 0)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .single()
        .unwrap()
        .timestamp()
    };
    assert_eq!(day(at(0, 0), today), Day::Today);
    assert_eq!(day(at(1, 23), today), Day::Yesterday);
    assert_eq!(day(at(1, 0), today), Day::Yesterday);
    assert_eq!(day(at(2, 23), today), Day::Earlier);
    // A clock set back leaves a capture "in the future": it stays under Today.
    assert_eq!(day(at(-1, 9), today), Day::Today);
  }
}
