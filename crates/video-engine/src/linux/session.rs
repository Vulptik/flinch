//! Linux's part of Prepare (`crate::software::session`): a PipeWire screen stream the app
//! obtained through the desktop portal, or the synthetic source, recorded with x264.
use super::audio::LinuxAudio;
use super::encoder::X264Service;
use super::media::Software;
use super::pipewire::ScreenCast;
use crate::software::frames::Absent;
use crate::software::session::{Backend, Platform};
use crate::{EngineError, ErrorKind, Result, control::Interrupts, types::*, watchdog::Watchdog};
use std::{os::fd::OwnedFd, sync::Arc};

/// The portal's PipeWire connection and the stream's node.
pub(crate) struct Portal {
  pub(crate) remote: OwnedFd,
  pub(crate) node: u32,
}

/// Where a session's pictures come from.
pub(crate) type Source = crate::software::session::Source<Portal>;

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
  type Stream = ScreenCast;
  type Opening = Portal;
  type AudioPlatform = LinuxAudio;
  fn check(spec: &SessionSpec, synthetic: bool) -> Result<()> {
    let refuse = |stage: &str, reason: &str| {
      Err(EngineError::new(
        ErrorKind::Capability,
        stage,
        reason.to_owned(),
      ))
    };
    let wanted = if synthetic {
      CaptureKind::Synthetic
    } else {
      CaptureKind::Auto
    };
    if spec.capture != wanted {
      return refuse(
        "capture",
        "Linux records the portal's screen stream or the synthetic source",
      );
    }
    if !matches!(spec.encoder, EncoderKind::Auto | EncoderKind::Software) {
      return refuse("encoder", "Linux records with its software encoder");
    }
    if spec.clicks || !spec.span.is_empty() {
      return refuse(
        "spec",
        "Click highlights and spanned displays are not available yet",
      );
    }
    Ok(())
  }
  /// Linux refuses click highlights in `check`: Wayland gives no pointer position.
  fn clicks(_: &Portal) -> Option<Absent> {
    None
  }
  fn open(portal: Portal, _: &SessionSpec) -> Result<(ScreenCast, (u32, u32))> {
    ScreenCast::connect(portal.remote, portal.node)
  }
  fn encoder(width: u32, height: u32, spec: &SessionSpec) -> Result<(X264Service, EncoderKind)> {
    Ok((
      X264Service::new(width, height, spec)?,
      EncoderKind::Software,
    ))
  }
  fn backend() -> Backend {
    Backend {
      stream: "pipewire",
      encoder_library: "x264",
      preset: Some(super::encoder::PRESET),
    }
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
      Source::Stream(Portal { remote, node }),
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
