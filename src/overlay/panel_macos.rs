//! The floating panels Flinch shows over other apps on macOS (the recording border and toolbar,
//! the Capture Delay countdown): borderless, non-activating panels above other windows on every
//! Space, and their pictures, painted with Skia (`skia_canvas.rs`) as on Linux.

use std::cell::RefCell;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{
  AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
};
use objc2_app_kit::{
  NSBackingStoreType, NSColor, NSImage, NSPanel, NSResponder, NSStatusWindowLevel, NSView,
  NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSPoint, NSRect, NSSize};

use crate::overlay::skia_canvas::{Kit, SkiaCanvas};

/// The height of the main display, from whose bottom-left corner AppKit counts.
fn main_height() -> f64 {
  use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
  CGDisplayBounds(CGMainDisplayID()).size.height
}

/// The AppKit frame of a rectangle given in global points (top-left origin, y down): AppKit counts
/// from the main display's bottom-left corner, y up.
pub(crate) fn frame(left: f64, top: f64, width: f64, height: f64) -> NSRect {
  NSRect::new(
    NSPoint::new(left, main_height() - top - height),
    NSSize::new(width, height),
  )
}

/// An AppKit frame back in global points: left, top, right, bottom.
pub(crate) fn points(frame: NSRect) -> (f64, f64, f64, f64) {
  let top = main_height() - frame.origin.y - frame.size.height;
  (
    frame.origin.x,
    top,
    frame.origin.x + frame.size.width,
    top + frame.size.height,
  )
}

/// A borderless panel above other windows and on every Space, full-screen apps' included, that
/// never takes the keyboard or the active look from the app in front.
pub(crate) fn panel(main: MainThreadMarker, frame: NSRect, view: &NSView) -> Retained<NSPanel> {
  let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
    NSPanel::alloc(main),
    frame,
    NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
    NSBackingStoreType::Buffered,
    false,
  );
  // SAFETY: the caller keeps the panel and closes it, so AppKit must not release it on close.
  unsafe { panel.setReleasedWhenClosed(false) };
  panel.setLevel(NSStatusWindowLevel);
  panel.setCollectionBehavior(
    NSWindowCollectionBehavior::CanJoinAllSpaces
      | NSWindowCollectionBehavior::FullScreenAuxiliary
      | NSWindowCollectionBehavior::Stationary
      | NSWindowCollectionBehavior::IgnoresCycle,
  );
  panel.setOpaque(false);
  panel.setHasShadow(false);
  panel.setBackgroundColor(Some(&NSColor::clearColor()));
  panel.setBecomesKeyOnlyIfNeeded(true);
  panel.setHidesOnDeactivate(false);
  panel.setContentView(Some(view));
  panel
}

/// A picture `size` points large at `scale` pixels per point, painted by `draw` in points.
pub(crate) fn paint(
  kit: &mut Kit,
  size: (i32, i32),
  scale: f64,
  draw: impl FnOnce(&mut SkiaCanvas<'_>, Instant) -> Result<()>,
) -> Result<Retained<NSImage>> {
  let pixels = (
    (f64::from(size.0) * scale).round() as i32,
    (f64::from(size.1) * scale).round() as i32,
  );
  let mut rgba = vec![0u8; pixels.0 as usize * pixels.1 as usize * 4];
  {
    let info = skia_safe::ImageInfo::new(
      pixels,
      skia_safe::ColorType::RGBA8888,
      skia_safe::AlphaType::Premul,
      None,
    );
    let mut surface =
      skia_safe::surfaces::wrap_pixels(&info, &mut rgba, pixels.0 as usize * 4, None)
        .ok_or_else(|| anyhow!("Cannot draw the panel's picture"))?;
    let painter = surface.canvas();
    painter.clear(skia_safe::Color::TRANSPARENT);
    painter.scale((scale as f32, scale as f32));
    draw(
      &mut SkiaCanvas {
        canvas: painter,
        kit,
      },
      Instant::now(),
    )?;
  }
  image(
    rgba,
    pixels,
    NSSize::new(f64::from(size.0), f64::from(size.1)),
  )
}

/// An image of premultiplied RGBA `pixels` of `size`, shown at `points`.
fn image(pixels: Vec<u8>, size: (i32, i32), points: NSSize) -> Result<Retained<NSImage>> {
  use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
  };
  let data = objc2_core_foundation::CFData::from_bytes(&pixels);
  let provider =
    CGDataProvider::with_cf_data(Some(&data)).context("Cannot hold the panel's picture")?;
  let space = CGColorSpace::new_device_rgb().context("No RGB color space")?;
  let width = usize::try_from(size.0)?;
  let height = usize::try_from(size.1)?;
  // SAFETY: `provider` holds `width * height` premultiplied RGBA pixels, rows `4 * width` apart.
  let picture = unsafe {
    CGImage::new(
      width,
      height,
      8,
      32,
      4 * width,
      Some(&space),
      CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0),
      Some(&provider),
      std::ptr::null(),
      false,
      CGColorRenderingIntent::RenderingIntentDefault,
    )
  }
  .context("Cannot make the panel's picture")?;
  Ok(NSImage::initWithCGImage_size(
    NSImage::alloc(),
    &picture,
    CGSize::new(points.width, points.height),
  ))
}

/// Draws `image` over `bounds` in a flipped view.
pub(crate) fn draw(image: &NSImage, bounds: NSRect) {
  // SAFETY: no hints. The views are flipped, so the image is drawn with that in mind.
  unsafe {
    image.drawInRect_fromRect_operation_fraction_respectFlipped_hints(
      bounds,
      NSRect::ZERO,
      objc2_app_kit::NSCompositingOperation::SourceOver,
      1.0,
      true,
      None,
    )
  };
}

define_class!(
  /// A view showing one picture, top-left origin, that the pointer passes through.
  #[unsafe(super(NSView, NSResponder, objc2_foundation::NSObject))]
  #[thread_kind = MainThreadOnly]
  #[name = "FlinchPicture"]
  #[ivars = RefCell<Option<Retained<NSImage>>>]
  pub(crate) struct PictureView;

  unsafe impl NSObjectProtocol for PictureView {}

  impl PictureView {
    #[unsafe(method(isFlipped))]
    fn is_flipped(&self) -> bool {
      true
    }

    #[unsafe(method(drawRect:))]
    fn draw_rect(&self, _dirty: NSRect) {
      if let Ok(image) = self.ivars().try_borrow()
        && let Some(image) = image.as_ref()
      {
        draw(image, self.bounds());
      }
    }
  }
);

impl PictureView {
  pub(crate) fn new(main: MainThreadMarker, size: NSSize) -> Retained<Self> {
    let this = Self::alloc(main).set_ivars(RefCell::new(None));
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), size);
    // SAFETY: NSView's designated initializer on a freshly allocated view.
    unsafe { msg_send![super(this), initWithFrame: frame] }
  }

  pub(crate) fn show(&self, image: Retained<NSImage>) {
    match self.ivars().try_borrow_mut() {
      Ok(mut shown) => *shown = Some(image),
      Err(error) => tracing::debug!(%error, "The picture is being drawn; it updates next time"),
    }
    self.setNeedsDisplay(true);
  }
}
