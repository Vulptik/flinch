//! macOS's part of Prepare (`crate::software::session`): a ScreenCaptureKit stream of the display
//! the app chose, or the synthetic source, recorded with VideoToolbox.
use super::audio::MacAudio;
use super::encoder::VideoToolboxService;
use super::media::Mac;
use super::stream::{ScreenStream, Target};
use crate::software::session::{Backend, Platform};
use crate::{EngineError, ErrorKind, Result, control::Interrupts, types::*, watchdog::Watchdog};
use std::sync::Arc;

/// The display the app chose, and the size it records it at (its size in Flinch's desktop space).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Display {
  pub(crate) id: u32,
  pub(crate) size: (u32, u32),
}

/// Where a session's pictures come from.
pub(crate) type Source = crate::software::session::Source<Display>;

pub(crate) type PreparedSession = crate::recorder::PreparedSession<Mac>;
impl PreparedSession {
  pub(crate) fn prepare(
    spec: SessionSpec,
    source: Source,
    interrupts: Arc<Interrupts>,
    watchdog: Arc<Watchdog>,
  ) -> Result<Self> {
    crate::software::session::prepare(spec, source, interrupts, watchdog)
  }
}

impl Platform for Mac {
  type Stream = ScreenStream;
  type Opening = Display;
  type AudioPlatform = MacAudio;
  fn check(spec: &SessionSpec, opening: Option<&Display>) -> Result<()> {
    let refuse = |stage: &str, reason: &str| {
      Err(EngineError::new(
        ErrorKind::Capability,
        stage,
        reason.to_owned(),
      ))
    };
    let wanted = if opening.is_none() {
      CaptureKind::Synthetic
    } else {
      CaptureKind::Auto
    };
    if spec.capture != wanted {
      return refuse(
        "capture",
        "macOS records a display's ScreenCaptureKit stream or the synthetic source",
      );
    }
    if !matches!(
      spec.encoder,
      EncoderKind::Auto | EncoderKind::Software | EncoderKind::VideoToolbox
    ) {
      return refuse("encoder", "macOS records with VideoToolbox");
    }
    if !spec.span.is_empty() {
      return refuse("spec", "Spanned displays are not available yet");
    }
    Ok(())
  }
  fn clicks(display: &Display) -> Option<crate::software::clicks::ClickLayer> {
    Some(super::clicks::layer(display.id, display.size))
  }
  fn open(display: Display, spec: &SessionSpec) -> Result<(ScreenStream, (u32, u32))> {
    let stream = ScreenStream::connect(Target {
      display: display.id,
      size: display.size,
      fps: spec.fps,
      cursor: spec.cursor,
    })?;
    Ok((stream, display.size))
  }
  /// Software asks for Apple's software encoder; anything else lets VideoToolbox use the media
  /// engine.
  fn encoder(
    width: u32,
    height: u32,
    spec: &SessionSpec,
  ) -> Result<(VideoToolboxService, EncoderKind)> {
    let hardware = spec.encoder != EncoderKind::Software;
    let encoder = VideoToolboxService::new(width, height, spec, hardware)?;
    Ok((
      encoder,
      if hardware {
        EncoderKind::VideoToolbox
      } else {
        EncoderKind::Software
      },
    ))
  }
  fn backend(_: Option<&Self::Stream>) -> Backend {
    Backend {
      stream: "screencapturekit",
      encoder_library: "videotoolbox",
      preset: None,
    }
  }
}
