//! AppKit's drag of a file. It begins inside the pointer event that asks for it, returns at once and
//! runs with the app's event loop, so the drag's source tells when it is over.

use super::Picture;
use anyhow::{Context, Result};
use flinch_settings::slint::{self, ComponentHandle, winit_030::WinitWindowAccessor};
use flinch_settings::ui::RecentCapturesWindow;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
  NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
  NSDraggingSource, NSEventType, NSImage, NSView,
};
use objc2_foundation::{NSArray, NSData, NSPoint, NSRect, NSSize, NSString, NSURL};
use std::path::Path;
use std::time::Duration;

/// The picture's size without a preview, in points.
const PLAIN: f64 = 64.0;

define_class!(
  // SAFETY: NSObject has no subclassing requirements, and the class has no ivars or Drop.
  #[unsafe(super(NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "FlinchCaptureDragSource"]
  struct Source;

  unsafe impl NSObjectProtocol for Source {}

  unsafe impl NSDraggingSource for Source {
    /// Copies only, so the Finder never moves the capture out of its folder.
    #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
    fn operations(&self, _: &NSDraggingSession, _: NSDraggingContext) -> NSDragOperation {
      NSDragOperation::Copy
    }

    #[unsafe(method(draggingSession:endedAtPoint:operation:))]
    fn ended(&self, _: &NSDraggingSession, _: NSPoint, operation: NSDragOperation) {
      tracing::debug!(?operation, "Capture drag ended");
      super::super::recent_window::drag_ended(Ok(()));
    }
  }
);

impl Source {
  fn new(main: MainThreadMarker) -> Retained<Self> {
    // SAFETY: NSObject's plain init on a freshly allocated instance.
    unsafe { msg_send![Self::alloc(main), init] }
  }
}

thread_local! {
  /// AppKit does not say it keeps the source, so the last one stays until the next drag.
  static SOURCE: std::cell::RefCell<Option<Retained<Source>>> =
    const { std::cell::RefCell::new(None) };
}

pub(super) fn start(
  window: &RecentCapturesWindow,
  path: &Path,
  picture: Option<Picture>,
) -> Result<(), String> {
  begin(window, path, picture).map_err(|error| format!("{error:#}"))?;
  // The button's release goes to the drag; the window lets go once this event is handled.
  let window = window.as_weak();
  slint::Timer::single_shot(Duration::ZERO, move || {
    if let Some(window) = window.upgrade() {
      super::release_pointer(&window);
    }
  });
  Ok(())
}

fn begin(window: &RecentCapturesWindow, path: &Path, picture: Option<Picture>) -> Result<()> {
  let main = MainThreadMarker::new().context("Drags start on the main thread")?;
  let view = window
    .window()
    .with_winit_window(crate::app::platform::ns_window)
    .context("History has no native window")??
    .contentView()
    .context("The window has no view")?;
  let event = NSApplication::sharedApplication(main)
    .currentEvent()
    .filter(|event| {
      matches!(
        event.r#type(),
        NSEventType::LeftMouseDragged | NSEventType::LeftMouseDown
      )
    })
    .context("No pointer event to drag with")?;
  let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
  let item = NSDraggingItem::initWithPasteboardWriter(
    NSDraggingItem::alloc(),
    ProtocolObject::from_ref(&*url),
  );
  let scale = f64::from(window.window().scale_factor()).max(1.0);
  let size = picture
    .as_ref()
    .map_or(NSSize::new(PLAIN, PLAIN), |picture| {
      NSSize::new(
        f64::from(picture.width) / scale,
        f64::from(picture.height) / scale,
      )
    });
  let image = match picture.map(image) {
    Some(Ok(image)) => Some(image),
    Some(Err(error)) => {
      tracing::debug!(error = %format!("{error:#}"), "Dragging without the capture's picture");
      None
    },
    None => None,
  };
  let at = view.convertPoint_fromView(event.locationInWindow(), None::<&NSView>);
  let frame = NSRect::new(
    NSPoint::new(at.x - size.width / 2.0, at.y - size.height / 2.0),
    size,
  );
  // SAFETY: the contents are an NSImage, which AppKit draws in the frame, or nothing.
  unsafe { item.setDraggingFrame_contents(frame, image.as_deref().map(|image| image.as_ref())) };
  let source = Source::new(main);
  view.beginDraggingSessionWithItems_event_source(
    &NSArray::from_retained_slice(&[item]),
    &event,
    ProtocolObject::from_ref(&*source),
  );
  SOURCE.with(|slot| *slot.borrow_mut() = Some(source));
  Ok(())
}

fn image(picture: Picture) -> Result<Retained<NSImage>> {
  let pixels = image::RgbaImage::from_raw(picture.width, picture.height, picture.rgba)
    .context("The picture's pixels do not match its size")?;
  let mut png = std::io::Cursor::new(Vec::new());
  pixels
    .write_to(&mut png, image::ImageFormat::Png)
    .context("Encode the dragged picture")?;
  NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(png.get_ref()))
    .context("AppKit cannot read the dragged picture")
}
