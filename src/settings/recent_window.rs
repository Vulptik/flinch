//! The History window: every capture as a tile, newest first, grouped by day and month, filtered by
//! type and searched by name, with a larger quick look. The window and what it shows stay on the UI
//! owner thread. Only the tiles around the view exist, however long the history is. Workers look the
//! captures up (their files may sit on a slow or missing drive) and read the previews and quick look
//! pictures in view, delivering each as it is ready.

use super::{drag_out, placement};
use crate::app::context::AppHandle;
use crate::recent_captures::{
  self, Action, CaptureKind, Listing, Presence, RecentCapture, previews,
};
use flinch_settings::slint::{
  self, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString,
  VecModel,
};
use flinch_settings::ui::{
  RecentCapturesWindow, RecentFilter, RecentFolder, RecentHeading, RecentTile,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// A capture and its save time, the key its preview is kept under.
type Key = (PathBuf, i64);

/// Pixels across and down that a tile's picture is cut to.
type Side = (u32, u32);

/// What the footer says about a capture besides its name and time, read with its preview.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Meta {
  bytes: Option<u64>,
  /// Pixels across and down, for screenshots and GIFs.
  size: Option<(u32, u32)>,
}

/// The sidebar's types, in order; `None` is All.
const FILTERS: [Option<CaptureKind>; 4] = [
  None,
  Some(CaptureKind::Screenshot),
  Some(CaptureKind::Recording),
  Some(CaptureKind::Gif),
];

struct View {
  window: RecentCapturesWindow,
  app: AppHandle,
  /// Everything listed, newest first.
  captures: Vec<RecentCapture>,
  /// Those whose drive is not connected.
  away: HashSet<PathBuf>,
  /// The captures the current filter and search show, in tile order.
  shown: Vec<RecentCapture>,
  filter: Option<CaptureKind>,
  /// The search text, lowercased; only names that contain it are shown.
  query: String,
  /// Each shown capture's heading and place.
  groups: Vec<Group>,
  positions: Vec<(f32, f32)>,
  /// The shown captures that have a tile now: those in view and a screenful either way.
  realized: Range<usize>,
  tiles: Rc<VecModel<RecentTile>>,
  /// For the tiles that exist: their pictures, what the footer says, and the picture size each was
  /// last read for, whether or not that worked.
  previews: HashMap<Key, (Image, Side)>,
  meta: HashMap<Key, Meta>,
  read: HashMap<Key, Side>,
  /// Reads previews while the window is open; ends when this is dropped.
  loader: Option<mpsc::Sender<Request>>,
  /// The day the grid was last filled, while the window is open.
  filled: Option<chrono::NaiveDate>,
  /// Older captures found in the save folders, waiting for an answer.
  offer: Vec<RecentCapture>,
  /// Whether the save folders were searched for them since the window opened.
  looked: bool,
}

impl View {
  fn new(app: &AppHandle, window: RecentCapturesWindow) -> Self {
    let tiles = Rc::new(VecModel::default());
    window.set_tiles(ModelRc::from(tiles.clone()));
    Self {
      window,
      app: app.clone(),
      captures: Vec::new(),
      away: HashSet::new(),
      shown: Vec::new(),
      filter: None,
      query: String::new(),
      groups: Vec::new(),
      positions: Vec::new(),
      realized: 0..0,
      tiles,
      previews: HashMap::new(),
      meta: HashMap::new(),
      read: HashMap::new(),
      loader: None,
      filled: None,
      offer: Vec::new(),
      looked: false,
    }
  }
}

/// What the loader reads next, nearest the middle of the view first.
struct Request {
  items: Vec<Item>,
  folder: Option<PathBuf>,
  side: Side,
}

struct Item {
  capture: RecentCapture,
  /// The picture is missing or cut to another size.
  picture: bool,
  /// Its drive is not connected: only a saved preview can be read.
  away: bool,
}

thread_local! { static VIEW: RefCell<Option<View>> = const { RefCell::new(None) }; }
/// Each listing gets a number; a worker's late results for an older one are dropped.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The same for the search for older captures; closing the window stops it.
static OLDER: AtomicU64 = AtomicU64::new(0);
/// Threads looking captures up. A drive that does not answer can hold each for a long time, so
/// there are never more than two; `UNCHECKED` remembers that a listing went without.
static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
static UNCHECKED: AtomicBool = AtomicBool::new(false);
/// How long opening waits for the files to be looked up before showing the list as it is.
const LOOKUP_WAIT: Duration = Duration::from_millis(250);
/// Pictures kept beyond the tiles that exist, so scrolling back a little shows them at once.
const SPARE: usize = 120;
/// The same for quick look: a new capture, or closing it, stops the last one's worker.
static PEEK: AtomicU64 = AtomicU64::new(0);

/// Opens the window, or brings it back with a fresh list when it is already open. `activation` is
/// the XDG activation token of the click that asked (a tray click on Linux), which lets an open
/// window come forward on Wayland.
pub(crate) fn open(app: &AppHandle, activation: Option<String>) -> Result<(), String> {
  let app = app.clone();
  slint::invoke_from_event_loop(move || {
    if let Err(error) = show(&app, activation) {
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
  drag_out::detach();
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().take()
      && let Err(error) = view.window.hide()
    {
      tracing::debug!(%error, "Recent Captures already hidden");
    }
  });
}

fn show(app: &AppHandle, activation: Option<String>) -> Result<(), String> {
  let window = VIEW.with(|view| {
    let mut view = view.borrow_mut();
    if let Some(current) = view.as_ref() {
      return Ok::<_, String>(current.window.clone_strong());
    }
    let window = create(app)?;
    *view = Some(View::new(app, window.clone_strong()));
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
    window.set_hovered(-1);
    window.set_peeking(false);
    window.set_query("".into());
  }
  window.window().set_minimized(false);
  window.show().map_err(|error| error.to_string())?;
  placement::come_forward(&window, activation);
  drag_out::attach(&window);
  #[cfg(target_os = "macos")]
  crate::app::platform::place_window_buttons(window.as_weak());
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
  let dragging = app.clone();
  window.on_drag_out(move |index| drag(&dragging, index));
  window.on_drag_cancel(drag_out::cancel);
  window.on_filter_chosen(choose_filter);
  window.on_search_changed(search);
  window.on_peek_requested(peek);
  window.on_tile_at(|index, _| tile_at(index));
  window.on_view_moved(|| {
    VIEW.with(|view| {
      if let Some(view) = view.borrow_mut().as_mut() {
        arrange(view, None);
      }
    });
  });
  window.on_offer_answered(answer_offer);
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
  window.on_folder(move |kind| {
    let kind = recent_captures::folder_kind(&kind);
    crate::app::runtime::spawn(recent_captures::open_folder(folder.clone(), kind));
  });
  Ok(window)
}

/// Copy, Pin and Delete tooltips name their keys after the action, as the drawing toolbar does:
/// "Copy (Ctrl+C)". macOS writes them as its menus do; Slint reads ⌘ as Ctrl there.
fn key_tips(labels: &crate::i18n::TrayLabels) -> [String; 3] {
  let (copy, delete) = if cfg!(target_os = "macos") {
    ("⌘C", "⌦")
  } else {
    (labels.recent_copy_key, labels.recent_delete_key)
  };
  [
    format!("{} ({copy})", labels.recent_copy),
    format!("{} (P)", labels.pin),
    format!("{} ({delete})", labels.recent_delete),
  ]
}
fn set_labels(app: &AppHandle, window: &RecentCapturesWindow) {
  let language = crate::i18n::get_lang(app);
  let labels = crate::i18n::tray(&language);
  window.set_window_title(labels.history.into());
  window.set_empty_label(labels.recent_empty.into());
  window.set_no_results_label(labels.recent_no_results.into());
  window.set_search_placeholder(labels.recent_search.into());
  window.set_search_label(labels.recent_search.into());
  window.set_open_label(labels.recent_open.into());
  window.set_copy_label(labels.recent_copy.into());
  window.set_show_label(labels.recent_show.into());
  window.set_pin_label(labels.pin.into());
  window.set_delete_label(labels.recent_delete.into());
  let [copy_tip, pin_tip, delete_tip] = key_tips(labels);
  window.set_copy_tip(copy_tip.into());
  window.set_pin_tip(pin_tip.into());
  window.set_delete_tip(delete_tip.into());
  window.set_folder_label(labels.recent_folder.into());
  window.set_peek_hint(labels.recent_peek_hint.into());
  window.set_back_label(labels.recent_back.into());
  window.set_forget_label(labels.recent_forget.into());
  window.set_offer_add_label(labels.recent_older_add.into());
  window.set_offer_no_label(labels.recent_older_no.into());
  let [preview_key, preview_label] = labels.recent_preview;
  window.set_preview_key(preview_key.into());
  window.set_preview_label(preview_label.into());
  let native = |key: &str, fallback: &str| {
    crate::i18n::native_settings(&language, key).unwrap_or_else(|_| fallback.to_owned())
  };
  window.set_close_label(native("native_settings_close", "Close").into());
  window.set_minimize_label(native("native_settings_minimize", "Minimize").into());
}

/// Hidden windows keep nothing: previews are read again from disk on the next open.
fn close() {
  drag_out::detach();
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().as_mut() {
      GENERATION.fetch_add(1, Ordering::AcqRel);
      PEEK.fetch_add(1, Ordering::AcqRel);
      OLDER.fetch_add(1, Ordering::AcqRel);
      view.loader = None;
      view.filled = None;
      view.looked = false;
      view.offer.clear();
      view.window.set_offer_label("".into());
      view.previews.clear();
      view.meta.clear();
      view.read.clear();
      view.groups.clear();
      view.positions.clear();
      view.realized = 0..0;
      view.window.set_tile_count(0);
      view.captures.clear();
      view.shown.clear();
      view.tiles.set_vec(Vec::new());
      if let Err(error) = view.window.hide() {
        tracing::error!(%error, "Cannot hide Recent Captures");
      }
    }
  });
}

/// Lists the captures on a worker. The files are looked up on another, so a drive that does not
/// answer only delays what is known about its captures, never the window.
fn list(app: &AppHandle) {
  let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
  let app = app.clone();
  let spawned = std::thread::Builder::new()
    .name("recent-window".into())
    .spawn(move || {
      let entries = recent_captures::entries(&app);
      let Some(lookup) = look_up(&app, generation, entries.clone()) else {
        deliver(generation, entries, None);
        return;
      };
      match lookup.recv_timeout(LOOKUP_WAIT) {
        Ok(found) => deliver(generation, found.0.captures, Some((found.0.away, found.1))),
        Err(mpsc::RecvTimeoutError::Timeout) => {
          deliver(generation, entries, None);
          if let Ok(found) = lookup.recv() {
            deliver(generation, found.0.captures, Some((found.0.away, found.1)));
          }
        },
        Err(mpsc::RecvTimeoutError::Disconnected) => deliver(generation, entries, None),
      }
      recent_captures::tidy_later(&app);
    });
  if let Err(error) = spawned {
    tracing::error!(%error, "Cannot start the Recent Captures worker");
  }
}

/// Looks the files and save folders up on a thread; None when that cannot start now.
fn look_up(
  app: &AppHandle,
  generation: u64,
  entries: Vec<RecentCapture>,
) -> Option<mpsc::Receiver<(Listing, Vec<RecentFolder>)>> {
  if LOOKUPS.fetch_add(1, Ordering::AcqRel) >= 2 {
    LOOKUPS.fetch_sub(1, Ordering::AcqRel);
    UNCHECKED.store(true, Ordering::Release);
    return None;
  }
  let (sender, receiver) = mpsc::channel();
  let app = app.clone();
  let spawned = std::thread::Builder::new()
    .name("recent-lookup".into())
    .spawn(move || {
      let newest = entries.first().map(|capture| capture.kind);
      let listing = recent_captures::look_up(entries);
      let folders = save_folders(
        &crate::config::Config::current(&app),
        crate::i18n::tray(&crate::i18n::get_lang(&app)),
        newest,
      );
      LOOKUPS.fetch_sub(1, Ordering::AcqRel);
      if sender.send((listing, folders)).is_err() {
        tracing::debug!(generation, "Nobody waits for this lookup any more");
      }
      // A listing went without a lookup while this one was stuck: look again now.
      if UNCHECKED.swap(false, Ordering::AcqRel)
        && let Err(error) = slint::invoke_from_event_loop(refresh)
      {
        tracing::warn!(%error, "Cannot list the captures again");
      }
    });
  match spawned {
    Ok(_) => Some(receiver),
    Err(error) => {
      LOOKUPS.fetch_sub(1, Ordering::AcqRel);
      tracing::error!(%error, "Cannot start looking captures up");
      None
    },
  }
}

fn deliver(
  generation: u64,
  captures: Vec<RecentCapture>,
  found: Option<(HashSet<PathBuf>, Vec<RecentFolder>)>,
) {
  if let Err(error) = slint::invoke_from_event_loop(move || listed(generation, captures, found)) {
    tracing::warn!(%error, "Cannot deliver the recent captures");
  }
}

/// Reads what each request asks for until the window closes. A newer request takes over at once:
/// the page has moved on. Saved previews come first, as they are quick and on this computer.
fn load(requests: &mpsc::Receiver<Request>) {
  let mut next = requests.recv().ok();
  while let Some(request) = next.take() {
    next = read_request(request, requests).or_else(|| requests.recv().ok());
  }
}

/// Returns the newer request that interrupted this one.
fn read_request(request: Request, requests: &mpsc::Receiver<Request>) -> Option<Request> {
  let Request {
    mut items,
    folder,
    side,
  } = request;
  let newer = || requests.try_iter().last();
  for item in &mut items {
    if let Some(newer) = newer() {
      return Some(newer);
    }
    if item.picture
      && let Some(picture) = saved_preview(folder.as_deref(), &item.capture)
    {
      item.picture = false;
      hand_over(key(&item.capture), Some(cut_to(&picture, side)), side, None);
    }
  }
  for item in items {
    if let Some(newer) = newer() {
      return Some(newer);
    }
    let picture = if item.picture && !item.away {
      make_preview(folder.as_deref(), &item.capture)
        .inspect_err(|error| {
          tracing::debug!(%error, path = %item.capture.path.display(), "No preview for a recent capture");
        })
        .ok()
        .map(|picture| cut_to(&picture, side))
    } else {
      None
    };
    let meta = if item.away {
      Meta::default()
    } else {
      read_meta(&item.capture)
    };
    hand_over(key(&item.capture), picture, side, Some(meta));
  }
  None
}

fn cut_to(picture: &image::RgbaImage, side: Side) -> SharedPixelBuffer<Rgba8Pixel> {
  buffer(cover(picture, side.0, side.1))
}

fn hand_over(
  key: Key,
  picture: Option<SharedPixelBuffer<Rgba8Pixel>>,
  side: Side,
  meta: Option<Meta>,
) {
  if let Err(error) = slint::invoke_from_event_loop(move || loaded(key, picture, side, meta)) {
    tracing::warn!(%error, "Cannot deliver a recent capture preview");
  }
}

/// The footer's folders: the one everything is saved in, by its own name, or the screenshots and
/// videos folders by what they hold, since both are called Flinch until changed.
fn save_folders(
  config: &crate::config::Config,
  labels: &crate::i18n::TrayLabels,
  newest: Option<CaptureKind>,
) -> Vec<RecentFolder> {
  recent_captures::save_folders(config.save_location_mode)
    .iter()
    .map(|(id, kind)| RecentFolder {
      label: match kind {
        Some(_) => filter_label(labels, *kind).into(),
        None => recent_captures::captures_folder(config, newest, Path::is_dir)
          .file_name()
          .map_or_else(
            || labels.recent_folder.into(),
            |name| name.to_string_lossy().as_ref().into(),
          ),
      },
      kind: (*id).into(),
    })
    .collect()
}

fn key(capture: &RecentCapture) -> Key {
  (capture.path.clone(), capture.saved_at)
}

/// The file's size, and its pixel size for pictures, from the header only.
fn read_meta(capture: &RecentCapture) -> Meta {
  Meta {
    bytes: std::fs::metadata(&capture.path)
      .ok()
      .map(|metadata| metadata.len()),
    size: (capture.kind != CaptureKind::Recording)
      .then(|| image::image_dimensions(&capture.path).ok())
      .flatten(),
  }
}

fn saved_preview(folder: Option<&Path>, capture: &RecentCapture) -> Option<image::RgbaImage> {
  let saved = previews::file(folder?, capture);
  if !saved.is_file() {
    return None;
  }
  match image::open(saved) {
    Ok(image) => Some(image.into_rgba8()),
    Err(error) => {
      tracing::debug!(%error, "Unreadable preview; making a new one");
      None
    },
  }
}

/// A preview made now from the file (the Windows Shell's thumbnail, or the decoded image on Linux)
/// and saved for next time.
fn make_preview(
  folder: Option<&Path>,
  capture: &RecentCapture,
) -> Result<image::RgbaImage, String> {
  let mut pixels = crate::thumbnails::extract_now(&capture.path, previews::SIDE)?;
  crate::thumbnails::unpremultiply(&mut pixels.rgba);
  let source = previews::Source {
    rgba: std::sync::Arc::new(pixels.rgba),
    width: pixels.width,
    height: pixels.height,
    premultiplied: false,
  };
  if let Some(folder) = folder
    && let Err(error) = previews::write(&previews::file(folder, capture), &source)
  {
    tracing::debug!(%error, "Cannot save a recent capture preview");
  }
  image::RgbaImage::from_raw(source.width, source.height, source.rgba.to_vec())
    .ok_or_else(|| "Thumbnail pixels do not form an image".to_owned())
}

fn physical(logical: f32, scale: f32) -> u32 {
  (logical * scale).ceil().max(1.0) as u32
}

/// The picture scaled to fill `width` × `height` and cut to it around its centre, as the tile's
/// `image-fit: cover` would show it.
fn cover(picture: &image::RgbaImage, width: u32, height: u32) -> image::RgbaImage {
  let (source_width, source_height) = picture.dimensions();
  if source_width == 0 || source_height == 0 {
    return picture.clone();
  }
  let scale =
    (f64::from(width) / f64::from(source_width)).max(f64::from(height) / f64::from(source_height));
  let scaled_width = ((f64::from(source_width) * scale).ceil() as u32).max(width);
  let scaled_height = ((f64::from(source_height) * scale).ceil() as u32).max(height);
  let scaled = image::imageops::resize(
    picture,
    scaled_width,
    scaled_height,
    image::imageops::FilterType::Triangle,
  );
  image::imageops::crop_imm(
    &scaled,
    (scaled_width - width) / 2,
    (scaled_height - height) / 2,
    width,
    height,
  )
  .to_image()
}

fn buffer(image: image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
  SharedPixelBuffer::clone_from_slice(image.as_raw(), image.width(), image.height())
}

/// Shows a listing. `found` is what looking the files up told: the captures whose drive is not
/// connected, and the save folders; without it, what was known stays.
fn listed(
  generation: u64,
  captures: Vec<RecentCapture>,
  found: Option<(HashSet<PathBuf>, Vec<RecentFolder>)>,
) {
  if GENERATION.load(Ordering::Acquire) != generation {
    return;
  }
  let (look_at, older) = VIEW.with(|view| {
    let mut view = view.borrow_mut();
    let Some(view) = view.as_mut() else {
      return (None, None);
    };
    let looked_up = found.is_some();
    let away = found.map_or_else(
      || view.away.clone(),
      |(away, folders)| {
        view
          .window
          .set_folders(ModelRc::new(VecModel::from(folders)));
        away
      },
    );
    let older = (looked_up && !view.looked).then(|| {
      view.looked = true;
      view.app.clone()
    });
    let today = chrono::Local::now().date_naive();
    if view.filled == Some(today) && view.captures == captures && view.away == away {
      return (None, older);
    }
    let selected = chosen(view);
    view.captures = captures;
    // What was read about a capture that left or came back no longer holds.
    let changed: Vec<PathBuf> = view.away.symmetric_difference(&away).cloned().collect();
    view.read.retain(|(path, _), _| !changed.contains(path));
    view.away = away;
    let labels = crate::i18n::tray(&crate::i18n::get_lang(&view.app));
    let filters: Vec<RecentFilter> = FILTERS
      .iter()
      .map(|filter| RecentFilter {
        label: filter_label(labels, *filter).into(),
        count: view
          .captures
          .iter()
          .filter(|capture| filter.is_none_or(|kind| capture.kind == kind))
          .count()
          .to_string()
          .into(),
      })
      .collect();
    view
      .window
      .set_filters(ModelRc::new(VecModel::from(filters)));
    let filter = FILTERS
      .iter()
      .position(|filter| *filter == view.filter)
      .unwrap_or(0);
    view.window.set_filter(filter as i32);
    let opening = view.filled.replace(today).is_none();
    fill(view, opening);
    // The chosen capture stays chosen when others come or go; after a delete the next one is.
    if let Some(place) = selected
      .as_ref()
      .and_then(|selected| view.shown.iter().position(|capture| capture == selected))
    {
      view.window.set_selected(place as i32);
    }
    let now = chosen(view);
    let look_at = if view.window.get_peeking() && now != selected {
      if now.is_none() {
        view.window.set_peeking(false);
      }
      now.map(|_| view.window.get_selected())
    } else {
      None
    };
    (look_at, older)
  });
  if let Some(index) = look_at {
    peek(index);
  }
  if let Some(app) = older {
    look_for_older(&app);
  }
}

fn chosen(view: &View) -> Option<RecentCapture> {
  usize::try_from(view.window.get_selected())
    .ok()
    .and_then(|index| view.shown.get(index).cloned())
}

/// Looks through the save folders for captures the history does not know, until it was answered
/// once whether to add them.
fn look_for_older(app: &AppHandle) {
  let search = OLDER.fetch_add(1, Ordering::AcqRel) + 1;
  let app = app.clone();
  let spawned = std::thread::Builder::new()
    .name("history-older".into())
    .spawn(move || {
      let stopped = move || OLDER.load(Ordering::Acquire) != search;
      let Some(found) = recent_captures::older(&app, stopped) else {
        return;
      };
      let delivered = slint::invoke_from_event_loop(move || {
        if !stopped() {
          offer(found);
        }
      });
      if let Err(error) = delivered {
        tracing::warn!(%error, "Cannot offer older captures");
      }
    });
  if let Err(error) = spawned {
    tracing::error!(%error, "Cannot start looking for older captures");
  }
}

fn offer(found: Vec<RecentCapture>) {
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().as_mut() {
      let labels = crate::i18n::tray(&crate::i18n::get_lang(&view.app));
      view
        .window
        .set_offer_label(counted(labels.recent_older_one, labels.recent_older, found.len()).into());
      view.offer = found;
    }
  });
}

fn answer_offer(add: bool) {
  let answered = VIEW.with(|view| {
    let mut view = view.borrow_mut();
    let view = view.as_mut()?;
    view.window.set_offer_label("".into());
    let found = std::mem::take(&mut view.offer);
    (!found.is_empty()).then(|| (view.app.clone(), found))
  });
  let Some((app, found)) = answered else {
    return;
  };
  let spawned = std::thread::Builder::new()
    .name("history-older".into())
    .spawn(move || {
      let accepted = if add { found } else { Vec::new() };
      if let Err(error) = recent_captures::answer_older(&app, accepted) {
        tracing::error!(error = format!("{error:#}"), "Cannot add older captures");
        if add {
          let labels = crate::i18n::tray(&crate::i18n::get_lang(&app));
          crate::notifications::show_error(&app, labels.recent, "recent_error_older");
        }
      } else if add && let Err(error) = slint::invoke_from_event_loop(refresh) {
        tracing::warn!(%error, "Cannot list the older captures");
      }
    });
  if let Err(error) = spawned {
    tracing::error!(%error, "Cannot start adding older captures");
  }
}

/// "1 capture" or "{n} captures".
fn counted(one: &str, many: &str, count: usize) -> String {
  if count == 1 {
    one.to_owned()
  } else {
    many.replace("{n}", &count.to_string())
  }
}

fn filter_label(labels: &crate::i18n::TrayLabels, filter: Option<CaptureKind>) -> &'static str {
  match filter {
    None => labels.recent_filters[0],
    Some(CaptureKind::Screenshot) => labels.recent_filters[1],
    Some(CaptureKind::Recording) => labels.recent_filters[2],
    Some(CaptureKind::Gif) => labels.recent_filters[3],
  }
}

fn search(query: SharedString) {
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().as_mut() {
      view.query = query.trim().to_lowercase();
      fill(view, true);
    }
  });
}

fn choose_filter(index: i32) {
  VIEW.with(|view| {
    if let Some(view) = view.borrow_mut().as_mut() {
      view.filter = usize::try_from(index)
        .ok()
        .and_then(|index| FILTERS.get(index).copied())
        .flatten();
      fill(view, true);
    }
  });
}

/// Places every capture the filter and search show, and makes the tiles in view; `entering` ones
/// fade in.
fn fill(view: &mut View, entering: bool) {
  let filter = view.filter;
  let query = view.query.as_str();
  view.shown = view
    .captures
    .iter()
    .filter(|capture| filter.is_none_or(|kind| capture.kind == kind))
    .filter(|capture| query.is_empty() || file_name(capture).to_lowercase().contains(query))
    .cloned()
    .collect();
  let today = chrono::Local::now().date_naive();
  view.groups = view
    .shown
    .iter()
    .map(|capture| group(capture.saved_at, today))
    .collect();
  let window = &view.window;
  let grid = Grid {
    columns: window.get_columns().max(1) as usize,
    width: window.get_grid_width(),
    tile_width: window.get_tile_width(),
    tile_height: window.get_tile_height(),
  };
  let placed = layout(&view.groups, &grid);
  let labels = crate::i18n::tray(&crate::i18n::get_lang(&view.app));
  let headings: Vec<RecentHeading> = placed
    .headings
    .iter()
    .map(|(group, y)| RecentHeading {
      label: group.label(labels).into(),
      y: *y,
    })
    .collect();
  view.positions = placed.tiles;
  window.set_headings(ModelRc::new(VecModel::from(headings)));
  window.set_rows_height(placed.height);
  window.set_tile_count(view.shown.len() as i32);
  let last = view.shown.len() as i32 - 1;
  if window.get_selected() > last {
    window.set_selected(last);
  }
  window.set_count_label(
    counted(
      labels.recent_count_one,
      labels.recent_count,
      view.shown.len(),
    )
    .into(),
  );
  arrange(view, Some(entering));
}

/// Makes the tiles around the view; `fresh` makes them all anew, fading in if it says so.
fn arrange(view: &mut View, fresh: Option<bool>) {
  let window = view.window.clone_strong();
  let around = reach(
    &view.positions,
    window.get_content_scroll_y(),
    window.get_panel_height(),
    window.get_tile_height(),
  );
  move_tiles(view, around, fresh);
}

/// Tiles that stay keep their place and state, those out of reach go, new ones join.
fn move_tiles(view: &mut View, around: Range<usize>, fresh: Option<bool>) {
  let window = view.window.clone_strong();
  let before = view.realized.clone();
  view.realized = around.clone();
  let entering = fresh.unwrap_or(false);
  if fresh.is_some() || around.start >= before.end || around.end <= before.start {
    if fresh.is_some() || !(around.is_empty() && before.is_empty()) {
      let tiles: Vec<_> = around
        .clone()
        .map(|index| tile(view, index, entering))
        .collect();
      view.tiles.set_vec(tiles);
    }
  } else if around != before {
    for _ in around.end..before.end {
      view.tiles.remove(view.tiles.row_count() - 1);
    }
    for _ in before.start..around.start {
      view.tiles.remove(0);
    }
    for index in (around.start..before.start).rev() {
      view.tiles.insert(0, tile(view, index, false));
    }
    for index in before.end..around.end {
      view.tiles.push(tile(view, index, false));
    }
  }
  let hovered = window.get_hovered();
  if hovered >= 0 && !around.contains(&(hovered as usize)) {
    window.set_hovered(-1);
  }
  if fresh.is_some() {
    window.set_revision(window.get_revision().wrapping_add(1));
  }
  request(view);
}

/// The tiles within a screenful of the view; `positions` run from top to bottom.
fn reach(positions: &[(f32, f32)], scroll: f32, view: f32, tile_height: f32) -> Range<usize> {
  let start = positions.partition_point(|(_, y)| y + tile_height < scroll - view);
  let end = positions.partition_point(|(_, y)| *y <= scroll + 2.0 * view);
  start..end.max(start)
}

/// Asks the loader for what the tiles still miss, and lets go of pictures far out of view.
fn request(view: &mut View) {
  let window = &view.window;
  let scale = window.window().scale_factor();
  // Previews are cut to the picture's size in physical pixels: the window then draws each one
  // without scaling it on every frame of a scroll.
  let side = (
    physical(window.get_picture_width(), scale),
    physical(window.get_preview_height(), scale),
  );
  let around = view.realized.clone();
  let middle = around.start + around.len() / 2;
  let mut missing: Vec<usize> = around
    .clone()
    .filter(|index| view.read.get(&key(&view.shown[*index])) != Some(&side))
    .collect();
  if !missing.is_empty() {
    missing.sort_by_key(|index| index.abs_diff(middle));
    let items = missing
      .into_iter()
      .map(|index| {
        let capture = view.shown[index].clone();
        Item {
          picture: view
            .previews
            .get(&key(&capture))
            .is_none_or(|(_, cut)| *cut != side),
          away: view.away.contains(&capture.path),
          capture,
        }
      })
      .collect();
    let request = Request {
      items,
      folder: recent_captures::preview_folder(&view.app),
      side,
    };
    send(view, request);
  }
  if view.read.len().max(view.previews.len()) > around.len() + 2 * SPARE {
    let near = around.start.saturating_sub(SPARE)..(around.end + SPARE).min(view.shown.len());
    let keep: HashSet<Key> = view.shown[near].iter().map(key).collect();
    view.previews.retain(|key, _| keep.contains(key));
    view.meta.retain(|key, _| keep.contains(key));
    view.read.retain(|key, _| keep.contains(key));
  }
}

fn send(view: &mut View, request: Request) {
  let request = match &view.loader {
    Some(loader) => match loader.send(request) {
      Ok(()) => return,
      Err(mpsc::SendError(request)) => request,
    },
    None => request,
  };
  let (sender, receiver) = mpsc::channel();
  let spawned = std::thread::Builder::new()
    .name("recent-previews".into())
    .spawn(move || load(&receiver));
  match spawned {
    Ok(_) => {
      if sender.send(request).is_err() {
        tracing::error!("The preview worker ended at once");
      }
      view.loader = Some(sender);
    },
    Err(error) => tracing::error!(%error, "Cannot start the preview worker"),
  }
}

fn tile(view: &View, index: usize, entering: bool) -> RecentTile {
  let Some(mut tile) = describe(view, index) else {
    return RecentTile::default();
  };
  let window = &view.window;
  tile.entering = entering;
  tile.name = recent_captures::fit_middle(&tile.name, window.get_name_width(), |text| {
    window.set_measure_text(text.into());
    window.get_measured_width()
  })
  .into();
  tile
}

/// Everything about a shown capture, with its full name.
fn describe(view: &View, index: usize) -> Option<RecentTile> {
  let capture = view.shown.get(index)?;
  let (x, y) = *view.positions.get(index)?;
  let key = key(capture);
  let labels = crate::i18n::tray(&crate::i18n::get_lang(&view.app));
  let away = view.away.contains(&capture.path);
  let preview = view.previews.get(&key).map(|(image, _)| image.clone());
  let mut details = details(
    labels,
    capture,
    view.meta.get(&key).copied().unwrap_or_default(),
  );
  if away {
    details = format!("{details} · {}", labels.recent_away);
  }
  Some(RecentTile {
    index: index as i32,
    away,
    entering: false,
    name: file_name(capture).into(),
    details: details.into(),
    // Today and Yesterday say the day in their heading; the months' tiles need the date.
    time: if away {
      labels.recent_away.to_owned()
    } else if matches!(view.groups.get(index), Some(Group::Month(..))) {
      recent_captures::saved_label(capture.saved_at)
    } else {
      recent_captures::clock_label(capture.saved_at)
    }
    .into(),
    kind: kind_name(capture.kind).into(),
    has_preview: preview.is_some(),
    preview: preview.unwrap_or_default(),
    x,
    y,
  })
}

/// The window asks about a capture that may have no tile: the chosen one, scrolled away.
fn tile_at(index: i32) -> RecentTile {
  VIEW.with(|view| {
    let Ok(view) = view.try_borrow() else {
      tracing::error!("The window asked about a capture while its list was changing");
      return RecentTile::default();
    };
    view
      .as_ref()
      .zip(usize::try_from(index).ok())
      .and_then(|(view, index)| describe(view, index))
      .unwrap_or_default()
  })
}

fn file_name(capture: &RecentCapture) -> String {
  capture
    .path
    .file_name()
    .map(|name| name.to_string_lossy().into_owned())
    .unwrap_or_default()
}

/// The footer's line: the full name, pixel size, file size and when it was saved.
fn details(labels: &crate::i18n::TrayLabels, capture: &RecentCapture, meta: Meta) -> String {
  let mut parts = vec![file_name(capture)];
  if let Some((width, height)) = meta.size {
    parts.push(format!("{width}×{height}"));
  }
  if let Some(bytes) = meta.bytes {
    parts.push(file_size(labels, bytes));
  }
  let saved = recent_captures::saved_label(capture.saved_at);
  if !saved.is_empty() {
    parts.push(saved);
  }
  parts.join(" · ")
}

/// Kilobytes as a whole number, larger sizes with one decimal, in the language's units.
fn file_size(labels: &crate::i18n::TrayLabels, bytes: u64) -> String {
  const KB: f64 = 1024.0;
  let bytes = bytes as f64;
  let (value, unit) = if bytes < KB * KB {
    return format!("{} {}", (bytes / KB).ceil().max(1.0), labels.size_units[0]);
  } else if bytes < KB * KB * KB {
    (bytes / (KB * KB), labels.size_units[1])
  } else {
    (bytes / (KB * KB * KB), labels.size_units[2])
  };
  format!("{value:.1} {unit}").replace('.', labels.decimal)
}

fn kind_name(kind: CaptureKind) -> &'static str {
  match kind {
    CaptureKind::Screenshot => "image",
    CaptureKind::Recording => "video",
    CaptureKind::Gif => "gif",
  }
}

/// The loader read a capture's picture, or everything it could once `meta` comes.
fn loaded(
  key: Key,
  picture: Option<SharedPixelBuffer<Rgba8Pixel>>,
  side: Side,
  meta: Option<Meta>,
) {
  VIEW.with(|view| {
    let mut view = view.borrow_mut();
    let Some(view) = view.as_mut() else {
      return;
    };
    // The page moved on: the tile asks again when it comes back.
    let Some(index) = view
      .realized
      .clone()
      .find(|index| view.shown.get(*index).map(self::key).as_ref() == Some(&key))
    else {
      return;
    };
    if let Some(picture) = picture {
      view
        .previews
        .insert(key.clone(), (Image::from_rgba8(picture), side));
    }
    if let Some(meta) = meta {
      view.meta.insert(key.clone(), meta);
      view.read.insert(key, side);
    }
    let row = index - view.realized.start;
    if let (Some(old), Some(new)) = (view.tiles.row_data(row), describe(view, index)) {
      view.tiles.set_row_data(
        row,
        RecentTile {
          name: old.name,
          entering: old.entering,
          ..new
        },
      );
    }
    view
      .window
      .set_revision(view.window.get_revision().wrapping_add(1));
  });
}

fn act(app: &AppHandle, index: i32, action: &str) {
  let capture = VIEW.with(|view| {
    view.borrow().as_ref().and_then(|view| {
      let capture = view.shown.get(usize::try_from(index).ok()?)?;
      Some((capture.clone(), view.away.contains(&capture.path)))
    })
  });
  let Some((capture, away)) = capture else {
    return;
  };
  let action = match action {
    "open" => Action::Open,
    "copy" => Action::Copy,
    "show" => Action::Show,
    "pin" if capture.kind == CaptureKind::Screenshot => Action::Pin,
    // Its button said Remove from History: never delete the file, even if the drive just came back.
    "delete" if away => Action::Forget,
    "delete" => Action::Delete,
    _ => return,
  };
  crate::app::runtime::spawn(recent_captures::act(app.clone(), capture, action));
}

/// A tile was dragged far enough to leave the window with its file.
fn drag(app: &AppHandle, index: i32) {
  let dragged = VIEW.with(|view| {
    let view = view.borrow();
    let view = view.as_ref()?;
    let capture = view.shown.get(usize::try_from(index).ok()?)?;
    let picture = view
      .previews
      .get(&key(capture))
      .and_then(|(preview, _)| drag_out::Picture::of(preview, view.window.window().scale_factor()));
    Some((
      view.window.clone_strong(),
      capture.path.clone(),
      picture,
      view.away.contains(&capture.path),
    ))
  });
  let Some((window, path, picture, away)) = dragged else {
    drag_ended(Ok(()));
    return;
  };
  let presence = if away {
    Presence::Away
  } else {
    recent_captures::presence(&path)
  };
  if presence != Presence::Here {
    recent_captures::report_missing(app, &path, presence);
    drag_ended(Ok(()));
    return;
  }
  if let Err(error) = drag_out::start(&window, &path, picture) {
    drag_ended(Err(error));
  }
}

/// The capture was dropped, or the drag was cancelled or could not start.
pub(super) fn drag_ended(result: Result<(), String>) {
  let app = VIEW.with(|view| {
    let view = view.borrow();
    let view = view.as_ref()?;
    view.window.set_dragging(false);
    Some(view.app.clone())
  });
  if let Err(error) = result {
    tracing::error!(%error, "Cannot drag a capture out of History");
    if let Some(app) = app {
      let labels = crate::i18n::tray(&crate::i18n::get_lang(&app));
      crate::notifications::show_error(&app, labels.recent, "recent_error_drag");
    }
  }
}

/// The largest quick look picture kept for a screenshot; the window shows it scaled to fit.
const PEEK_SIDE: u32 = 2560;
/// The Shell thumbnail asked for a recording's quick look.
const PEEK_THUMBNAIL: u32 = 1024;

/// Quick look asks for a tile's picture; -1 means it closed. A worker reads it (a GIF plays,
/// frame by frame, until quick look moves on) and the tile's own preview stands in meanwhile.
fn peek(index: i32) {
  let generation = PEEK.fetch_add(1, Ordering::AcqRel) + 1;
  let capture = VIEW.with(|view| {
    let view = view.borrow();
    let view = view.as_ref()?;
    view.window.set_peek_has_image(false);
    let index = usize::try_from(index).ok()?;
    // The tile's own preview stands in for one that cannot be read.
    view
      .shown
      .get(index)
      .filter(|capture| !view.away.contains(&capture.path))
      .cloned()
  });
  let Some(capture) = capture else {
    return;
  };
  let spawned = std::thread::Builder::new()
    .name("recent-peek".into())
    .spawn(move || {
      let result = match capture.kind {
        CaptureKind::Screenshot => image::open(&capture.path)
          .map_err(|error| error.to_string())
          .map(|picture| deliver_peek(generation, still(picture))),
        CaptureKind::Gif => play_gif(generation, &capture.path),
        CaptureKind::Recording => crate::thumbnails::extract_now(&capture.path, PEEK_THUMBNAIL)
          .map(|mut pixels| {
            crate::thumbnails::unpremultiply(&mut pixels.rgba);
            match image::RgbaImage::from_raw(pixels.width, pixels.height, pixels.rgba) {
              Some(picture) => deliver_peek(generation, buffer(picture)),
              None => tracing::debug!("Thumbnail pixels do not form an image"),
            }
          }),
      };
      if let Err(error) = result {
        tracing::debug!(%error, path = %capture.path.display(), "No quick look picture");
      }
    });
  if let Err(error) = spawned {
    tracing::error!(%error, "Cannot start the quick look worker");
  }
}

/// A screenshot no larger than quick look needs.
fn still(picture: image::DynamicImage) -> SharedPixelBuffer<Rgba8Pixel> {
  let picture = if picture.width() > PEEK_SIDE || picture.height() > PEEK_SIDE {
    picture.thumbnail(PEEK_SIDE, PEEK_SIDE)
  } else {
    picture
  };
  buffer(picture.into_rgba8())
}

/// Shows the GIF's frames at their own pace, from the start again after the last, until quick
/// look moves on. A GIF with one frame is shown once.
fn play_gif(generation: u64, path: &Path) -> Result<(), String> {
  use image::AnimationDecoder;
  loop {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file))
      .map_err(|error| error.to_string())?;
    let mut shown = 0usize;
    for frame in decoder.into_frames() {
      if PEEK.load(Ordering::Acquire) != generation {
        return Ok(());
      }
      let frame = frame.map_err(|error| error.to_string())?;
      let (numerator, denominator) = frame.delay().numer_denom_ms();
      let delay = u64::from(numerator) / u64::from(denominator.max(1));
      deliver_peek(generation, buffer(frame.into_buffer()));
      shown += 1;
      // Browsers play a GIF's 0 and 10 ms frames at 100 ms; so does quick look.
      let delay = if delay <= 10 { 100 } else { delay };
      std::thread::sleep(std::time::Duration::from_millis(delay));
    }
    if shown <= 1 {
      return Ok(());
    }
  }
}

fn deliver_peek(generation: u64, pixels: SharedPixelBuffer<Rgba8Pixel>) {
  let delivered = slint::invoke_from_event_loop(move || {
    if PEEK.load(Ordering::Acquire) != generation {
      return;
    }
    VIEW.with(|view| {
      if let Some(view) = view.borrow().as_ref() {
        view.window.set_peek_image(Image::from_rgba8(pixels));
        view.window.set_peek_has_image(true);
      }
    });
  });
  if let Err(error) = delivered {
    tracing::debug!(%error, "Cannot deliver a quick look picture");
  }
}

/// Which heading a capture goes under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
  Today,
  Yesterday,
  /// A year and its month, from 1.
  Month(i32, u32),
}

impl Group {
  fn label(self, labels: &crate::i18n::TrayLabels) -> String {
    match self {
      Self::Today => labels.recent_days[0].to_owned(),
      Self::Yesterday => labels.recent_days[1].to_owned(),
      Self::Month(year, month) => {
        let name = labels
          .recent_months
          .get(month.saturating_sub(1) as usize)
          .copied()
          .unwrap_or_default();
        format!("{name} {year}")
      },
    }
  }
}

fn group(saved_at: i64, today: chrono::NaiveDate) -> Group {
  use chrono::{Datelike, TimeZone};
  // A time no calendar holds can only come from a damaged entry; it sorts with the oldest.
  let Some(saved) = chrono::Local.timestamp_opt(saved_at, 0).single() else {
    return Group::Month(1970, 1);
  };
  let date = saved.date_naive();
  if date >= today {
    Group::Today
  } else if today.pred_opt() == Some(date) {
    Group::Yesterday
  } else {
    Group::Month(date.year(), date.month())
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
  /// Each heading and its top.
  headings: Vec<(Group, f32)>,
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

/// Tiles fill rows left to right under their heading; a new heading starts a new row.
fn layout(groups: &[Group], grid: &Grid) -> Placed {
  let columns = grid.columns.max(1);
  let gap = if columns > 1 {
    ((grid.width - columns as f32 * grid.tile_width) / (columns - 1) as f32).max(0.0)
  } else {
    0.0
  };
  let mut placed = Placed {
    headings: Vec::new(),
    tiles: Vec::with_capacity(groups.len()),
    height: 0.0,
  };
  let mut y = 0.0;
  let mut column = 0;
  let mut current: Option<Group> = None;
  for group in groups {
    if current != Some(*group) {
      if column > 0 {
        y += grid.tile_height + ROW_GAP;
      }
      column = 0;
      placed.headings.push((*group, y));
      y += HEADING_HEIGHT;
      current = Some(*group);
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

  #[cfg(not(target_os = "macos"))]
  #[test]
  fn tooltips_name_each_action_key() {
    assert_eq!(
      key_tips(crate::i18n::tray("en")),
      ["Copy (Ctrl+C)", "Pin to Screen (P)", "Delete (Del)"]
    );
    assert_eq!(key_tips(crate::i18n::tray("de"))[0], "Kopieren (Strg+C)");
    assert_eq!(key_tips(crate::i18n::tray("fr"))[2], "Supprimer (Suppr)");
  }

  #[test]
  fn the_footer_links_every_save_folder() {
    let labels = crate::i18n::tray("en");
    let links = |mode| {
      let config = crate::config::Config {
        save_location_mode: mode,
        custom_single_folder: Some("All".into()),
        single_folder_subfolder_template: Some(String::new()),
        ..Default::default()
      };
      save_folders(&config, labels, Some(CaptureKind::Recording))
        .iter()
        .map(|folder| (folder.label.to_string(), folder.kind.to_string()))
        .collect::<Vec<_>>()
    };
    assert_eq!(
      links(crate::config::SaveLocationMode::SystemFolders),
      [
        ("Screenshots".to_owned(), "image".to_owned()),
        ("Videos".into(), "video".into())
      ]
    );
    assert_eq!(
      links(crate::config::SaveLocationMode::SingleFolder),
      [("All".to_owned(), String::new())]
    );
  }

  #[test]
  fn days_start_their_own_rows_under_a_heading() {
    let days = [
      Group::Today,
      Group::Today,
      Group::Today,
      Group::Today,
      Group::Today,
      Group::Yesterday,
      Group::Month(2026, 11),
    ];
    let placed = layout(&days, &grid());
    let row = 132.0 + ROW_GAP;
    assert_eq!(
      placed.headings,
      [
        (Group::Today, 0.0),
        (Group::Yesterday, HEADING_HEIGHT + 2.0 * row),
        (Group::Month(2026, 11), 2.0 * HEADING_HEIGHT + 3.0 * row),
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
      Group::Today,
      Group::Today,
      Group::Yesterday,
      Group::Yesterday,
      Group::Yesterday,
      Group::Yesterday,
      Group::Yesterday,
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
  fn previews_are_cut_to_the_picture_like_cover() {
    // A wide picture fills the height and loses its sides; a tall one fills the width.
    let wide = image::RgbaImage::from_fn(400, 100, |x, _| image::Rgba([(x / 2) as u8, 0, 0, 255]));
    let cut = cover(&wide, 134, 82);
    assert_eq!(cut.dimensions(), (134, 82));
    let tall = image::RgbaImage::new(50, 300);
    assert_eq!(cover(&tall, 134, 82).dimensions(), (134, 82));
    // Already the right size: unchanged size, nothing lost.
    assert_eq!(cover(&cut, 134, 82).dimensions(), (134, 82));
    assert_eq!(physical(134.0, 1.5), 201);
  }

  #[test]
  fn file_sizes_read_in_the_language_s_units() {
    let english = crate::i18n::tray("en");
    let french = crate::i18n::tray("fr");
    assert_eq!(file_size(english, 500), "1 KB", "never 0 KB");
    assert_eq!(file_size(english, 412 * 1024), "412 KB");
    assert_eq!(file_size(english, 1536 * 1024), "1.5 MB");
    assert_eq!(file_size(french, 1536 * 1024), "1,5 Mo");
    assert_eq!(file_size(english, 3 * 1024 * 1024 * 1024), "3.0 GB");
  }

  #[test]
  fn the_footer_line_leaves_out_what_is_unknown() {
    let english = crate::i18n::tray("en");
    let capture = RecentCapture {
      path: PathBuf::from("shots").join("shot.png"),
      kind: CaptureKind::Screenshot,
      saved_at: 0,
    };
    let full = details(
      english,
      &capture,
      Meta {
        bytes: Some(2048),
        size: Some((1920, 1080)),
      },
    );
    assert!(full.starts_with("shot.png · 1920×1080 · 2 KB"), "{full}");
    let bare = details(english, &capture, Meta::default());
    assert!(!bare.contains("×") && !bare.contains("KB"), "{bare}");
  }

  /// Runs what the workers deliver until `done`, for at most ten seconds.
  fn until(what: &str, done: impl Fn(&View) -> bool) {
    let started = std::time::Instant::now();
    loop {
      crate::app::headless::drain();
      if with(&done) {
        return;
      }
      assert!(started.elapsed() < Duration::from_secs(10), "{what}");
      std::thread::sleep(Duration::from_millis(5));
    }
  }

  fn with<T>(work: impl FnOnce(&View) -> T) -> T {
    VIEW.with(|view| work(view.borrow().as_ref().expect("the window")))
  }

  /// The tiles that exist are those the view needs, each in its own place.
  fn assert_tiles_match() {
    with(|view| {
      assert_eq!(view.tiles.row_count(), view.realized.len());
      for (row, index) in view.realized.clone().enumerate() {
        let tile = view.tiles.row_data(row).expect("a tile");
        assert_eq!(tile.index, index as i32);
        assert_eq!((tile.x, tile.y), view.positions[index]);
        assert_eq!(
          tile.has_preview,
          view.previews.contains_key(&key(&view.shown[index]))
        );
      }
    });
  }

  /// Thousands of captures: only a screenful or so of tiles and pictures exists wherever the page
  /// is, the chosen capture stays chosen when another arrives, and closing keeps nothing.
  #[test]
  fn a_long_history_only_ever_makes_the_tiles_in_view() {
    crate::app::headless::run(|| {
      let folder = tempfile::tempdir().unwrap();
      let app = AppHandle::isolated(
        crate::config::Config {
          language: "en".into(),
          custom_single_folder: Some(folder.path().join("none").to_string_lossy().into_owned()),
          custom_screenshots_folder: Some(
            folder.path().join("none").to_string_lossy().into_owned(),
          ),
          custom_videos_folder: Some(folder.path().join("none").to_string_lossy().into_owned()),
          ..Default::default()
        },
        PathBuf::new(),
      );
      app.isolate_config_path(folder.path().join("config.json"));
      let shots = folder.path().join("shots");
      std::fs::create_dir(&shots).unwrap();
      let picture = shots.join("0.png");
      image::RgbaImage::from_pixel(64, 36, image::Rgba([47, 217, 47, 255]))
        .save(&picture)
        .unwrap();
      let now = chrono::Utc::now().timestamp();
      let count = 3000;
      let mut lines = String::new();
      for index in 0..count {
        let path = shots.join(format!("{index}.png"));
        if index > 0 {
          std::fs::copy(&picture, &path).unwrap();
        }
        let capture = RecentCapture {
          path,
          kind: CaptureKind::Screenshot,
          saved_at: now - i64::from(count - index) * 6 * 60 * 60,
        };
        lines.push_str(&serde_json::to_string(&capture).unwrap());
        lines.push('\n');
      }
      std::fs::write(folder.path().join("history.jsonl"), lines).unwrap();
      let window = create(&app).expect("headless window");
      VIEW.with(|view| *view.borrow_mut() = Some(View::new(&app, window.clone_strong())));
      list(&app);
      until("every capture is listed", |view| view.shown.len() == 3000);
      until("the pictures in view arrive", |view| {
        view
          .realized
          .clone()
          .all(|index| view.previews.contains_key(&key(&view.shown[index])))
      });
      assert_tiles_match();
      let most = 60;
      with(|view| {
        assert!(
          (8..=most).contains(&view.tiles.row_count()),
          "{}",
          view.tiles.row_count()
        );
        assert_eq!(view.groups.last(), view.groups.get(2999));
        assert!(
          window.get_headings().row_count() > 20,
          "two years of months"
        );
      });
      // Any capture can be asked about, with or without a tile.
      assert!(window.invoke_tile_at(2999, 0).details.starts_with("0.png"));
      assert_eq!(window.invoke_tile_at(-1, 0).details, "");
      // Down the page in steps, back up, and to places far apart.
      let height = with(|view| view.positions.last().map_or(0.0, |last| last.1));
      let mut stops: Vec<f32> = (0..40).map(|step| step as f32 * 170.0).collect();
      stops.extend([5000.0, 4000.0, height, 0.0, height / 2.0]);
      for scroll in stops {
        VIEW.with(|view| {
          let mut view = view.borrow_mut();
          let view = view.as_mut().expect("the window");
          let around = reach(&view.positions, scroll, 600.0, 136.0);
          move_tiles(view, around, None);
        });
        crate::app::headless::drain();
        assert_tiles_match();
        with(|view| {
          assert!(view.tiles.row_count() <= most);
          assert!(
            view.previews.len() <= most + 2 * SPARE,
            "{}",
            view.previews.len()
          );
        });
      }
      // The chosen capture stays chosen when a new one takes the first place.
      window.set_selected(5);
      let chosen_before = with(chosen);
      let fresh = shots.join("fresh.png");
      std::fs::copy(&picture, &fresh).unwrap();
      recent_captures::record(&app, &fresh, CaptureKind::Screenshot);
      list(&app);
      until("the new capture is listed", |view| view.shown.len() == 3001);
      assert_eq!(window.get_selected(), 6);
      assert_eq!(with(chosen), chosen_before);
      assert_tiles_match();
      // Searching leaves only what matches.
      search("2999".into());
      with(|view| assert_eq!(view.shown.len(), 1));
      assert_eq!(window.get_tile_count(), 1);
      assert_tiles_match();
      search("".into());
      close();
      with(|view| {
        assert!(view.shown.is_empty() && view.previews.is_empty() && view.loader.is_none());
        assert_eq!(view.tiles.row_count(), 0);
      });
      crate::app::headless::drain();
      VIEW.with(|view| *view.borrow_mut() = None);
    });
  }

  /// Prints how long a history of 10,000 captures takes; run it alone.
  #[test]
  #[ignore = "explicit measurement of a long history"]
  fn measure_ten_thousand_captures() {
    crate::app::headless::run(|| {
      let folder = tempfile::tempdir().unwrap();
      let app = AppHandle::isolated(crate::config::Config::default(), PathBuf::new());
      app.isolate_config_path(folder.path().join("config.json"));
      let shots = folder.path().join("shots");
      std::fs::create_dir(&shots).unwrap();
      let now = chrono::Utc::now().timestamp();
      let mut lines = String::new();
      for index in 0..10_000i64 {
        let path = shots.join(format!(
          "2026-11-08_14-32-05-123_Discord_screenshot ({index}).png"
        ));
        std::fs::write(&path, b"x").unwrap();
        let capture = RecentCapture {
          path,
          kind: CaptureKind::Screenshot,
          saved_at: now - (10_000 - index) * 3600,
        };
        lines.push_str(&serde_json::to_string(&capture).unwrap());
        lines.push('\n');
      }
      std::fs::write(folder.path().join("history.jsonl"), lines).unwrap();
      let time = |what: &str, work: &mut dyn FnMut()| {
        let started = std::time::Instant::now();
        work();
        println!("{what}: {:.2} ms", started.elapsed().as_secs_f64() * 1000.0);
      };
      let mut entries = Vec::new();
      time("read the history", &mut || {
        entries = recent_captures::entries(&app)
      });
      time("look every file up", &mut || {
        recent_captures::look_up(entries.clone());
      });
      time("list the tray menu's five", &mut || {
        recent_captures::menu_list(&app);
      });
      let fresh = shots.join("fresh.png");
      std::fs::write(&fresh, b"x").unwrap();
      time("save a capture", &mut || {
        recent_captures::record(&app, &fresh, CaptureKind::Screenshot);
      });
      let window = create(&app).expect("headless window");
      let mut view = View::new(&app, window);
      view.captures = entries;
      time("fill the window", &mut || fill(&mut view, true));
      let mut scroll = 0.0;
      time("scroll 100 notches", &mut || {
        for _ in 0..100 {
          scroll += 120.0;
          let around = reach(&view.positions, scroll, 600.0, 136.0);
          move_tiles(&mut view, around, None);
        }
      });
      view.query = "(99".into();
      time("search", &mut || fill(&mut view, true));
      assert!(view.shown.len() > 100);
      crate::app::headless::drain();
    });
  }

  #[test]
  fn the_newest_request_takes_over_and_an_away_capture_is_not_touched() {
    let (sender, receiver) = mpsc::channel();
    let request = |name: &str| Request {
      items: vec![Item {
        capture: RecentCapture {
          path: PathBuf::from(name),
          kind: CaptureKind::Screenshot,
          saved_at: 0,
        },
        picture: false,
        away: true,
      }],
      folder: None,
      side: (1, 1),
    };
    for name in ["b", "c"] {
      sender.send(request(name)).unwrap();
    }
    let next = read_request(request("a"), &receiver).expect("the newest");
    assert_eq!(next.items[0].capture.path, Path::new("c"));
  }

  #[test]
  fn an_empty_list_has_no_height() {
    let placed = layout(&[], &grid());
    assert!(placed.headings.is_empty() && placed.tiles.is_empty());
    assert_eq!(placed.height, 0.0);
  }

  #[test]
  fn captures_fall_under_today_yesterday_or_their_month() {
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
    assert_eq!(group(at(0, 0), today), Group::Today);
    assert_eq!(group(at(1, 23), today), Group::Yesterday);
    assert_eq!(group(at(1, 0), today), Group::Yesterday);
    assert_eq!(group(at(2, 23), today), Group::Month(2026, 12));
    assert_eq!(group(at(4, 9), today), Group::Month(2026, 11));
    assert_eq!(group(i64::MAX, today), Group::Month(1970, 1));
    let label = |lang| Group::Month(2026, 12).label(crate::i18n::tray(lang));
    assert_eq!(label("en"), "December 2026");
    assert_eq!(label("es"), "Diciembre de 2026");
    // A clock set back leaves a capture "in the future": it stays under Today.
    assert_eq!(group(at(-1, 9), today), Group::Today);
  }
}
