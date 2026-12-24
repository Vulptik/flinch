//! Flinch's own notification cards in an X11 session with no notification service (a bare window
//! manager has none): the Windows toast, painted with Skia, in the screen corner the settings
//! name. One thread shows the cards, one at a time in order, each for the configured time; a
//! processing card stays until its work completes, letting others go first. Clicking a card opens
//! the capture's folder and takes the card down.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
  ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
  StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::types::{
  ClickAction, NotificationPosition, NotificationRequest, ProcessingFeedback, ThumbnailImage,
  single_line,
};
use crate::overlay::palette;
use crate::overlay::recording_bar::ToolbarCanvas;
use crate::overlay::skia_canvas as canvas;
use crate::overlay::text_style::TextStyle;
use crate::overlay::x11_window;
use crate::screenshot::annotations::RECT;

/// The Windows toast's size, and its height without a second line.
const WIDTH: i32 = 340;
const HEIGHT: i32 = 76;
const SHORT_HEIGHT: i32 = 46;
/// Cards waiting at once.
const CAPACITY: usize = 16;
/// How often a shown card is checked: its time, its elapsed text and newer cards.
const TICK: Duration = Duration::from_millis(100);
/// The primary button, as X11 numbers it.
const BUTTON_LEFT: u8 = 1;
/// The cursor font's hand (`X11/cursorfont.h`).
const GLYPH_HAND: u16 = 60;

/// One card to show.
pub(super) struct Card {
  pub(super) request: NotificationRequest,
  pub(super) duration: Duration,
  pub(super) position: NotificationPosition,
}

impl Card {
  /// `request` as `config` has notifications shown.
  pub(super) fn new(request: NotificationRequest, config: &crate::config::Config) -> Self {
    Self {
      request,
      duration: Duration::from_millis(config.notification_duration_ms),
      position: NotificationPosition::from_config(&config.notification_position),
    }
  }
}

static SENDER: Mutex<Option<SyncSender<Card>>> = Mutex::new(None);

/// Queues `card` for the card thread, which the first one starts.
pub(super) fn show(card: Card) -> Result<()> {
  let mut sender = SENDER.lock().unwrap_or_else(|error| error.into_inner());
  let card = match sender.as_ref() {
    Some(queue) => match queue.try_send(card) {
      Ok(()) => return Ok(()),
      Err(TrySendError::Full(_)) => return Err(anyhow!("Too many notifications at once")),
      // The thread ended: start another.
      Err(TrySendError::Disconnected(card)) => card,
    },
    None => card,
  };
  let (next, cards) = sync_channel(CAPACITY);
  std::thread::Builder::new()
    .name("flinch-notification-cards".into())
    .spawn(move || run(&cards))
    .context("Cannot start the notification cards")?;
  next
    .try_send(card)
    .map_err(|error| anyhow!("The notification card was not taken: {error}"))?;
  *sender = Some(next);
  Ok(())
}

/// The card on screen and the ones waiting for their turn.
#[derive(Default)]
struct Deck {
  waiting: VecDeque<Card>,
  shown: Option<Card>,
  /// When the shown card goes; `None` for one that waits for its work.
  until: Option<Instant>,
}

impl Deck {
  /// Adds a card. Past the limit the oldest routine one makes room, before any failure does.
  fn add(&mut self, card: Card) {
    if self.waiting.len() >= CAPACITY {
      let index = self
        .waiting
        .iter()
        .position(|card| !card.request.critical)
        .unwrap_or(0);
      if let Some(dropped) = self.waiting.remove(index) {
        tracing::warn!(title = %dropped.request.title, "Too many notifications; one was dropped");
      }
    }
    self.waiting.push_back(card);
  }

  /// Takes the shown card down when it is over and puts the next one up. True when the screen
  /// must change.
  fn advance(&mut self, now: Instant) -> bool {
    let mut changed = false;
    if let Some(card) = &self.shown {
      let processing = card.request.processing.is_some();
      let obsolete = card.request.is_obsolete();
      let yields = processing
        && self
          .waiting
          .iter()
          .any(|next| next.request.processing.is_none() && !next.request.is_obsolete());
      if obsolete || yields || self.until.is_some_and(|until| now >= until) {
        let card = self.shown.take();
        // It comes back, its time still running, once the others were seen.
        self.waiting.extend(card.filter(|_| yields && !obsolete));
        changed = true;
      }
    }
    if self.shown.is_none() {
      self.waiting.retain(|card| !card.request.is_obsolete());
      // A processing card would only make way again for one that is not.
      let next = self
        .waiting
        .iter()
        .position(|card| card.request.processing.is_none())
        .unwrap_or(0);
      if let Some(card) = self.waiting.remove(next) {
        self.until = card
          .request
          .processing
          .is_none()
          .then(|| now + card.duration);
        self.shown = Some(card);
        changed = true;
      }
    }
    changed
  }

  fn idle(&self) -> bool {
    self.shown.is_none() && self.waiting.is_empty()
  }
}

/// The card thread: waits for cards without waking while none shows.
fn run(cards: &Receiver<Card>) {
  let mut deck = Deck::default();
  let mut kit = None;
  let mut window: Option<CardWindow> = None;
  loop {
    if deck.idle() {
      match cards.recv() {
        Ok(card) => deck.add(card),
        Err(_) => return,
      }
    }
    loop {
      match cards.try_recv() {
        Ok(card) => deck.add(card),
        Err(TryRecvError::Empty) => break,
        Err(TryRecvError::Disconnected) => return,
      }
    }
    if deck.advance(Instant::now()) {
      // The old card goes before the next one shows.
      window = None;
      if let Some(card) = &deck.shown {
        match CardWindow::open(card, &mut kit) {
          Ok(shown) => window = Some(shown),
          Err(error) => {
            tracing::error!(
              error = %format!("{error:#}"),
              title = %card.request.title,
              body = %card.request.body,
              "Cannot show a notification"
            );
            deck.shown = None;
          },
        }
      }
    }
    let (Some(shown), Some(card)) = (&mut window, &mut deck.shown) else {
      continue;
    };
    match shown.follow(&card.request, &mut kit) {
      Ok(false) => {},
      Ok(true) => {
        // Processing feedback stays until its work completes.
        if card.request.processing.is_none() {
          if let Some(ClickAction::OpenFolder(path)) = card.request.click_action.take() {
            super::manager::open_folder(path);
          }
          deck.shown = None;
          window = None;
        }
      },
      Err(error) => {
        tracing::warn!(error = %format!("{error:#}"), "A notification lost the X display");
        deck.shown = None;
        window = None;
      },
    }
  }
}

/// A card on screen: an unmanaged window above the others. Its connection closes with it, which
/// takes the window down.
struct CardWindow {
  connection: RustConnection,
  depth: u8,
  window: Window,
  gc: Gcontext,
  size: (i32, i32),
  /// The second line as painted.
  body: String,
  pixels: Vec<u8>,
}

impl CardWindow {
  fn open(card: &Card, kit: &mut Option<canvas::Kit>) -> Result<Self> {
    let body = body(&card.request);
    let (pixels, size) = paint(&card.request, &body, kit_of(kit)?)?;
    let (connection, number) = x11rb::connect(None).context("Cannot connect to the X display")?;
    x11_window::require_shapes(&connection)?;
    let screen = connection
      .setup()
      .roots
      .get(number)
      .ok_or_else(|| anyhow!("The X display has no screen {number}"))?;
    let (root, depth, visual) = (screen.root, screen.root_depth, screen.root_visual);
    let whole = (
      0,
      0,
      i32::from(screen.width_in_pixels),
      i32::from(screen.height_in_pixels),
    );
    let monitors = crate::monitors::list_monitors();
    let monitor = monitors
      .iter()
      .find(|monitor| monitor.is_primary)
      .or(monitors.first())
      .map_or(whole, |monitor| {
        (
          monitor.x,
          monitor.y,
          monitor.width as i32,
          monitor.height as i32,
        )
      });
    let (x, y) = card.position.place(monitor, size);
    let [hand] = x11_window::font_cursors(&connection, [GLYPH_HAND])?;
    let window = connection.generate_id()?;
    connection.create_window(
      depth,
      window,
      root,
      x as i16,
      y as i16,
      size.0 as u16,
      size.1 as u16,
      0,
      WindowClass::INPUT_OUTPUT,
      visual,
      &CreateWindowAux::new()
        .override_redirect(1)
        .background_pixel(0)
        .cursor(hand)
        .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
    )?;
    let gc = connection.generate_id()?;
    connection.create_gc(gc, root, &CreateGCAux::new())?;
    x11_window::cut_to_shape(&connection, window, &pixels, size)?;
    connection
      .map_window(window)?
      .check()
      .context("Cannot show the notification card")?;
    let card = Self {
      connection,
      depth,
      window,
      gc,
      size,
      body,
      pixels,
    };
    card.show()?;
    Ok(card)
  }

  fn show(&self) -> Result<()> {
    x11_window::show_pixels(
      &self.connection,
      self.window,
      self.gc,
      self.depth,
      &self.pixels,
      self.size,
    )
  }

  /// Keeps the card's text current and above other windows for one tick; true once clicked.
  fn follow(
    &mut self,
    request: &NotificationRequest,
    kit: &mut Option<canvas::Kit>,
  ) -> Result<bool> {
    let body = body(request);
    if body != self.body {
      // The height stays: a processing card always has its second line.
      let (pixels, size) = paint(request, &body, kit_of(kit)?)?;
      if size == self.size {
        self.pixels = pixels;
        self.show()?;
      }
      self.body = body;
    }
    self.connection.configure_window(
      self.window,
      &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;
    x11_window::wait(&self.connection, TICK)?;
    let mut clicked = false;
    while let Some(event) = self.connection.poll_for_event()? {
      match event {
        Event::Expose(_) => self.show()?,
        Event::ButtonPress(press) if press.detail == BUTTON_LEFT => clicked = true,
        Event::Error(error) => {
          tracing::warn!(?error, "The X display refused a notification request");
        },
        _ => {},
      }
    }
    Ok(clicked)
  }
}

fn kit_of(kit: &mut Option<canvas::Kit>) -> Result<&mut canvas::Kit> {
  if kit.is_none() {
    *kit = Some(canvas::Kit::new()?);
  }
  kit
    .as_mut()
    .ok_or_else(|| anyhow!("No fonts to paint with"))
}

fn body(request: &NotificationRequest) -> String {
  single_line(
    &request
      .processing
      .as_ref()
      .map_or_else(|| request.body.clone(), ProcessingFeedback::body),
  )
}

/// The card's pixels, premultiplied BGRA, and its size: the Windows toast's layout.
fn paint(
  request: &NotificationRequest,
  body: &str,
  kit: &mut canvas::Kit,
) -> Result<(Vec<u8>, (i32, i32))> {
  let details = !body.trim().is_empty();
  let height = if details { HEIGHT } else { SHORT_HEIGHT };
  let mut pixels = vec![0u8; WIDTH as usize * height as usize * 4];
  let mut surface = skia_safe::surfaces::wrap_pixels(
    &canvas::image_info(WIDTH, height),
    &mut pixels,
    WIDTH as usize * 4,
    None,
  )
  .ok_or_else(|| anyhow!("Cannot draw into the notification card"))?;
  let mut painter = canvas::SkiaCanvas {
    canvas: surface.canvas(),
    kit,
  };
  painter.panel(RECT {
    left: 0,
    top: 0,
    right: WIDTH,
    bottom: height,
  })?;
  let line = |top: i32, bottom: i32| RECT {
    left: 76,
    top,
    right: WIDTH - 18,
    bottom,
  };
  let title = if details { line(14, 36) } else { line(12, 34) };
  painter.text(
    title,
    &single_line(&request.title),
    TextStyle::TITLE,
    palette::TEXT,
  )?;
  if details {
    painter.text(
      line(40, 62),
      body,
      TextStyle::DETAILS,
      palette::SECONDARY_TEXT,
    )?;
  }
  let logo;
  let picture = match &request.thumbnail {
    Some(thumbnail) => thumbnail,
    None => {
      logo = self::logo()?;
      &logo
    },
  };
  draw_picture(painter.canvas, picture, height)?;
  drop(surface);
  Ok((pixels, (WIDTH, height)))
}

fn logo() -> Result<ThumbnailImage> {
  let logo = image::load_from_memory(include_bytes!(
    "../../../icons/Square44x44Logo.targetsize-48_altform-unplated.png"
  ))
  .context("Decode notification logo")?
  .into_rgba8();
  Ok(ThumbnailImage {
    width: logo.width(),
    height: logo.height(),
    rgba: logo.into_raw(),
  })
}

/// The middle square of `picture` at the card's left.
fn draw_picture(target: &skia_safe::Canvas, picture: &ThumbnailImage, height: i32) -> Result<()> {
  let (width, rows) = (picture.width as usize, picture.height as usize);
  if width == 0 || rows == 0 || picture.rgba.len() != width * rows * 4 {
    return Err(anyhow!("The notification picture does not match its size"));
  }
  let image = skia_safe::images::raster_from_data(
    &skia_safe::ImageInfo::new(
      (picture.width as i32, picture.height as i32),
      skia_safe::ColorType::RGBA8888,
      skia_safe::AlphaType::Unpremul,
      None,
    ),
    skia_safe::Data::new_copy(&picture.rgba),
    width * 4,
  )
  .ok_or_else(|| anyhow!("Cannot read the notification picture"))?;
  let side = width.min(rows) as f32;
  let source = skia_safe::Rect::from_xywh(
    (width as f32 - side) / 2.0,
    (rows as f32 - side) / 2.0,
    side,
    side,
  );
  let size = if height == HEIGHT { 48.0 } else { 30.0 };
  target.draw_image_rect_with_sampling_options(
    &image,
    Some((&source, skia_safe::canvas::SrcRectConstraint::Strict)),
    skia_safe::Rect::from_xywh(
      16.0 + (48.0 - size) / 2.0,
      (height as f32 - size) / 2.0,
      size,
      size,
    ),
    skia_safe::SamplingOptions::new(skia_safe::FilterMode::Linear, skia_safe::MipmapMode::Linear),
    &skia_safe::Paint::default(),
  );
  Ok(())
}

#[cfg(test)]
#[path = "card_linux_tests.rs"]
mod tests;
