//! Prepare for the software pipeline (Linux and macOS): the session's pieces for the shared
//! recorder from a platform's screen stream or the synthetic source, its encoder and its audio.
//! Each platform checks what it can record, opens its stream and its encoder; the artifact,
//! pictures, audio and reports are made here.
use super::frames::{Absent, Capture, FixedDisplay, Frames, NoGpuTimers, Synthetic};
use super::resources::Resources;
use crate::audio::service::{AudioPlatform, AudioService, Inputs};
use crate::{
  EngineError, Result,
  artifact::{self, SessionArtifact},
  control::Interrupts,
  metrics::{PrepareStages, timings::Timings},
  recorder::{Media, Picture, Prepared, PreparedSession, VideoEncoder},
  types::*,
  watchdog::Watchdog,
};
use std::{cell::Cell, sync::Arc, time::Instant};

/// The synthetic source's picture size.
pub(crate) const SYNTHETIC_DISPLAY: (u32, u32) = (1280, 720);

/// What a platform's session records with, for `source-formats.json`.
pub(crate) struct Backend {
  /// The screen stream's name, such as "pipewire".
  pub(crate) stream: &'static str,
  /// The encoder's library, such as "x264".
  pub(crate) encoder_library: &'static str,
  /// The encoder's speed preset, where it has one.
  pub(crate) preset: Option<&'static str>,
}

/// Where a session's pictures come from.
pub(crate) enum Source<O> {
  Synthetic,
  /// What the platform opens its screen stream from.
  Stream(O),
}

/// A platform's part of Prepare.
pub(crate) trait Platform: Media<Gpu = Frames, Compositor = Absent> {
  /// The screen stream behind `Capture::Stream`.
  type Stream;
  /// What the worker was given to open its screen stream from.
  type Opening;
  type AudioPlatform: AudioPlatform;
  /// Refuses what this platform cannot record from its source, before anything is opened.
  /// `opening` is `None` for the synthetic source.
  fn check(spec: &SessionSpec, opening: Option<&Self::Opening>) -> Result<()>;
  /// The click highlights for a session recording `opening` that asks for them.
  fn clicks(opening: &Self::Opening) -> Option<Self::Clicks>;
  /// Opens the screen stream and gives its picture size.
  fn open(opening: Self::Opening, spec: &SessionSpec) -> Result<(Self::Stream, (u32, u32))>;
  /// The recorded region in the stream's pixels, for a region in the monitor's pixels and a
  /// stream of `display` size. They are the same where the stream is the monitor at its size.
  fn stream_region(
    _stream: &Self::Stream,
    region: Region,
    _spec: &SessionSpec,
    _display: (u32, u32),
  ) -> Region {
    region
  }
  /// Opens the encoder for `width` x `height` and gives the encoder it selected.
  fn encoder(width: u32, height: u32, spec: &SessionSpec) -> Result<(Self::Encoder, EncoderKind)>;
  /// What the session records with; `stream` is `None` for the synthetic source.
  fn backend(stream: Option<&Self::Stream>) -> Backend;
}

pub(crate) fn prepare<P>(
  mut spec: SessionSpec,
  source: Source<P::Opening>,
  interrupts: Arc<Interrupts>,
  watchdog: Arc<Watchdog>,
) -> Result<PreparedSession<P>>
where
  P: Platform<
      Capture = Capture<<P as Platform>::Stream>,
      Audio = AudioService<<P as Platform>::AudioPlatform>,
      GpuTimers = NoGpuTimers,
      Resources = Resources,
    >,
  P::Encoder: VideoEncoder<Frames>,
{
  interrupts.checkpoint("prepare", false)?;
  let origin = Instant::now();
  let last = Cell::new(origin);
  let lap = || {
    let now = Instant::now();
    now.duration_since(last.replace(now)).as_micros() as u64
  };
  let mut stages = PrepareStages::default();
  spec.validate()?;
  let synthetic = matches!(source, Source::Synthetic);
  P::check(
    &spec,
    match &source {
      Source::Synthetic => None,
      Source::Stream(opening) => Some(opening),
    },
  )?;
  stages.validate_us = lap();
  let mut clicks = None;
  let (capture, display) = match source {
    Source::Synthetic => (
      Capture::Synthetic(Synthetic::new(spec.fps)),
      SYNTHETIC_DISPLAY,
    ),
    Source::Stream(opening) => {
      clicks = if spec.clicks {
        P::clicks(&opening)
      } else {
        None
      };
      let (stream, size) = P::open(opening, &spec)?;
      spec.region = spec
        .region
        .map(|region| P::stream_region(&stream, region, &spec, size));
      (Capture::Stream(stream), size)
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
        "synthetic": synthetic,
      }),
    )?;
    stages.artifact_us = lap();
    let gpu = Frames::new(display, spec.region, spec.fps)?;
    stages.gpu_us = lap();
    interrupts.checkpoint("prepare capture", false)?;
    let requested = spec.encoder;
    let (encoder, selected) = P::encoder(gpu.width(), gpu.height(), &spec)?;
    let spec = SessionSpec {
      encoder: selected,
      ..spec
    };
    stages.encoder_us = lap();
    interrupts.checkpoint("prepare encoder", false)?;
    let aac = if spec.audio_track() {
      let audio = AudioService::<P::AudioPlatform>::new_with_watchdog(
        synthetic,
        Inputs::of(&spec),
        watchdog.clone(),
      )?;
      stages.audio_us = Some(lap());
      Some(audio)
    } else {
      None
    };
    let backend = P::backend(match &capture {
      Capture::Stream(stream) => Some(stream),
      Capture::Synthetic(_) => None,
    });
    artifact::write_json(
      &artifact.directory.join("source-formats.json"),
      &serde_json::json!({
        "capture": spec.capture,
        "backend": if synthetic { "synthetic" } else { backend.stream },
        "encoder": spec.encoder,
        "encoder_library": backend.encoder_library,
        "preset": backend.preset,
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
        selected: Some(selected),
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
    PreparedSession::assemble(Prepared {
      capture,
      encoder,
      aac,
      compositor: None,
      clicks,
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

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) mod tests {
  use super::*;
  use crate::ErrorKind;
  #[cfg(target_os = "linux")]
  use crate::linux::session::{PreparedSession, Source};
  #[cfg(target_os = "macos")]
  use crate::macos::session::{PreparedSession, Source};
  use std::time::Duration;

  pub(crate) fn spec(output: std::path::PathBuf, region: Option<Region>) -> SessionSpec {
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
      separate_audio: false,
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

  pub(crate) fn record_from(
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
    let output = std::env::var_os("FLINCH_SESSION_SAMPLE")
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
    let output = std::env::var_os("FLINCH_AUDIO_SAMPLE")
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
  fn separate_audio_tracks_follow_the_mix_and_only_the_mix_plays() {
    let directory = tempfile::tempdir().expect("directory");
    let output = directory.path().join("tracks.mp4");
    // The session's own stop check covers every track's span and packet count.
    let (_, check) = record_from(
      SessionSpec {
        audio: true,
        microphone: true,
        separate_audio: true,
        ..spec(output.clone(), None)
      },
      Source::Synthetic,
      2,
    );
    assert_eq!(check.tracks, 4);
    let headers = || {
      let bytes = std::fs::read(&output).expect("file");
      let found: Vec<(bool, u8)> = bytes
        .windows(4)
        .enumerate()
        .filter(|(_, kind)| kind == b"tkhd")
        .map(|(at, _)| (bytes[at + 7] & 1 == 1, bytes[at + 39]))
        .collect();
      found
    };
    // (switched on, alternate group)
    let written = [(true, 0), (true, 1), (false, 1), (false, 1)];
    assert_eq!(headers(), written);
    // The correction Windows' files need finds these already right.
    crate::interop::prefer_first_audio(&output).expect("checked");
    assert_eq!(headers(), written);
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
