//! Pin to Screen on macOS. Each pin is a Slint window of its own (`PinWindow`), as the Windows pin
//! is a layered window of its own, and behaves as the Windows one does:
//!
//! - It opens where the screenshot was selected, or centered on the pointer's display for a saved
//!   one, without taking the keyboard from the app in front, and floats above other windows.
//! - It shows the screenshot at one capture pixel per screen pixel, with a thin outline and the
//!   system's window shadow, the image scaled to its zoom the Linux pin's way (`pixels::scale`).
//! - The wheel zooms around the pointer through the Windows steps; ⌘+wheel changes the opacity,
//!   of the window and its shadow. The zoom or opacity label shows and fades as on Windows.
//! - Right-click opens the Windows pin's menu as a native menu, ⌘C copies, Esc or a double-click
//!   closes, the arrow keys move the pin by a pixel (ten with Shift), and a drag moves it once the
//!   pointer travels a few points. A click-through pin lets clicks reach the app below until ⌘ is
//!   held over it.
//!
//! Zoom, opacity and moves apply at once. Pins live on the main thread, in memory only, while
//! Flinch runs, and at most `MAX_PINS` at once.

#[path = "actions.rs"]
mod actions;
#[path = "pixels.rs"]
mod pixels;
#[path = "steps.rs"]
mod steps;

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use flinch_settings::slint::{
  self, ComponentHandle, LogicalPosition, LogicalSize, Rgba8Pixel, SharedPixelBuffer, SharedString,
  platform::Key,
};
use flinch_settings::ui::PinWindow;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
  NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem, NSWindow,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use crate::app::context::AppHandle;
use actions::report;
pub(crate) use actions::{MAX_PINS, PinImage, Placement};
use steps::{OPACITIES, ZOOMS};

/// A press becomes a move once the pointer travels this far, in points.
const DRAG_THRESHOLD: f64 = 3.0;
/// A trackpad's continuous scroll adds up to a wheel notch every this many points.
const NOTCH: f64 = 15.0;
/// How often labels fade and click-through pins check for ⌘ while either needs it.
const TICK: Duration = Duration::from_millis(16);

/// The menu's rows, as the Windows menu lists them; `None` is a separator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
  Copy,
  Save,
  OriginalSize,
  ClickThrough,
  Close,
  CloseAll,
}

const MENU: [Option<Command>; 7] = [
  Some(Command::Copy),
  Some(Command::Save),
  Some(Command::OriginalSize),
  Some(Command::ClickThrough),
  None,
  Some(Command::Close),
  Some(Command::CloseAll),
];

impl Command {
  /// The row's label, and its key equivalent as macOS shows it (Copy with ⌘).
  fn row(self) -> (&'static str, &'static str, NSEventModifierFlags) {
    match self {
      Self::Copy => ("pin_copy", "c", NSEventModifierFlags::Command),
      Self::Save => ("pin_save", "", NSEventModifierFlags::empty()),
      Self::OriginalSize => ("pin_original_size", "", NSEventModifierFlags::empty()),
      Self::ClickThrough => ("pin_click_through_macos", "", NSEventModifierFlags::empty()),
      Self::Close => ("pin_close", "\u{1b}", NSEventModifierFlags::empty()),
      Self::CloseAll => ("pin_close_all", "", NSEventModifierFlags::empty()),
    }
  }
}

/// A press of the primary button over a pin: where the pointer and the window were, in AppKit
/// screen points, and whether it has become a move.
struct Press {
  pointer: NSPoint,
  origin: NSPoint,
  moving: bool,
}

struct Pin {
  id: u64,
  app: AppHandle,
  lang: String,
  image: PinImage,
  window: PinWindow,
  /// Set once the native window exists, on the event loop's next turn after showing.
  native: Option<Retained<NSWindow>>,
  /// Screen pixels per point where the pin is.
  scale: f64,
  zoom: usize,
  opacity: usize,
  label: Option<Instant>,
  press: Option<Press>,
  /// Scrolled points not yet adding up to a notch.
  scrolled: f64,
  click_through: bool,
  /// A click-through pin taken back while ⌘ is held over it.
  grabbed: bool,
}

thread_local! {
  static PINS: RefCell<Vec<Pin>> = const { RefCell::new(Vec::new()) };
  static NEXT_ID: Cell<u64> = const { Cell::new(0) };
  static TICKER: slint::Timer = slint::Timer::default();
}

/// Pins an image. A failure is reported to the user; the pin simply does not appear.
pub(crate) fn open(app: &AppHandle, image: PinImage, placement: Placement) {
  let owner = app.clone();
  let opened = slint::invoke_from_event_loop(move || {
    if let Err(error) = open_now(&owner, image, placement) {
      tracing::error!(error = %format!("{error:#}"), "Cannot pin the screenshot");
      report(&owner, "notification_error_pin");
    }
  });
  if let Err(error) = opened {
    tracing::error!(%error, "Cannot pin the screenshot");
    report(app, "notification_error_pin");
  }
}

fn open_now(app: &AppHandle, image: PinImage, placement: Placement) -> Result<()> {
  if PINS.with_borrow(Vec::len) >= MAX_PINS {
    tracing::warn!("Pin limit reached");
    report(app, "notification_error_pin_limit");
    return Ok(());
  }
  let id = NEXT_ID.replace(NEXT_ID.get() + 1);
  let zoom = steps::opening_zoom(image.width, image.height, 0);
  let window = PinWindow::new().map_err(|error| anyhow!("Cannot create the pin: {error}"))?;
  window.set_outline(slint::Color::from_argb_u8(
    pixels::OUTLINE_ALPHA,
    pixels::OUTLINE_GRAY,
    pixels::OUTLINE_GRAY,
    pixels::OUTLINE_GRAY,
  ));
  window.set_surface(color(crate::overlay::palette::SURFACE));
  window.set_text_color(color(crate::overlay::palette::TEXT));
  let (width, height) = steps::scaled_size(image.width, image.height, ZOOMS[zoom]);
  // Where the image's top-left corner goes, in global points.
  let corner = match placement {
    Placement::At(x, y) => {
      let scale = crate::monitors::current_scale().map_err(|error| anyhow!(error))?;
      (f64::from(x) / scale, f64::from(y) / scale)
    },
    Placement::Centered => centered(width, height),
  };
  let scale = crate::monitors::backing_scale_at(corner);
  let size = framed(width, height, scale);
  window
    .window()
    .set_size(LogicalSize::new(size.width as f32, size.height as f32));
  // The outline sits around the image, so the window starts one pixel up and to the left.
  window.window().set_position(LogicalPosition::new(
    (corner.0 - 1.0 / scale) as f32,
    (corner.1 - 1.0 / scale) as f32,
  ));
  window.set_image(zoomed(&image, zoom));
  connect(&window, id);
  window
    .show()
    .map_err(|error| anyhow!("Cannot show the pin: {error}"))?;
  PINS.with_borrow_mut(|pins| {
    pins.push(Pin {
      id,
      app: app.clone(),
      lang: crate::i18n::get_lang(app),
      image,
      window: window.clone_strong(),
      native: None,
      scale,
      zoom,
      opacity: OPACITIES.len() - 1,
      label: None,
      press: None,
      scrolled: 0.0,
      click_through: false,
      grabbed: false,
    })
  });
  attach(&window, id);
  Ok(())
}

/// Takes the native window once it exists: the system's shadow, and the sizes measured on the
/// display it opened on.
fn attach(window: &PinWindow, id: u64) {
  use flinch_settings::slint::winit_030::WinitWindowAccessor;
  let window = window.as_weak();
  let attaching = slint::spawn_local(async move {
    let Some(window) = window.upgrade() else {
      return;
    };
    let native = match window.window().winit_window().await {
      Ok(winit) => crate::app::platform::ns_window(&winit),
      Err(error) => Err(anyhow!("{error}")),
    };
    match native {
      Ok(native) => {
        native.setHasShadow(true);
        native.setOpaque(false);
        with_pin(id, |pin| {
          pin.scale = f64::from(pin.window.window().scale_factor());
          pin.native = Some(native);
          resize(pin, None);
        });
      },
      Err(error) => {
        tracing::warn!(error = %format!("{error:#}"), "The pin has no native window to style")
      },
    }
  });
  if let Err(error) = attaching {
    tracing::warn!(%error, "Cannot style the pin's window");
  }
}

fn connect(window: &PinWindow, id: u64) {
  window.on_pressed(move |_, _| {
    with_pin(id, |pin| {
      if let Some(native) = &pin.native {
        pin.press = Some(Press {
          pointer: NSEvent::mouseLocation(),
          origin: native.frame().origin,
          moving: false,
        });
      }
    });
  });
  window.on_dragged(move || {
    with_pin(id, follow_drag);
  });
  window.on_released(move || {
    with_pin(id, |pin| pin.press = None);
  });
  window.on_double_clicked(move || close(id));
  window.on_menu(move |x, y| show_menu(id, (f64::from(x), f64::from(y))));
  window.on_scrolled(move |delta, command, x, y| {
    with_pin(id, |pin| {
      scrolled(pin, f64::from(delta), command, (f64::from(x), f64::from(y)))
    })
    .is_some()
  });
  window.on_key(move |text, command, shift| key(id, &text, command, shift));
}

fn with_pin<T>(id: u64, act: impl FnOnce(&mut Pin) -> T) -> Option<T> {
  PINS.with_borrow_mut(|pins| pins.iter_mut().find(|pin| pin.id == id).map(act))
}

fn color(rgb: [u8; 3]) -> slint::Color {
  slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2])
}

/// The top-left corner, in global points, that centers an image of `width` x `height` pixels on
/// the pointer's display.
fn centered(width: u32, height: u32) -> (f64, f64) {
  let Some(display) =
    crate::monitors::monitor_under_cursor().or_else(crate::monitors::get_primary_monitor)
  else {
    return (0.0, 0.0);
  };
  let (left, top) = (f64::from(display.logical_x), f64::from(display.logical_y));
  let middle = (
    left + f64::from(display.logical_width) / 2.0,
    top + f64::from(display.logical_height) / 2.0,
  );
  let scale = crate::monitors::backing_scale_at(middle);
  (
    (middle.0 - f64::from(width) / scale / 2.0).max(left),
    (middle.1 - f64::from(height) / scale / 2.0).max(top),
  )
}

/// The window's size in points for an image of `width` x `height` pixels: one screen pixel each,
/// and a pixel of outline around it.
fn framed(width: u32, height: u32, scale: f64) -> NSSize {
  NSSize::new(f64::from(width + 2) / scale, f64::from(height + 2) / scale)
}

/// The image at a zoom step, scaled the Linux pin's way.
fn zoomed(image: &PinImage, zoom: usize) -> slint::Image {
  let (width, height) = steps::scaled_size(image.width, image.height, ZOOMS[zoom]);
  let pixels = pixels::scale(&image.rgba, image.width, image.height, width, height);
  slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
    &pixels, width, height,
  ))
}

/// Sizes the window to the pin's zoom, keeping `anchor` (points from the window's top-left)
/// where it is, or the top-left corner without one.
fn resize(pin: &mut Pin, anchor: Option<(f64, f64)>) {
  let Some(native) = &pin.native else {
    return;
  };
  let (width, height) = steps::scaled_size(pin.image.width, pin.image.height, ZOOMS[pin.zoom]);
  let size = framed(width, height, pin.scale);
  let frame = native.frame();
  let (ax, ay) = anchor.unwrap_or((0.0, 0.0));
  let ratio = (
    size.width / frame.size.width.max(1.0),
    size.height / frame.size.height.max(1.0),
  );
  // AppKit frames grow up from their bottom-left corner.
  let top = frame.origin.y + frame.size.height;
  let new_top = top - ay + ay * ratio.1;
  let origin = NSPoint::new(frame.origin.x + ax - ax * ratio.0, new_top - size.height);
  native.setFrame_display(NSRect::new(origin, size), true);
  native.invalidateShadow();
}

fn set_zoom(pin: &mut Pin, zoom: usize, anchor: Option<(f64, f64)>) {
  if zoom == pin.zoom {
    return;
  }
  pin.zoom = zoom;
  pin.window.set_image(zoomed(&pin.image, zoom));
  resize(pin, anchor);
  show_label(pin, (ZOOMS[zoom] * 100.0).round() as u32);
}

fn set_opacity(pin: &mut Pin, opacity: usize, label: bool) {
  pin.opacity = opacity;
  if let Some(native) = &pin.native {
    native.setAlphaValue(f64::from(OPACITIES[opacity]) / 100.0);
  }
  if label {
    show_label(pin, OPACITIES[opacity].into());
  }
}

fn show_label(pin: &mut Pin, percent: u32) {
  pin
    .window
    .set_label(SharedString::from(format!("{percent}%")));
  pin.window.set_label_opacity(1.0);
  pin.label = Some(Instant::now());
  tick_while_needed();
}

fn follow_drag(pin: &mut Pin) {
  let (Some(native), Some(press)) = (&pin.native, &mut pin.press) else {
    return;
  };
  let pointer = NSEvent::mouseLocation();
  let moved = (pointer.x - press.pointer.x, pointer.y - press.pointer.y);
  if !press.moving && moved.0.abs() <= DRAG_THRESHOLD && moved.1.abs() <= DRAG_THRESHOLD {
    return;
  }
  press.moving = true;
  native.setFrameOrigin(NSPoint::new(
    press.origin.x + moved.0,
    press.origin.y + moved.1,
  ));
}

/// The wheel zooms around the pointer; with ⌘ it changes the opacity. Whole notches only, as a
/// trackpad's scroll adds up to them.
fn scrolled(pin: &mut Pin, delta: f64, command: bool, at: (f64, f64)) {
  pin.scrolled += delta / NOTCH;
  let notches = pin.scrolled.trunc();
  pin.scrolled -= notches;
  let notches = notches as i32;
  if notches == 0 {
    return;
  }
  if command {
    let opacity = steps::opacity_after(pin.opacity, notches);
    if opacity != pin.opacity {
      set_opacity(pin, opacity, true);
    }
  } else {
    let zoom = steps::zoom_after(pin.zoom, notches, pin.image.width, pin.image.height, 0);
    set_zoom(pin, zoom, Some(at));
  }
}

fn key(id: u64, text: &str, command: bool, shift: bool) -> bool {
  let is = |key: Key| text == SharedString::from(key).as_str();
  if is(Key::Escape) {
    close(id);
  } else if command && text.eq_ignore_ascii_case("c") {
    run(id, Command::Copy);
  } else if is(Key::Menu) || (shift && is(Key::F10)) {
    show_menu(id, (0.0, 0.0));
  } else {
    let step = if shift { 10.0 } else { 1.0 };
    let direction = if is(Key::LeftArrow) {
      (-1.0, 0.0)
    } else if is(Key::RightArrow) {
      (1.0, 0.0)
    } else if is(Key::UpArrow) {
      (0.0, 1.0)
    } else if is(Key::DownArrow) {
      (0.0, -1.0)
    } else {
      return false;
    };
    with_pin(id, |pin| {
      if let Some(native) = &pin.native {
        let origin = native.frame().origin;
        // Screen pixels, as on Windows; AppKit's y grows up.
        native.setFrameOrigin(NSPoint::new(
          origin.x + direction.0 * step / pin.scale,
          origin.y + direction.1 * step / pin.scale,
        ));
      }
    });
  }
  true
}

/// Opens the pin's menu at `at` (points from the window's top-left) and runs the chosen row.
fn show_menu(id: u64, at: (f64, f64)) {
  let Some(main) = MainThreadMarker::new() else {
    return;
  };
  let Some((native, lang, click_through)) = with_pin(id, |pin| {
    pin.press = None;
    pin
      .native
      .clone()
      .map(|native| (native, pin.lang.clone(), pin.click_through))
  })
  .flatten() else {
    return;
  };
  let menu = match build_menu(main, &lang, click_through) {
    Ok(menu) => menu,
    Err(error) => {
      tracing::error!(error = %format!("{error:#}"), "Cannot build the pin's menu");
      return;
    },
  };
  let Some(view) = native.contentView() else {
    return;
  };
  let location = if view.isFlipped() {
    NSPoint::new(at.0, at.1)
  } else {
    NSPoint::new(at.0, view.frame().size.height - at.1)
  };
  // Modal: returns once a row is chosen or the menu is dismissed.
  menu
    .0
    .popUpMenuPositioningItem_atLocation_inView(None, location, Some(&view));
  if let Some(command) = MENU.iter().flatten().nth(menu.1.chosen()) {
    run(id, *command);
  }
}

/// The menu, and the target its rows report the chosen one to.
fn build_menu(
  main: MainThreadMarker,
  lang: &str,
  click_through: bool,
) -> Result<(Retained<NSMenu>, Retained<MenuTarget>)> {
  let target = MenuTarget::new(main);
  let receiver: &AnyObject = &target;
  let menu = NSMenu::new(main);
  menu.setAutoenablesItems(false);
  let mut index = 0;
  for row in MENU {
    let Some(command) = row else {
      menu.addItem(&NSMenuItem::separatorItem(main));
      continue;
    };
    let (label, key, modifiers) = command.row();
    let label = crate::i18n::native_settings(lang, label).map_err(|error| anyhow!(error))?;
    // SAFETY: a new item with a selector the target implements.
    let item = unsafe {
      NSMenuItem::initWithTitle_action_keyEquivalent(
        main.alloc(),
        &NSString::from_str(&label),
        Some(sel!(choose:)),
        &NSString::from_str(key),
      )
    };
    item.setKeyEquivalentModifierMask(modifiers);
    item.setTag(index);
    // SAFETY: the target outlives the menu, which is only shown while both are held.
    unsafe { item.setTarget(Some(receiver)) };
    if command == Command::ClickThrough && click_through {
      item.setState(NSControlStateValueOn);
    }
    menu.addItem(&item);
    index += 1;
  }
  Ok((menu, target))
}

fn run(id: u64, command: Command) {
  tracing::debug!(id, ?command, "Pin command");
  match command {
    Command::Copy | Command::Save => {
      with_pin(id, |pin| {
        drop(if command == Command::Copy {
          actions::copy(&pin.app, &pin.image)
        } else {
          actions::save(&pin.app, &pin.image)
        })
      });
    },
    Command::OriginalSize => {
      with_pin(id, |pin| {
        // 1:1, or the largest step below it that fits for an enormous image.
        let zoom = steps::opening_zoom(pin.image.width, pin.image.height, 0);
        set_zoom(pin, zoom, None);
        let opaque = OPACITIES.len() - 1;
        if pin.opacity != opaque {
          set_opacity(pin, opaque, false);
        }
      });
    },
    Command::ClickThrough => {
      with_pin(id, |pin| {
        pin.click_through = !pin.click_through;
        pin.grabbed = false;
        if let Some(native) = &pin.native {
          native.setIgnoresMouseEvents(pin.click_through);
        }
      });
      tick_while_needed();
    },
    Command::Close => close(id),
    Command::CloseAll => {
      let pins = PINS.with_borrow_mut(std::mem::take);
      dismiss(pins);
    },
  }
}

fn close(id: u64) {
  let closed = PINS.with_borrow_mut(|pins| {
    pins
      .iter()
      .position(|pin| pin.id == id)
      .map(|index| vec![pins.remove(index)])
      .unwrap_or_default()
  });
  dismiss(closed);
}

/// Hides pins at once and lets them go on the next turn, outside the input that closed them.
fn dismiss(pins: Vec<Pin>) {
  if pins.is_empty() {
    return;
  }
  for pin in &pins {
    if let Err(error) = pin.window.hide() {
      tracing::warn!(%error, "Cannot hide the pin");
    }
  }
  slint::Timer::single_shot(Duration::ZERO, move || drop(pins));
}

/// Runs the tick while a label fades or a pin lets clicks through.
fn tick_while_needed() {
  TICKER.with(|ticker| {
    if !ticker.running() {
      ticker.start(slint::TimerMode::Repeated, TICK, tick);
    }
  });
}

fn tick() {
  let command = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command);
  let pointer = NSEvent::mouseLocation();
  let busy = PINS.with_borrow_mut(|pins| {
    let mut busy = false;
    for pin in pins.iter_mut() {
      if let Some(since) = pin.label {
        match steps::label_alpha(since.elapsed()) {
          Some(alpha) => {
            pin.window.set_label_opacity(alpha);
            busy = true;
          },
          None => {
            pin.window.set_label_opacity(0.0);
            pin.label = None;
          },
        }
      }
      if pin.click_through {
        busy = true;
        if let Some(native) = &pin.native {
          let frame = native.frame();
          let over = (frame.origin.x..frame.origin.x + frame.size.width).contains(&pointer.x)
            && (frame.origin.y..frame.origin.y + frame.size.height).contains(&pointer.y);
          // Held while a move it started goes on.
          let grab = (command && over) || pin.press.as_ref().is_some_and(|press| press.moving);
          if grab != pin.grabbed {
            pin.grabbed = grab;
            native.setIgnoresMouseEvents(!grab);
          }
        }
      }
    }
    busy
  });
  if !busy {
    TICKER.with(slint::Timer::stop);
  }
}

/// The menu rows' target: records which row was chosen while the modal menu runs.
struct MenuTargetIvars {
  chosen: Cell<isize>,
}

define_class!(
  #[unsafe(super(NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "FlinchPinMenuTarget"]
  #[ivars = MenuTargetIvars]
  struct MenuTarget;

  impl MenuTarget {
    #[unsafe(method(choose:))]
    fn choose(&self, item: &NSMenuItem) {
      self.ivars().chosen.set(item.tag());
    }
  }
);

impl MenuTarget {
  fn new(main: MainThreadMarker) -> Retained<Self> {
    let this = main.alloc::<Self>().set_ivars(MenuTargetIvars {
      chosen: Cell::new(-1),
    });
    // SAFETY: NSObject's designated initializer.
    unsafe { msg_send![super(this), init] }
  }

  /// The chosen row's index among the menu's commands; past them when none was chosen.
  fn chosen(&self) -> usize {
    usize::try_from(self.ivars().chosen.get()).unwrap_or(usize::MAX)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_menu_lists_the_windows_rows_in_order() {
    let rows: Vec<_> = MENU
      .iter()
      .map(|row| row.map(|command| command.row().0))
      .collect();
    assert_eq!(
      rows,
      [
        Some("pin_copy"),
        Some("pin_save"),
        Some("pin_original_size"),
        Some("pin_click_through_macos"),
        None,
        Some("pin_close"),
        Some("pin_close_all"),
      ]
    );
  }

  #[test]
  fn a_pin_window_has_a_pixel_of_outline_around_its_image() {
    let size = framed(200, 100, 2.0);
    assert_eq!((size.width, size.height), (101.0, 51.0));
  }
}
