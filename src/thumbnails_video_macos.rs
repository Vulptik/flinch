//! Video thumbnails on macOS: a frame from the video's start, from AVFoundation's image
//! generator, as the Windows Shell shows a video in Explorer and Recent Captures.

use std::path::Path;
use std::ptr::NonNull;
use std::time::Duration;

use objc2_av_foundation::{AVAssetImageGenerator, AVURLAsset};
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSError, NSString, NSURL};

use super::Pixels;

/// How long a frame may take: a local recording's first frame comes in well under this.
const WAIT: Duration = Duration::from_secs(5);

/// Whether `path` is a video Flinch records.
pub(super) fn is_video(path: &Path) -> bool {
  path
    .extension()
    .and_then(|extension| extension.to_str())
    .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
}

/// A frame from the start of the video at `path`, fit within `side` pixels.
pub(super) fn frame(path: &Path, side: u32) -> Result<Pixels, String> {
  let fail = |reason: String| format!("Thumbnail of {}: {reason}", path.display());
  let text = path
    .to_str()
    .ok_or_else(|| fail("the path is not text".into()))?;
  let url = NSURL::fileURLWithPath(&NSString::from_str(text));
  // SAFETY: a file URL and no options; the generator keeps the asset while it works.
  let generator = unsafe {
    let asset = AVURLAsset::URLAssetWithURL_options(&url, None);
    AVAssetImageGenerator::assetImageGeneratorWithAsset(&asset)
  };
  // SAFETY: plain property writes on a generator only this function uses.
  unsafe {
    generator.setAppliesPreferredTrackTransform(true);
    generator.setMaximumSize(CGSize::new(f64::from(side), f64::from(side)));
  }
  let (sender, receiver) = std::sync::mpsc::sync_channel(1);
  let handler = block2::RcBlock::new(
    move |image: *mut CGImage, _: objc2_core_media::CMTime, error: *mut NSError| {
      let result = match NonNull::new(image) {
        // SAFETY: AVFoundation passes a valid image it does not keep; retaining it keeps it
        // after the handler returns.
        Some(image) => Ok(unsafe { CFRetained::retain(image) }),
        // SAFETY: AVFoundation passes a valid error or null with a failed frame.
        None => Err(match unsafe { objc2::rc::Retained::retain(error) } {
          Some(error) => error.localizedDescription().to_string(),
          None => "no frame".to_owned(),
        }),
      };
      // The caller may have stopped waiting; the frame is then dropped.
      let _ = sender.try_send(result);
    },
  );
  // SAFETY: the handler only sends its result through a channel, so it may run on any thread.
  unsafe {
    generator.generateCGImageAsynchronouslyForTime_completionHandler(
      objc2_core_media::CMTime::with_seconds(0.0, 600),
      &handler,
    );
  }
  let image = receiver
    .recv_timeout(WAIT)
    .map_err(|error| fail(format!("no frame in time ({error})")))?
    .map_err(fail)?;
  let (width, height, rgba) =
    crate::screenshot::platform::image_rgba(&image).map_err(|error| fail(error.to_string()))?;
  // Opaque frames, so straight and premultiplied pixels are the same.
  Ok(Pixels {
    width,
    height,
    rgba,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A frame from the video at `FLINCH_VIDEO_SAMPLE`, fit within 256 pixels.
  #[test]
  #[ignore = "Needs a recording at FLINCH_VIDEO_SAMPLE"]
  fn a_recording_gives_a_frame_within_its_size() {
    let Some(path) = std::env::var_os("FLINCH_VIDEO_SAMPLE") else {
      return;
    };
    let pixels = frame(Path::new(&path), 256).expect("frame");
    assert!(pixels.width <= 256 && pixels.height <= 256 && pixels.width > 0);
    assert_eq!(
      pixels.rgba.len(),
      (pixels.width * pixels.height * 4) as usize
    );
    eprintln!("frame {}x{}", pixels.width, pixels.height);
  }

  #[test]
  fn only_recordings_count_as_videos() {
    assert!(is_video(Path::new("/tmp/a.mp4")));
    assert!(is_video(Path::new("/tmp/a.MP4")));
    assert!(!is_video(Path::new("/tmp/a.gif")));
    assert!(!is_video(Path::new("/tmp/a.png")));
  }
}
