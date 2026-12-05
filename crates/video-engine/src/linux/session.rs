//! Linux's Prepare: the session's pieces for the shared recorder, from a PipeWire screen stream
//! the app obtained through the desktop portal, or from the synthetic source.
use super::audio::LinuxAudio;
use super::encoder::X264Service;
use super::media::{Capture, FixedDisplay, Frames, NoGpuTimers, Resources, Software, Synthetic};
use super::pipewire::ScreenCast;
use crate::audio::service::{AudioService, Inputs};
use crate::{
  EngineError, ErrorKind, Result,
  artifact::{self, SessionArtifact},
  control::Interrupts,
  metrics::{PrepareStages, timings::Timings},
  recorder::{Picture, Prepared},
  types::*,
  watchdog::Watchdog,
};
use std::{os::fd::OwnedFd, sync::Arc, time::Instant};

/// The synthetic source's picture size.
const SYNTHETIC_DISPLAY: (u32, u32) = (1280, 720);

/// Where a session's pictures come from.
pub(crate) enum Source {
  Synthetic,
  /// The portal's PipeWire connection and the stream's node.
  ScreenCast {
    remote: OwnedFd,
    node: u32,
  },
}

pub(crate) type PreparedSession = crate::recorder::PreparedSession<Software>;
impl PreparedSession {
  pub(crate) fn prepare(
    mut spec: SessionSpec,
    source: Source,
    interrupts: Arc<Interrupts>,
    watchdog: Arc<Watchdog>,
  ) -> Result<Self> {
    interrupts.checkpoint("prepare", false)?;
    let origin = Instant::now();
    let last = std::cell::Cell::new(origin);
    let lap = || {
      let now = Instant::now();
      now.duration_since(last.replace(now)).as_micros() as u64
    };
    let mut stages = PrepareStages::default();
    spec.validate()?;
    let refuse = |stage: &str, reason: &str| {
      Err(EngineError::new(
        ErrorKind::Capability,
        stage,
        reason.to_owned(),
      ))
    };
    let wanted = match source {
      Source::Synthetic => CaptureKind::Synthetic,
      Source::ScreenCast { .. } => CaptureKind::Auto,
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
    stages.validate_us = lap();
    let (capture, display) = match source {
      Source::Synthetic => (
        Capture::Synthetic(Synthetic::new(spec.fps)),
        SYNTHETIC_DISPLAY,
      ),
      Source::ScreenCast { remote, node } => {
        let (stream, size) = ScreenCast::connect(remote, node)?;
        (Capture::ScreenCast(stream), size)
      },
    };
    if spec.region.is_none() && (display.0 % 2 == 1 || display.1 % 2 == 1) {
      // NV12 needs an even picture: an odd screen records its largest even area, as on Windows.
      spec.region = Some(Region {
        x: 0,
        y: 0,
        width: display.0 & !1,
        height: display.1 & !1,
      });
    }
    if let Some(region) = spec.region {
      region.within(display.0, display.1)?;
    }
    stages.capture_us = lap();
    interrupts.checkpoint("prepare display", false)?;
    let artifact = SessionArtifact::create(&spec)?;
    let recovery_directory = artifact.directory.clone();
    (|| {
      let journal = artifact::Journal::open(&artifact.directory.join("measurements.jsonl"))?;
      artifact::write_json(
        &artifact.directory.join("capabilities.json"),
        &serde_json::json!({
          "id": spec.monitor,
          "width": display.0,
          "height": display.1,
          "synthetic": spec.capture == CaptureKind::Synthetic,
        }),
      )?;
      stages.artifact_us = lap();
      let gpu = Frames::new(display, spec.region, spec.fps)?;
      stages.gpu_us = lap();
      interrupts.checkpoint("prepare capture", false)?;
      let requested = spec.encoder;
      let encoder = X264Service::new(gpu.width(), gpu.height(), &spec)?;
      let spec = SessionSpec {
        encoder: EncoderKind::Software,
        ..spec
      };
      stages.encoder_us = lap();
      interrupts.checkpoint("prepare encoder", false)?;
      let aac = if spec.audio_track() {
        let audio = AudioService::<LinuxAudio>::new_with_watchdog(
          spec.capture == CaptureKind::Synthetic,
          Inputs::of(&spec),
          watchdog.clone(),
        )?;
        stages.audio_us = Some(lap());
        Some(audio)
      } else {
        None
      };
      artifact::write_json(
        &artifact.directory.join("source-formats.json"),
        &serde_json::json!({
          "capture": spec.capture,
          "backend": if spec.capture == CaptureKind::Synthetic { "synthetic" } else { "pipewire" },
          "encoder": spec.encoder,
          "encoder_library": "x264",
          "preset": super::encoder::PRESET,
          "monitor": spec.monitor,
          "audio_mode": spec.audio_mode(),
          "audio_encoder": aac.as_ref().map(|_| "rusty_aac"),
          "audio": aac.as_ref().and_then(|audio| audio.source.as_ref()),
          "microphone": aac.as_ref().and_then(|audio| audio.microphone_source.as_ref()),
        }),
      )?;
      interrupts.checkpoint("prepare audio", false)?;
      let resources = Resources::new()?;
      stages.reports_us = lap();
      stages.total_us = last.get().duration_since(origin).as_micros() as u64;
      let mut timings = Timings::default();
      timings.prepare.record(stages.total_us);
      let snapshot = SessionSnapshot {
        state: SessionState::Ready,
        texture_bytes: gpu.bytes(),
        surfaces: gpu.surfaces().len() as u32,
        prepare_stages: Some(stages),
        tier: Some(TierReport {
          requested,
          selected: Some(EncoderKind::Software),
          rejected: Vec::new(),
        }),
        capture_tier: Some(CaptureTierReport {
          requested: spec.capture,
          selected: Some(spec.capture),
          rejected: Vec::new(),
        }),
        conversion: Some(ConversionKind::Cpu),
        ..Default::default()
      };
      Self::assemble(Prepared {
        capture,
        encoder,
        aac,
        compositor: None,
        clicks: None,
        gpu,
        artifact,
        snapshot,
        spec,
        phase_lock: None,
        display: Box::new(FixedDisplay),
        timings,
        gpu_timers: NoGpuTimers,
        resources,
        journal,
        interrupts,
        watchdog,
      })
    })()
    .map_err(|mut error: EngineError| {
      error.recoverable_path = Some(recovery_directory);
      error
    })
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
  use super::*;
  use std::time::Duration;

  pub(super) fn spec(output: std::path::PathBuf, region: Option<Region>) -> SessionSpec {
    SessionSpec {
      monitor: "synthetic".into(),
      fps: 60,
      capture: CaptureKind::Synthetic,
      encoder: EncoderKind::Auto,
      quality: Quality::Cqp { i: 20, p: 23 },
      cursor: false,
      clicks: false,
      audio: false,
      audio_device: None,
      microphone: false,
      microphone_device: None,
      output,
      trace_frames: false,
      region,
      span: Vec::new(),
    }
  }

  /// Records `seconds` through the shared session loop and returns the published file's check.
  fn record(
    output: &std::path::Path,
    region: Option<Region>,
    seconds: u64,
  ) -> (PreparedSession, crate::recovery::Inspection) {
    record_from(spec(output.to_owned(), region), Source::Synthetic, seconds)
  }

  pub(super) fn record_from(
    spec: SessionSpec,
    source: Source,
    seconds: u64,
  ) -> (PreparedSession, crate::recovery::Inspection) {
    let output = spec.output.clone();
    let mut session = PreparedSession::prepare(
      spec,
      source,
      Arc::new(Interrupts::default()),
      Arc::new(Watchdog::default()),
    )
    .expect("prepare");
    session.start().expect("start");
    let until = Instant::now() + Duration::from_secs(seconds);
    let mut sampled = Instant::now();
    while Instant::now() < until {
      session.tick().expect("tick");
      if sampled.elapsed() >= Duration::from_secs(1) {
        session.sample_resources().expect("resources");
        sampled = Instant::now();
      }
      std::thread::sleep(Duration::from_millis(1));
    }
    session.finish().expect("finish");
    let check = crate::recovery::inspect(&output).expect("published file");
    (session, check)
  }

  #[test]
  fn a_synthetic_recording_runs_through_the_shared_session_loop() {
    let directory = tempfile::tempdir().expect("directory");
    let output = std::env::var_os("FLINCH_LINUX_SESSION_SAMPLE")
      .map(std::path::PathBuf::from)
      .unwrap_or_else(|| directory.path().join("synthetic.mp4"));
    let (session, _) = record(&output, None, 3);
    let snapshot = &session.snapshot;
    // Three seconds at 60 FPS; a loaded test machine may lose a few slots, never most.
    assert!(
      (150..=181).contains(&snapshot.frames_encoded),
      "{snapshot:?}"
    );
    assert_eq!(
      snapshot.frames_encoded,
      snapshot.frames_new + snapshot.frames_reused
    );
    assert!(snapshot.bytes_written > 0);
    assert!(snapshot.cpu_core_equivalents > 0.0);
    assert!(snapshot.private_bytes > 0);
    let thumbnail = session.thumbnail.as_ref().expect("thumbnail");
    assert_eq!((thumbnail.width, thumbnail.height), (256, 144));
    assert!(output.exists());
  }

  #[test]
  fn a_synthetic_recording_with_sound_carries_one_aac_track() {
    let directory = tempfile::tempdir().expect("directory");
    let output = std::env::var_os("FLINCH_LINUX_AUDIO_SAMPLE")
      .map(std::path::PathBuf::from)
      .unwrap_or_else(|| directory.path().join("audio.mp4"));
    let (session, check) = record_from(
      SessionSpec {
        audio: true,
        ..spec(output.clone(), None)
      },
      Source::Synthetic,
      3,
    );
    // The session's own stop check passed; the file holds video and an AAC track.
    assert_eq!(check.tracks, 2);
    let snapshot = &session.snapshot;
    assert!(snapshot.audio_frames >= 48_000 * 2, "{snapshot:?}");
    assert_eq!(snapshot.audio_silence, 0);
  }

  #[test]
  fn a_region_records_its_own_size() {
    let directory = tempfile::tempdir().expect("directory");
    let output = directory.path().join("region.mp4");
    let region = Region {
      x: 100,
      y: 50,
      width: 640,
      height: 360,
    };
    let (session, _) = record(&output, Some(region), 1);
    assert_eq!((session.gpu.width(), session.gpu.height()), (640, 360));
    assert!(session.snapshot.frames_encoded >= 50);
  }

  #[test]
  fn unsupported_requests_are_refused_before_any_file_exists() {
    let directory = tempfile::tempdir().expect("directory");
    let output = directory.path().join("refused.mp4");
    let cases = [
      SessionSpec {
        capture: CaptureKind::Auto,
        ..spec(output.clone(), None)
      },
      SessionSpec {
        encoder: EncoderKind::Nvenc,
        ..spec(output.clone(), None)
      },
      SessionSpec {
        quality: Quality::Vbr { bitrate: 8_000_000 },
        ..spec(output.clone(), None)
      },
    ];
    for spec in cases {
      let error = PreparedSession::prepare(
        spec,
        Source::Synthetic,
        Arc::new(Interrupts::default()),
        Arc::new(Watchdog::default()),
      )
      .err()
      .expect("refused");
      assert_eq!(error.kind, ErrorKind::Capability, "{error}");
    }
    assert!(!output.exists());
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
  use ashpd::desktop::{
    PersistMode,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
  };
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
    let output = std::env::var_os("FLINCH_LINUX_SESSION_SAMPLE")
      .map(std::path::PathBuf::from)
      .unwrap_or_else(|| std::env::temp_dir().join("flinch-portal.mp4"));
    let spec = SessionSpec {
      capture: CaptureKind::Auto,
      ..tests::spec(output, None)
    };
    let started = Instant::now();
    let (session_state, check) = tests::record_from(spec, Source::ScreenCast { remote, node }, 5);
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
