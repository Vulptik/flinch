//! macOS shell integration: Flinch as a menu bar app, its windows' frames and focus, overlay windows
//! over whole displays, the settings file and folder panels, and files, folders and links opened
//! through `open`, which hands them to Finder or the default app.
use std::path::PathBuf;

use anyhow::Context;

/// Flinch lives in the menu bar: started as an accessory app, it gets no Dock tile and no app
/// menu, as menu bar apps do.
pub(crate) fn event_loop() -> flinch_settings::slint::winit_030::EventLoopBuilder {
  use flinch_settings::slint::winit_030::{
    SlintEvent,
    winit::{
      event_loop::EventLoop,
      platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS},
    },
  };
  let mut builder = EventLoop::<SlintEvent>::with_user_event();
  builder.with_activation_policy(ActivationPolicy::Accessory);
  builder
}

/// Windows that keep the system frame (Settings, Recent Captures: see the Slint
/// `Interaction.native-frame`) draw their own content up to the top edge: the title bar is
/// transparent and untitled, so only the system's buttons, corners and shadow show. Frameless
/// windows (overlays, menus, dialogs) are left as they are.
pub(crate) fn window_attributes(
  attributes: flinch_settings::slint::winit_030::winit::window::WindowAttributes,
) -> flinch_settings::slint::winit_030::winit::window::WindowAttributes {
  use flinch_settings::slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
  let attributes = crate::app::tray_menu::window_attributes(attributes);
  if !attributes.decorations {
    return attributes;
  }
  attributes
    .with_titlebar_transparent(true)
    .with_title_hidden(true)
    .with_fullsize_content_view(true)
}

/// Brings Flinch forward with a window it just showed. A menu bar app is never frontmost on its
/// own, and Slint makes the native window only on the next event-loop turn, so the focus waits
/// for that turn. winit's own focus activates through a call macOS 14 ignores; `activate` is the
/// current one.
pub(crate) fn bring_forward<T: flinch_settings::slint::ComponentHandle + 'static>(
  window: flinch_settings::slint::Weak<T>,
) {
  use flinch_settings::slint::winit_030::WinitWindowAccessor;
  flinch_settings::slint::Timer::single_shot(std::time::Duration::ZERO, move || {
    let Some(window) = window.upgrade() else {
      return;
    };
    let Some(main) = objc2::MainThreadMarker::new() else {
      tracing::warn!("Cannot bring Flinch forward off the main thread");
      return;
    };
    objc2_app_kit::NSApplication::sharedApplication(main).activate();
    let focused = window
      .window()
      .with_winit_window(|window| window.focus_window());
    if focused.is_none() {
      tracing::warn!("The window to bring forward has no native window yet");
    }
  });
}

/// Where the system's buttons go on the framed windows (Settings, Recent Captures): across as a
/// unified title bar places them, and centered on the Slint header's middle line, 25 points down
/// (8 points of padding and half its 34), so the header lays out as on Windows. This moves the
/// buttons instead of adding a toolbar: a toolbar would take the header's clicks.
const BUTTONS_X: [f64; 3] = [19.0, 42.0, 65.0];
const BUTTONS_MIDDLE: f64 = 25.0;

/// The notification observer keeping a window's buttons in place.
type Observer =
  objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>;

thread_local! {
  /// The framed windows whose buttons are kept in place, by address: whether their zoom button is
  /// enabled, and the observer doing it.
  static PLACED: std::cell::RefCell<std::collections::HashMap<usize, (bool, Observer)>> =
    std::cell::RefCell::default();
}

/// Moves a framed window's buttons to the header's line, and back there whenever AppKit lays its
/// title bar out again (resizing, focus, full screen). Slint makes the native window on the next
/// event-loop turn, so this waits for it.
pub(crate) fn place_window_buttons<T: flinch_settings::slint::ComponentHandle + 'static>(
  window: flinch_settings::slint::Weak<T>,
) {
  use flinch_settings::slint::winit_030::WinitWindowAccessor;
  flinch_settings::slint::Timer::single_shot(std::time::Duration::ZERO, move || {
    let Some(window) = window.upgrade() else {
      return;
    };
    let placed = window
      .window()
      .with_winit_window(|window| ns_window(window).map(|window| keep_buttons_placed(&window)));
    match placed {
      Some(Ok(())) => {},
      Some(Err(error)) => tracing::warn!(%error, "Cannot place the window buttons"),
      None => tracing::warn!("The window to place the buttons of has no native window yet"),
    }
  });
}

fn keep_buttons_placed(window: &objc2::rc::Retained<objc2_app_kit::NSWindow>) {
  use objc2_app_kit::NSWindowButton;
  use objc2_foundation::{NSNotification, NSNotificationCenter};
  let key = objc2::rc::Retained::as_ptr(window) as usize;
  if let Some(zoom) = PLACED.with_borrow(|placed| placed.get(&key).map(|(zoom, _)| *zoom)) {
    place_buttons(window, zoom);
    return;
  }
  // winit turns the zoom button off directly rather than through the style mask, and AppKit
  // turns it back on when it lays the title bar out again, so its first state is kept.
  let zoom = window
    .standardWindowButton(NSWindowButton::ZoomButton)
    .is_some_and(|button| button.isEnabled());
  place_buttons(window, zoom);
  let weak = objc2::rc::Weak::from_retained(window);
  let block = block2::RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
    if let Some(window) = weak.load() {
      place_buttons(&window, zoom);
    }
  });
  // Every notification the window sends: AppKit may lay the title bar out on any of them.
  // SAFETY: AppKit posts a window's notifications on the main thread and, without a queue, the
  // block runs there, where the window lives; the object filter is that window.
  let observer = unsafe {
    NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
      None,
      Some(window.as_ref()),
      None,
      &block,
    )
  };
  PLACED.with_borrow_mut(|placed| {
    placed.insert(key, (zoom, observer));
  });
}

/// The buttons at `BUTTONS_X`, centered on `BUTTONS_MIDDLE`, in a title bar just tall enough to
/// hold them there, with the zoom button enabled as `zoom` says. A frame already in place is
/// left alone, and full screen keeps the system's.
fn place_buttons(window: &objc2_app_kit::NSWindow, zoom: bool) {
  use objc2_app_kit::{NSWindowButton, NSWindowStyleMask};
  use objc2_foundation::{NSPoint, NSRect};
  if window.styleMask().contains(NSWindowStyleMask::FullScreen) {
    return;
  }
  let buttons = [
    NSWindowButton::CloseButton,
    NSWindowButton::MiniaturizeButton,
    NSWindowButton::ZoomButton,
  ]
  .map(|button| window.standardWindowButton(button));
  // SAFETY: AppKit's own title bar views, read on the main thread the window lives on.
  let Some(titlebar) = buttons[0]
    .as_ref()
    .and_then(|close| unsafe { close.superview() })
  else {
    return;
  };
  // SAFETY: as above.
  let Some(container) = (unsafe { titlebar.superview() }) else {
    return;
  };
  // The container sits in the window's frame view, whose origin is the bottom-left corner.
  let height = 2.0 * BUTTONS_MIDDLE;
  let current = container.frame();
  let mut frame = current;
  frame.size.height = height;
  frame.origin.y = window.frame().size.height - height;
  if current != frame {
    container.setFrame(frame);
  }
  let bar = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
  if titlebar.frame() != bar {
    titlebar.setFrame(bar);
  }
  if let Some(button) = &buttons[2]
    && button.isEnabled() != zoom
  {
    button.setEnabled(zoom);
  }
  for (button, x) in buttons.iter().zip(BUTTONS_X) {
    let Some(button) = button else {
      continue;
    };
    let origin = NSPoint::new(x, (height - button.frame().size.height) / 2.0);
    if button.frame().origin != origin {
      button.setFrameOrigin(origin);
    }
  }
}

/// The AppKit window behind a winit window, on the main thread where AppKit windows live.
pub(crate) fn ns_window(
  window: &flinch_settings::slint::winit_030::winit::window::Window,
) -> anyhow::Result<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
  use flinch_settings::slint::winit_030::winit::raw_window_handle::{
    HasWindowHandle, RawWindowHandle,
  };
  objc2::MainThreadMarker::new().context("AppKit windows are used on the main thread")?;
  let RawWindowHandle::AppKit(handle) = window
    .window_handle()
    .context("The window has no native window")?
    .as_raw()
  else {
    anyhow::bail!("The native window is not an AppKit view");
  };
  // SAFETY: winit's AppKit handle is its window's live content view, used on the main thread.
  let view: &objc2_app_kit::NSView = unsafe { handle.ns_view.cast().as_ref() };
  view.window().context("The view has no window")
}

/// Puts an overlay window over a whole display, menu bar and Dock included: above every window, on
/// every Space (full-screen apps' too) and with the keyboard, as macOS screenshot tools' overlays
/// are. The app in front before gets the keyboard back when the overlays close (`return_focus`).
/// winit's own full screen would move it to a new Space with an animation. `display` is the
/// display's rectangle in points in the global display space (top-left origin, y down).
///
/// The window keeps its frame only with Flinch's winit patch (`vendor/winit/FLINCH-PATCH.md`):
/// upstream winit titles a frameless window for a moment to tell whether it is zoomed, and AppKit
/// then moves it below the menu bar.
pub(crate) fn cover_display(
  window: &flinch_settings::slint::winit_030::winit::window::Window,
  (x, y, width, height): (f64, f64, f64, f64),
) -> anyhow::Result<()> {
  use objc2_app_kit::{NSApplication, NSScreenSaverWindowLevel, NSWindowCollectionBehavior};
  use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
  use objc2_foundation::{NSPoint, NSRect, NSSize};

  let main = objc2::MainThreadMarker::new().context("Overlays are placed on the main thread")?;
  let overlay = ns_window(window)?;
  FOCUSED_BEFORE.with_borrow_mut(|before| {
    if before.is_none() {
      *before = objc2_app_kit::NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .filter(|app| app.processIdentifier() != std::process::id() as i32);
    }
  });
  overlay.setLevel(NSScreenSaverWindowLevel);
  overlay.setCollectionBehavior(
    NSWindowCollectionBehavior::CanJoinAllSpaces
      | NSWindowCollectionBehavior::FullScreenAuxiliary
      | NSWindowCollectionBehavior::Stationary
      | NSWindowCollectionBehavior::IgnoresCycle,
  );
  // AppKit frames start at the main display's bottom-left corner and grow up.
  let main_height = CGDisplayBounds(CGMainDisplayID()).size.height;
  let frame = NSRect::new(
    NSPoint::new(x, main_height - y - height),
    NSSize::new(width, height),
  );
  NSApplication::sharedApplication(main).activate();
  overlay.makeKeyAndOrderFront(None);
  overlay.setFrame_display(frame, true);
  tracing::debug!(frame = ?overlay.frame(), "Overlay placed");
  Ok(())
}

thread_local! {
  /// The app that had the keyboard before the overlays took it, while they are up.
  static FOCUSED_BEFORE: std::cell::RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSRunningApplication>>> =
    const { std::cell::RefCell::new(None) };
}

/// Gives the keyboard back to the app that had it before the overlays covered the displays, as
/// closing the Windows overlay does; a pin opened meanwhile stays on screen without it.
pub(crate) fn return_focus() {
  let Some(main) = objc2::MainThreadMarker::new() else {
    tracing::warn!("Focus is handed back on the main thread");
    return;
  };
  let Some(app) = FOCUSED_BEFORE.with_borrow_mut(Option::take) else {
    return;
  };
  if app.isTerminated() {
    return;
  }
  objc2_app_kit::NSApplication::sharedApplication(main).yieldActivationToApplication(&app);
  if !app.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty()) {
    tracing::debug!("The previous app did not take the keyboard back");
  }
}

/// Asks for a settings file to import, or where to export one (`config.json` by default).
pub async fn configuration_picker(export: bool, title: String) -> anyhow::Result<Option<PathBuf>> {
  let chosen = on_main_thread(move |main| -> anyhow::Result<Option<PathBuf>> {
    use objc2_app_kit::{NSOpenPanel, NSSavePanel};
    use objc2_foundation::{NSArray, NSString};
    use objc2_uniform_type_identifiers::UTType;
    let json = UTType::typeWithFilenameExtension(&NSString::from_str("json"))
      .ok_or_else(|| anyhow::anyhow!("macOS has no type for .json files"))?;
    let types = NSArray::from_retained_slice(&[json]);
    let title = NSString::from_str(&title);
    if export {
      let panel = NSSavePanel::savePanel(main);
      panel.setTitle(Some(&title));
      panel.setAllowedContentTypes(&types);
      panel.setNameFieldStringValue(&NSString::from_str("config.json"));
      panel.setCanCreateDirectories(true);
      Ok(chosen(&panel))
    } else {
      let panel = NSOpenPanel::openPanel(main);
      panel.setTitle(Some(&title));
      panel.setAllowedContentTypes(&types);
      panel.setCanChooseFiles(true);
      panel.setCanChooseDirectories(false);
      panel.setAllowsMultipleSelection(false);
      Ok(chosen(&panel))
    }
  })
  .await??;
  // The save panel keeps whatever name was typed; a bare name gets `.json`, as on Windows.
  Ok(chosen.map(|path| match (export, path.extension()) {
    (true, None) => path.with_extension("json"),
    _ => path,
  }))
}

/// `initial` opens at its nearest existing parent, since a chosen folder may be gone.
pub async fn folder_picker(title: String, initial: PathBuf) -> anyhow::Result<Option<PathBuf>> {
  let folder = initial
    .ancestors()
    .find(|folder| folder.is_dir())
    .map(std::path::Path::to_path_buf);
  on_main_thread(move |main| {
    use objc2_app_kit::NSOpenPanel;
    use objc2_foundation::{NSString, NSURL};
    let panel = NSOpenPanel::openPanel(main);
    panel.setTitle(Some(&NSString::from_str(&title)));
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    if let Some(folder) = folder.as_deref().and_then(std::path::Path::to_str) {
      panel.setDirectoryURL(Some(&NSURL::fileURLWithPath(&NSString::from_str(folder))));
    }
    chosen(&panel)
  })
  .await
}

/// Runs `panel` modally and returns its chosen path, or `None` when it was dismissed.
fn chosen(panel: &objc2_app_kit::NSSavePanel) -> Option<PathBuf> {
  if panel.runModal() != objc2_app_kit::NSModalResponseOK {
    return None;
  }
  panel
    .URL()
    .and_then(|url| url.path())
    .map(|path| PathBuf::from(path.to_string()))
}

/// Runs `work` on the main thread, where AppKit panels must live, and waits for its result.
pub(crate) async fn on_main_thread<T: Send + 'static>(
  work: impl FnOnce(objc2::MainThreadMarker) -> T + Send + 'static,
) -> anyhow::Result<T> {
  let (sender, receiver) = tokio::sync::oneshot::channel();
  flinch_settings::slint::invoke_from_event_loop(move || {
    let result = objc2::MainThreadMarker::new()
      .map(work)
      .ok_or_else(|| anyhow::anyhow!("The event loop is not on the main thread"));
    if sender.send(result).is_err() {
      tracing::warn!("A picker finished after its caller stopped waiting");
    }
  })
  .context("No event loop to show the panel on")?;
  receiver
    .await
    .context("The event loop ended before the panel closed")?
}

pub async fn open_target(target: String) -> anyhow::Result<()> {
  launch_open(&[target.as_ref()])
}

/// Opens the folder holding `path` in Finder with the file selected, as Explorer does on Windows.
pub async fn reveal_in_folder(path: PathBuf) -> anyhow::Result<()> {
  launch_open(&["-R".as_ref(), path.as_os_str()])
}

/// Opens System Settings at Privacy & Security > Screen & System Audio Recording, where Flinch's
/// Screen Recording permission is switched on.
pub fn open_screen_recording_settings() -> anyhow::Result<()> {
  launch_open(&[
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture".as_ref(),
  ])
}

/// Runs on the notification fallback's blocking worker, before the notification manager exists.
pub fn show_toast(title: &str, body: &str) -> anyhow::Result<()> {
  tokio::runtime::Handle::try_current()?
    .block_on(crate::overlay::notification::show_desktop_text(title, body))
}

/// Runs `open` without waiting on the caller's thread; a reaper thread collects its exit and logs
/// a failure, as `open` only reports one by its status.
fn launch_open(args: &[&std::ffi::OsStr]) -> anyhow::Result<()> {
  let mut child = std::process::Command::new("/usr/bin/open")
    .args(args)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .context("Start open")?;
  std::thread::Builder::new()
    .name("flinch-open".into())
    .spawn(move || match child.wait() {
      Ok(status) if !status.success() => tracing::warn!(%status, "open reported a failure"),
      Ok(_) => {},
      Err(error) => tracing::warn!(%error, "Cannot wait for open"),
    })
    .context("Start the open reaper thread")?;
  Ok(())
}
