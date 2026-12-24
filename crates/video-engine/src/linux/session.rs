//! Linux's part of Prepare (`crate::software::session`): a PipeWire screen stream the app
//! obtained through the desktop portal, the X11 screen in an X11 session, or the synthetic
//! source, recorded with x264.
use super::audio::LinuxAudio;
use super::encoder::X264Service;
use super::media::Software;
use super::pipewire::ScreenCast;
use super::x11::{Screen, X11Grab};
use crate::recorder::{Acquisition, CaptureSource, PointerShape};
use crate::software::clicks::ClickLayer;
use crate::software::frames::Frames;
use crate::software::session::{Backend, Platform};
use crate::{EngineError, ErrorKind, Result, control::Interrupts, types::*, watchdog::Watchdog};
use std::{os::fd::OwnedFd, sync::Arc};

/// The portal's PipeWire connection, the stream's node and the size the portal reported for it.
pub(crate) struct Portal {
  pub(crate) remote: OwnedFd,
  pub(crate) node: u32,
  pub(crate) size: Option<(u32, u32)>,
}

/// What the worker records the screen from.
pub(crate) enum Opening {
  /// A Wayland desktop's screen, shared through the portal.
  Portal(Portal),
  /// The X screen, with the recorded monitor's rectangle on it.
  X11(Screen),
}

/// The open screen source.
pub(crate) enum Stream {
  PipeWire(ScreenCast),
  X11(X11Grab),
}

impl Stream {
  fn source(&self) -> &dyn CaptureSource<Frames> {
    match self {
      Self::PipeWire(stream) => stream,
      Self::X11(grab) => grab,
    }
  }
  fn source_mut(&mut self) -> &mut dyn CaptureSource<Frames> {
    match self {
      Self::PipeWire(stream) => stream,
      Self::X11(grab) => grab,
    }
  }
}

impl CaptureSource<Frames> for Stream {
  fn start(&self) -> Result<()> {
    self.source().start()
  }
  fn stop(&mut self) -> Result<()> {
    self.source_mut().stop()
  }
  fn acquire(&mut self, gpu: &Frames) -> Result<Acquisition> {
    self.source_mut().acquire(gpu)
  }
  fn valid(&self) -> bool {
    self.source().valid()
  }
  fn pointer(&self) -> &PointerShape {
    self.source().pointer()
  }
  fn pointer_mut(&mut self) -> &mut PointerShape {
    self.source_mut().pointer_mut()
  }
  fn synthetic_index(&mut self, index: u64) {
    self.source_mut().synthetic_index(index);
  }
  fn take_presents(&mut self) -> u32 {
    self.source_mut().take_presents()
  }
  fn take_pointer_failures(&mut self) -> Vec<EngineError> {
    self.source_mut().take_pointer_failures()
  }
}

/// Where a session's pictures come from.
pub(crate) type Source = crate::software::session::Source<Opening>;

pub(crate) type PreparedSession = crate::recorder::PreparedSession<Software>;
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

impl Platform for Software {
  type Stream = Stream;
  type Opening = Opening;
  type AudioPlatform = LinuxAudio;
  fn check(spec: &SessionSpec, opening: Option<&Opening>) -> Result<()> {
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
        "Linux records the portal's screen stream, the X11 screen or the synthetic source",
      );
    }
    if !matches!(spec.encoder, EncoderKind::Auto | EncoderKind::Software) {
      return refuse("encoder", "Linux records with its software encoder");
    }
    // Wayland tells no app where the pointer is or what it presses, and the portal shares one
    // screen per stream.
    if !matches!(opening, Some(Opening::X11(_))) {
      if spec.clicks {
        return refuse("clicks", "Only the X11 screen shows mouse clicks");
      }
      if !spec.span.is_empty() {
        return refuse(
          "span",
          "Only the X11 screen records several displays at once",
        );
      }
    }
    Ok(())
  }
  /// `None` for the portal, whose click highlights `check` refuses.
  fn clicks(opening: &Opening) -> Option<ClickLayer> {
    match opening {
      Opening::X11(screen) => Some(screen.click_layer()),
      Opening::Portal(_) => None,
    }
  }
  fn open(opening: Opening, spec: &SessionSpec) -> Result<(Stream, (u32, u32))> {
    match opening {
      Opening::Portal(portal) => ScreenCast::connect(portal.remote, portal.node, portal.size)
        .map(|(stream, size)| (Stream::PipeWire(stream), size)),
      Opening::X11(screen) => {
        X11Grab::connect(&screen, spec).map(|(grab, size)| (Stream::X11(grab), size))
      },
    }
  }
  /// A compositor may scale the screen into the stream (HiDPI, or a size it chose), while the
  /// selection is in the monitor's pixels. The X11 source reads the recorded region alone, so
  /// the region is its whole picture.
  fn stream_region(
    stream: &Stream,
    region: Region,
    spec: &SessionSpec,
    display: (u32, u32),
  ) -> Region {
    if matches!(stream, Stream::X11(_)) {
      return Region {
        x: 0,
        y: 0,
        width: display.0,
        height: display.1,
      };
    }
    match monitor_size(&spec.monitor) {
      Some(monitor) => scale_region(region, monitor, display),
      None => region,
    }
  }
  fn encoder(width: u32, height: u32, spec: &SessionSpec) -> Result<(X264Service, EncoderKind)> {
    Ok((
      X264Service::new(width, height, spec)?,
      EncoderKind::Software,
    ))
  }
  fn backend(stream: Option<&Stream>) -> Backend {
    Backend {
      stream: match stream {
        Some(Stream::X11(_)) => "x11",
        _ => "pipewire",
      },
      encoder_library: "x264",
      preset: Some(super::encoder::PRESET),
    }
  }
}

/// The monitor's size from a spec's monitor identity, `x,y,WIDTHxHEIGHT`.
fn monitor_size(identity: &str) -> Option<(u32, u32)> {
  let (width, height) = identity.rsplit(',').next()?.split_once('x')?;
  Some((width.parse().ok()?, height.parse().ok()?))
}

/// `region` on a `monitor`-sized screen, scaled onto a `display`-sized stream of it. Edges round
/// to the nearest pixel; the result stays even, at least `Region::MIN_SIZE` and inside the
/// stream whenever the stream is that large.
fn scale_region(region: Region, monitor: (u32, u32), display: (u32, u32)) -> Region {
  if monitor == display || monitor.0 == 0 || monitor.1 == 0 {
    return region;
  }
  let (x, width) = scale_span(region.x, region.width, monitor.0, display.0);
  let (y, height) = scale_span(region.y, region.height, monitor.1, display.1);
  Region {
    x,
    y,
    width,
    height,
  }
}

/// One axis of `scale_region`: the span `start..start + length` of `from` pixels, on `to`.
fn scale_span(start: u32, length: u32, from: u32, to: u32) -> (u32, u32) {
  let (from, to) = (u64::from(from), u64::from(to));
  let scale = |value: u64| (value * to + from / 2) / from;
  let end = scale(u64::from(start) + u64::from(length)).min(to);
  let start = scale(u64::from(start)).min(end);
  let length = ((end - start) & !1)
    .max(u64::from(Region::MIN_SIZE))
    .min(to & !1);
  let start = start.min(to - length);
  // Both are at most `to`, itself a u32.
  (
    u32::try_from(start).unwrap_or(u32::MAX),
    u32::try_from(length).unwrap_or(u32::MAX),
  )
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod region_tests {
  use super::*;

  fn region(x: u32, y: u32, width: u32, height: u32) -> Region {
    Region {
      x,
      y,
      width,
      height,
    }
  }

  #[test]
  fn a_region_follows_a_downscaled_stream() {
    // The report's area on a 2560x1440 screen the compositor streamed at 1920x1080.
    let scaled = scale_region(region(298, 88, 2260, 996), (2560, 1440), (1920, 1080));
    assert_eq!(scaled, region(224, 66, 1694, 746));
    assert!(scaled.within(1920, 1080).is_ok());
    // The whole screen stays the whole stream.
    let whole = scale_region(region(0, 0, 2560, 1440), (2560, 1440), (1920, 1080));
    assert_eq!(whole, region(0, 0, 1920, 1080));
    // A corner area keeps to the stream's edge.
    let corner = scale_region(region(2522, 1402, 38, 38), (2560, 1440), (1707, 960));
    assert!(corner.within(1707, 960).is_ok(), "{corner:?}");
  }

  #[test]
  fn a_region_follows_an_upscaled_stream() {
    // Monitor pixels in logical size, the stream at 150%.
    let scaled = scale_region(region(100, 50, 400, 300), (1707, 960), (2560, 1440));
    assert!(scaled.within(2560, 1440).is_ok(), "{scaled:?}");
    assert_eq!((scaled.width, scaled.height), (600, 450));
  }

  #[test]
  fn a_tiny_region_keeps_the_smallest_size() {
    let min = Region::MIN_SIZE;
    let scaled = scale_region(region(1000, 500, min, min), (2560, 1440), (1280, 720));
    assert_eq!((scaled.width, scaled.height), (min, min));
    assert!(scaled.within(1280, 720).is_ok());
    let corner = scale_region(region(2526, 1406, min, min), (2560, 1440), (1280, 720));
    assert!(corner.within(1280, 720).is_ok(), "{corner:?}");
  }

  #[test]
  fn matching_sizes_change_nothing() {
    let area = region(297, 87, 2261, 997);
    assert_eq!(scale_region(area, (2560, 1440), (2560, 1440)), area);
    assert_eq!(scale_region(area, (0, 0), (1920, 1080)), area);
  }

  #[test]
  fn only_the_x11_screen_records_clicks_and_several_displays() {
    let plain = SessionSpec {
      capture: CaptureKind::Auto,
      ..crate::software::session::tests::spec("unused.mp4".into(), None)
    };
    let clicks = SessionSpec {
      clicks: true,
      ..plain.clone()
    };
    let span = SessionSpec {
      span: vec!["64,0,64x48".into()],
      ..plain.clone()
    };
    let (null, _) = std::os::unix::net::UnixStream::pair().expect("socket");
    let portal = Opening::Portal(Portal {
      remote: null.into(),
      node: 1,
      size: None,
    });
    let x11 = Opening::X11(Screen::parse("0,0,64x48").expect("screen"));
    assert!(Software::check(&plain, Some(&portal)).is_ok());
    for spec in [&clicks, &span] {
      assert!(Software::check(spec, Some(&x11)).is_ok());
      let refused = Software::check(spec, Some(&portal)).expect_err("the portal");
      assert_eq!(refused.kind, ErrorKind::Capability);
    }
    assert!(Software::clicks(&portal).is_none());
  }

  #[test]
  fn the_monitor_size_comes_from_its_identity() {
    assert_eq!(monitor_size("0,0,2560x1440"), Some((2560, 1440)));
    assert_eq!(monitor_size("-1920,0,1920x1080"), Some((1920, 1080)));
    assert_eq!(monitor_size("primary"), None);
  }
}

/// Asks the desktop portal for a screen stream, as the app will, and records it. GNOME shows its
/// picker the first time; the restore token in `FLINCH_SCREENCAST_TOKEN` skips it, and the new
/// token is printed. Run it in a desktop session: `cargo test -p flinch-video-engine --lib
/// linux::session::portal -- --ignored --nocapture`.
#[cfg(test)]
#[allow(clippy::expect_used)]
mod portal {
  use super::*;
  use crate::recorder::Picture;
  use ashpd::desktop::{
    PersistMode,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
  };
  use std::time::Instant;
  #[test]
  #[ignore = "needs a desktop session and the portal's picker"]
  fn a_screen_recording_through_the_portal_passes_the_stop_check() {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .expect("runtime");
    let token = std::env::var("FLINCH_SCREENCAST_TOKEN").ok();
    let (proxy, session, remote, node, size, token) = runtime.block_on(async {
      let proxy = Screencast::new().await.expect("portal");
      let session = proxy
        .create_session(Default::default())
        .await
        .expect("session");
      proxy
        .select_sources(
          &session,
          SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_sources(SourceType::MONITOR)
            .set_multiple(false)
            .set_persist_mode(PersistMode::ExplicitlyRevoked)
            .set_restore_token(token.as_deref()),
        )
        .await
        .expect("sources");
      let streams = proxy
        .start(&session, None, Default::default())
        .await
        .expect("start")
        .response()
        .expect("granted");
      let stream = streams.streams().first().expect("one stream").clone();
      let remote = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .expect("PipeWire remote");
      let token = streams.restore_token().map(str::to_owned);
      (
        proxy,
        session,
        remote,
        stream.pipe_wire_node_id(),
        stream.size(),
        token,
      )
    });
    println!("restore token: {token:?}; node {node}; portal size {size:?}");
    let output = std::env::var_os("FLINCH_SESSION_SAMPLE")
      .map(std::path::PathBuf::from)
      .unwrap_or_else(|| std::env::temp_dir().join("flinch-portal.mp4"));
    let spec = SessionSpec {
      capture: CaptureKind::Auto,
      ..crate::software::session::tests::spec(output, None)
    };
    let started = Instant::now();
    let (session_state, check) = crate::software::session::tests::record_from(
      spec,
      Source::Stream(Opening::Portal(Portal {
        remote,
        node,
        size: size
          .and_then(|(width, height)| Some((width.try_into().ok()?, height.try_into().ok()?))),
      })),
      5,
    );
    println!(
      "{:?} in {:?}: {} frames ({} new, {} reused, {} slots lost), {} bytes, {:.2} cores",
      (session_state.gpu.width(), session_state.gpu.height()),
      started.elapsed(),
      session_state.snapshot.frames_encoded,
      session_state.snapshot.frames_new,
      session_state.snapshot.frames_reused,
      session_state.snapshot.slots_dropped,
      session_state.snapshot.bytes_written,
      session_state.snapshot.cpu_core_equivalents,
    );
    assert!(check.chunk_straddles == 0);
    assert!(session_state.snapshot.frames_encoded >= 250);
    drop(session_state);
    runtime.block_on(async {
      session.close().await.expect("portal session closed");
    });
    drop(proxy);
  }
}
