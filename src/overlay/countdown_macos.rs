//! The Capture Delay countdown pill on macOS, as the Windows pill shows it: the same size,
//! padding and label, top center of the pointer's display, `EDGE_GAP` below the menu bar (and the
//! notch, which sits in it). It is a panel that never takes focus or input (`panel_macos.rs`), so
//! a menu or tooltip opened during the wait stays open. Recordings leave Flinch's windows out, and
//! the pill is gone before a screenshot is taken: closing it waits for AppKit.
//!
//! The countdown runs on a blocking thread; the pill lives on the main thread, where AppKit
//! windows do, and each call waits for the main thread's answer.

use std::cell::RefCell;
use std::time::Duration;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSEvent, NSPanel, NSScreen};
use objc2_foundation::NSSize;

use crate::error::ErrorExt;
use crate::overlay::panel_macos::{self as panel, PictureView};
use crate::overlay::recording_bar::{MeasureText, ToolbarCanvas};
use crate::overlay::skia_canvas::Kit;
use crate::overlay::text_style::TextStyle;
use crate::screenshot::annotations::RECT;

/// The Windows pill's height, padding and distance from the top, in points.
const HEIGHT: i32 = 38;
const PADDING_X: f32 = 16.0;
const EDGE_GAP: f64 = 24.0;
/// The label's inset from the pill's top and bottom, as on Windows.
const TEXT_INSET: i32 = 9;
/// How long a call waits for the main thread before giving up on the pill.
const MAIN_WAIT: Duration = Duration::from_secs(2);

thread_local! {
  /// The pill while a countdown shows it.
  static PILL: RefCell<Option<Shown>> = const { RefCell::new(None) };
}

struct Shown {
  panel: Retained<NSPanel>,
  view: Retained<PictureView>,
  kit: Kit,
  /// Where the pill centers: the display's middle and the top it hangs from, in global points.
  anchor: (f64, f64),
}

pub(crate) struct Pill {
  template: String,
}

impl Pill {
  pub(crate) fn new(lang: &str) -> Result<Self, String> {
    Ok(Self {
      template: crate::i18n::native_settings(lang, "capture_delay_countdown")?,
    })
  }
}

impl crate::capture_delay::Presenter for Pill {
  fn show(&mut self, remaining: u32) -> Result<(), String> {
    let text = self.template.replace("{value}", &remaining.to_string());
    on_main(move |main| show(main, &text).map_err(|error| error.to_rich_string()))?
  }
}

impl Drop for Pill {
  fn drop(&mut self) {
    if let Err(error) = on_main(|_| close()) {
      tracing::warn!(operation = "capture_delay", %error, "Countdown pill was not closed");
    }
  }
}

/// Runs `work` on the main thread and waits for it, or runs it here when already there.
fn on_main<T: Send + 'static>(
  work: impl FnOnce(MainThreadMarker) -> T + Send + 'static,
) -> Result<T, String> {
  if let Some(main) = MainThreadMarker::new() {
    return Ok(work(main));
  }
  let (sender, receiver) = std::sync::mpsc::sync_channel(1);
  flinch_settings::slint::invoke_from_event_loop(move || {
    if let Some(main) = MainThreadMarker::new() {
      // The countdown may have stopped waiting; nothing is left to tell then.
      let _ = sender.send(work(main));
    }
  })
  .map_err(|error| format!("No event loop for the countdown pill: {error}"))?;
  receiver
    .recv_timeout(MAIN_WAIT)
    .map_err(|error| format!("The countdown pill did not answer: {error}"))
}

/// The pointer's display: the middle of its width, and the top of the space below its menu bar.
fn anchor(main: MainThreadMarker) -> (f64, f64) {
  let pointer = NSEvent::mouseLocation();
  let screens = NSScreen::screens(main);
  let screen = screens
    .iter()
    .find(|screen| {
      let frame = screen.frame();
      pointer.x >= frame.origin.x
        && pointer.x < frame.origin.x + frame.size.width
        && pointer.y >= frame.origin.y
        && pointer.y < frame.origin.y + frame.size.height
    })
    .or_else(|| screens.firstObject());
  match screen {
    Some(screen) => {
      let (left, _, right, _) = panel::points(screen.frame());
      let (_, top, _, _) = panel::points(screen.visibleFrame());
      ((left + right) / 2.0, top)
    },
    None => (0.0, 0.0),
  }
}

fn show(main: MainThreadMarker, text: &str) -> anyhow::Result<()> {
  PILL.with_borrow_mut(|pill| {
    if pill.is_none() {
      let view = PictureView::new(main, NSSize::new(1.0, f64::from(HEIGHT)));
      let shown = panel::panel(main, panel::frame(0.0, 0.0, 1.0, f64::from(HEIGHT)), &view);
      shown.setIgnoresMouseEvents(true);
      *pill = Some(Shown {
        panel: shown,
        view,
        kit: Kit::new()?,
        anchor: anchor(main),
      });
    }
    let Some(shown) = pill.as_mut() else {
      return Ok(());
    };
    let text_width = shown.kit.measure_text(text, TextStyle::LABEL)?;
    let width = (text_width + PADDING_X * 2.0).ceil() as i32;
    let scale = shown.panel.backingScaleFactor().max(1.0);
    let image = panel::paint(&mut shown.kit, (width, HEIGHT), scale, |canvas, _| {
      canvas.panel(RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: HEIGHT,
      })?;
      let pad = PADDING_X.round() as i32;
      canvas.text(
        RECT {
          left: pad,
          top: TEXT_INSET,
          right: width - pad,
          bottom: HEIGHT - TEXT_INSET,
        },
        text,
        TextStyle::LABEL,
        crate::overlay::palette::TEXT,
      )
    })?;
    let (middle, top) = shown.anchor;
    let left = (middle - f64::from(width) / 2.0).round();
    shown.panel.setFrame_display(
      panel::frame(left, top + EDGE_GAP, f64::from(width), f64::from(HEIGHT)),
      true,
    );
    shown.view.show(image);
    shown.panel.orderFrontRegardless();
    Ok(())
  })
}

fn close() {
  if let Some(shown) = PILL.with_borrow_mut(Option::take) {
    shown.panel.close();
  }
}
