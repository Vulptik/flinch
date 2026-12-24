//! One recording session's owner loop, shared by every platform: slot pacing and phase lock,
//! pause and stop cuts, capture recovery, encoder drain and file finalization. A platform supplies
//! its capture, GPU, encoder, container and audio pieces through [`Media`].
use crate::{
  EngineError, ErrorKind, Result,
  artifact::{self, SessionArtifact},
  audio::normalize::AudioDiagnostics,
  control::Interrupts,
  keyframes::{KeyframePacer, Keyframes},
  limits,
  metrics::{
    EncoderReport, ReportSlot, WriterReport,
    resources::{GpuMemory, ProcessResources},
    timings::Timings,
  },
  thumbnail::Thumbnail,
  time::{self, Scheduler, Timeline},
  types::*,
  watchdog::{Stage, Watchdog},
};
use std::{
  path::Path,
  sync::Arc,
  time::{Duration, Instant},
};

#[derive(Clone, Debug, Default)]
pub struct PointerShape {
  // The pointer image, read and drawn by the Windows compositor; Linux captures embed the cursor.
  #[cfg(windows)]
  pub kind: u32,
  #[cfg(windows)]
  pub width: u32,
  #[cfg(windows)]
  pub height: u32,
  #[cfg(windows)]
  pub pitch: u32,
  #[cfg(windows)]
  pub bytes: Vec<u8>,
  pub x: i32,
  pub y: i32,
  pub visible: bool,
  pub generation: u64,
}
pub enum Acquisition {
  New { source_qpc_100ns: Option<u64> },
  Unchanged,
}

/// A platform's pieces of a recording session.
pub(crate) trait Media: Sized {
  type Gpu: Picture;
  type Capture: CaptureSource<Self::Gpu>;
  type Compositor: CursorLayer<Self::Gpu>;
  type Clicks: ClickOverlay<Self::Gpu>;
  type GpuTimers: GpuClock<Self::Gpu>;
  type Encoder: VideoEncoder<Self::Gpu>;
  type Writer: PacketWriter;
  type Audio: AudioSource;
  type Resources: ResourceSource;
  type Waiter: Pacer;
  /// The session clock in 100 ns units (QPC on Windows).
  fn qpc() -> Result<u64>;
  /// The source was withdrawn and may be recreated (Windows: duplication access lost).
  fn access_lost(error: &EngineError) -> bool;
  /// The source is refused for now and is retried with no deadline (Windows: the secure desktop).
  fn access_denied(error: &EngineError) -> bool;
  /// The worker loop's short poll timer.
  fn waiter() -> Result<Self::Waiter>;
}

/// The desktop cache, the converted surface pool and the conversion between them.
pub(crate) trait Picture {
  type Texture;
  fn desktop(&self) -> &Self::Texture;
  fn surfaces(&self) -> &[Self::Texture];
  fn width(&self) -> u32;
  fn height(&self) -> u32;
  /// Repeats the picture in surface `source` into surface `target`.
  fn copy_surface(&self, target: u32, source: u32);
  fn convert(&self, source: &Self::Texture, slot: usize) -> Result<()>;
  /// Submits recorded work before the encoder reads a surface; it does not wait for completion.
  fn flush(&self);
  /// The Stop thumbnail from surface `slot`, written into `directory`.
  fn last_frame(&self, slot: u32, directory: &Path) -> Result<Thumbnail>;
}

pub(crate) trait CaptureSource<G> {
  fn start(&self) -> Result<()>;
  fn stop(&mut self) -> Result<()>;
  fn acquire(&mut self, gpu: &G) -> Result<Acquisition>;
  fn valid(&self) -> bool;
  fn pointer(&self) -> &PointerShape;
  fn pointer_mut(&mut self) -> &mut PointerShape;
  fn synthetic_index(&mut self, index: u64);
  fn take_presents(&mut self) -> u32;
  fn take_pointer_failures(&mut self) -> Vec<EngineError>;
}

pub(crate) trait CursorLayer<G: Picture> {
  fn compose<'a>(&mut self, gpu: &'a G, shape: &PointerShape) -> Result<&'a G::Texture>;
}

pub(crate) trait ClickOverlay<G: Picture> {
  fn tick(&mut self, now: u64) -> bool;
  fn pause(&mut self);
  fn paint<'a>(&mut self, gpu: &'a G, source: &'a G::Texture, now: u64) -> Result<&'a G::Texture>;
}

pub(crate) trait GpuClock<G> {
  fn begin(&mut self, gpu: &G) -> Option<usize>;
  fn end(&self, gpu: &G, index: usize);
  fn collect(&mut self, gpu: &G, timings: &mut Timings) -> Result<()>;
}

pub(crate) trait VideoEncoder<G: Picture> {
  fn busy(&self, slot: u32) -> bool;
  fn submit_with_source(
    &self,
    texture: &G::Texture,
    slot: u32,
    pts: u64,
    duration: u64,
    key: bool,
    source_qpc_100ns: Option<u64>,
  ) -> Result<bool>;
  fn poll(&mut self) -> Result<Option<EncodedPacket>>;
  fn extra(&self) -> &[u8];
  fn drain(&self) -> Result<bool>;
  fn drained(&self) -> bool;
  fn cancel(&self);
  fn report(&self) -> Result<Option<EncoderReport>>;
}

pub(crate) trait PacketWriter: Sized {
  fn start_with_watchdog(
    path: &Path,
    dimensions: (u32, u32, u32),
    extra: Vec<u8>,
    audio: Option<AudioLayout>,
    watchdog: Arc<Watchdog>,
  ) -> Result<Self>;
  fn push(&self, packet: EncodedPacket) -> Result<()>;
  fn check(&self) -> Result<()>;
  fn metrics_handle(&self) -> Arc<ReportSlot<WriterReport>>;
  fn finish_cancellable(
    self,
    deadline: Instant,
    video_end: Option<u64>,
    checkpoint: impl Fn() -> Result<()>,
  ) -> Result<()>;
}

pub(crate) trait AudioSource {
  fn extra(&self) -> &[u8];
  fn start(&self) -> Result<()>;
  fn map(&self, qpc: u64, media: u64) -> Result<()>;
  fn pause(&self, cut: u64) -> Result<()>;
  fn finish(&self, cut: u64) -> Result<()>;
  fn microphone(&self, audible: bool, media: u64) -> Result<()>;
  /// The microphone is gone right now.
  fn microphone_lost(&self) -> bool;
  /// The microphone was gone at some point.
  fn microphone_interrupted(&self) -> bool;
  fn advance(&self, until: u64);
  fn poll(&self) -> Result<Option<EncodedPacket>>;
  fn counts(&self) -> (u64, u64);
  fn diagnostics(&self) -> AudioDiagnostics;
  fn cancel(&self);
}

pub(crate) trait ResourceSource {
  fn sample_detailed(&mut self) -> Result<(f64, ProcessResources)>;
}

pub(crate) trait Pacer {
  fn wait(&self, microseconds: u32) -> Result<()>;
}

/// The displays a session records, for topology checks and capture recreation.
pub(crate) trait DisplaySource<M: Media> {
  fn check(&self, gpu: &M::Gpu) -> Result<()>;
  fn recreate(&self, gpu: &M::Gpu, spec: &SessionSpec) -> Result<M::Capture>;
  fn memory(&self) -> Result<Option<GpuMemory>> {
    Ok(None)
  }
}

pub(crate) struct PreparedSession<M: Media> {
  pub(crate) capture: M::Capture,
  pub(crate) encoder: M::Encoder,
  pub(crate) writer: Option<M::Writer>,
  pub(crate) aac: Option<M::Audio>,
  pub(crate) compositor: Option<M::Compositor>,
  pub(crate) clicks: Option<M::Clicks>,
  pub(crate) gpu: M::Gpu,
  pub artifact: SessionArtifact,
  pub snapshot: SessionSnapshot,
  pub(crate) spec: SessionSpec,
  pub(crate) timeline: Timeline,
  pub(crate) scheduler: Scheduler,
  pub(crate) epoch: u64,
  pub(crate) active_qpc: u64,
  pub(crate) active_media: u64,
  pub(crate) first_encoded: bool,
  pub(crate) last_progress: Instant,
  pub(crate) last_slot: Option<u32>,
  pub(crate) keyframes: KeyframePacer,
  /// The last frame's picture, written at Stop for the saved recording's notification.
  pub(crate) thumbnail: Option<crate::thumbnail::Thumbnail>,
  pub(crate) last_source_qpc_100ns: Option<u64>,
  /// PTS of the latest dated slot; an earlier redate must stay after it.
  pub(crate) last_dated: Option<u64>,
  /// Present-phase tracking under the hybrid sync policy; `None` when the display's rate is not a
  /// whole multiple of the frame rate, or for synthetic sources.
  pub(crate) phase_lock: Option<time::PhaseLock>,
  /// Packets given to the writer, by `Track::index`.
  pub(crate) audio_packets_queued: [u64; Track::COUNT],
  pub(crate) conversion_dirty: bool,
  pub(crate) content_dirty: bool,
  pub(crate) capture_recovery: Option<CaptureRecovery>,
  pub(crate) last_cursor: Option<(i32, i32, bool, u64)>,
  pub(crate) display: Box<dyn DisplaySource<M>>,
  pub(crate) timings: Timings,
  pub(crate) gpu_timers: M::GpuTimers,
  pub(crate) resources: M::Resources,
  pub(crate) start_requested: Option<Instant>,
  pub(crate) journal: artifact::Journal,
  pub(crate) interrupts: Arc<Interrupts>,
  pub(crate) watchdog: Arc<Watchdog>,
  pub(crate) writer_metrics: Option<Arc<crate::metrics::ReportSlot<crate::metrics::WriterReport>>>,
}
pub(crate) struct CaptureRecovery {
  /// Start of the window in which a valid replacement frame must arrive; it restarts after each
  /// refusal while the secure desktop shows.
  pub(crate) since: Instant,
  /// Ordinary recreation attempts made (refusals while the secure desktop shows are not counted).
  pub(crate) attempts: u8,
  pub(crate) original: EngineError,
  /// The latest failure, reported if recovery gives up.
  pub(crate) last: EngineError,
  /// The lost source is released and no replacement is running: hold the last picture.
  pub(crate) released: bool,
  pub(crate) next_attempt: Instant,
  /// Windows has refused duplication since then (secure desktop): no deadline applies, as the
  /// prompt can stay up for as long as the user leaves it.
  pub(crate) denied_since: Option<Instant>,
}
/// What a platform's Prepare acquired, for [`PreparedSession::assemble`].
pub(crate) struct Prepared<M: Media> {
  pub(crate) capture: M::Capture,
  pub(crate) encoder: M::Encoder,
  pub(crate) aac: Option<M::Audio>,
  pub(crate) compositor: Option<M::Compositor>,
  pub(crate) clicks: Option<M::Clicks>,
  pub(crate) gpu: M::Gpu,
  pub(crate) artifact: SessionArtifact,
  pub(crate) snapshot: SessionSnapshot,
  pub(crate) spec: SessionSpec,
  pub(crate) phase_lock: Option<time::PhaseLock>,
  pub(crate) display: Box<dyn DisplaySource<M>>,
  pub(crate) timings: Timings,
  pub(crate) gpu_timers: M::GpuTimers,
  pub(crate) resources: M::Resources,
  pub(crate) journal: artifact::Journal,
  pub(crate) interrupts: Arc<Interrupts>,
  pub(crate) watchdog: Arc<Watchdog>,
}
impl<M: Media> PreparedSession<M> {
  /// A Ready session from what Prepare acquired, with its timeline and counters at their start.
  pub(crate) fn assemble(prepared: Prepared<M>) -> Result<Self> {
    let Prepared {
      capture,
      encoder,
      aac,
      compositor,
      clicks,
      gpu,
      artifact,
      snapshot,
      spec,
      phase_lock,
      display,
      timings,
      gpu_timers,
      resources,
      journal,
      interrupts,
      watchdog,
    } = prepared;
    Ok(Self {
      capture,
      encoder,
      writer: None,
      aac,
      compositor,
      clicks,
      gpu,
      artifact,
      snapshot,
      scheduler: Scheduler::new(spec.fps)?,
      keyframes: KeyframePacer::new(spec.fps, Keyframes::Adaptive),
      spec,
      timeline: Timeline::default(),
      epoch: 0,
      active_qpc: 0,
      active_media: 0,
      first_encoded: false,
      last_progress: Instant::now(),
      last_slot: None,
      thumbnail: None,
      last_source_qpc_100ns: None,
      last_dated: None,
      phase_lock,
      audio_packets_queued: [0; Track::COUNT],
      conversion_dirty: true,
      content_dirty: true,
      capture_recovery: None,
      last_cursor: None,
      display,
      timings,
      gpu_timers,
      resources,
      start_requested: None,
      journal,
      interrupts,
      watchdog,
      writer_metrics: None,
    })
  }
}
impl<M: Media> PreparedSession<M> {
  pub(crate) fn start(&mut self) -> Result<()> {
    let _native = self.watchdog.begin(Stage::Capture, limits::START_TIMEOUT)?;
    self.interrupts.checkpoint("start", false)?;
    self.start_requested = Some(Instant::now());
    self.snapshot.first_media.start_qpc_100ns = Some(M::qpc()?);
    self.capture.start()?;
    if let Some(audio) = &self.aac {
      audio.start()?;
    }
    let start = Instant::now();
    while !self.capture.valid() {
      self.interrupts.checkpoint("first frame", false)?;
      self.acquire()?;
      if start.elapsed() > limits::START_TIMEOUT {
        return Err(EngineError::new(
          ErrorKind::Timeout,
          "first frame",
          "No valid capture frame arrived",
        ));
      }
      std::thread::sleep(Duration::from_millis(1));
    }
    self.interrupts.checkpoint("start sources", false)?;
    self.snapshot.first_media.capture_qpc_100ns = Some(M::qpc()?);
    self.epoch = M::qpc()?;
    self.last_progress = Instant::now();
    self.active_qpc = self.epoch;
    if let Some(audio) = &self.aac {
      audio.map(self.epoch, 0)?;
    }
    self.timeline.start(self.epoch)?;
    self.snapshot.state = SessionState::Starting;
    Ok(())
  }
  pub(crate) fn audio_packets(&mut self) -> Result<()> {
    if self.writer.is_none() {
      return Ok(());
    }
    if let Some(audio) = &self.aac {
      for _ in 0..100 {
        let Some(packet) = audio.poll()? else {
          break;
        };
        let track = packet.track.index();
        self
          .writer
          .as_ref()
          .ok_or_else(|| EngineError::protocol("Writer unavailable"))?
          .push(packet)?;
        self.audio_packets_queued[track] = self.audio_packets_queued[track]
          .checked_add(1)
          .ok_or_else(|| EngineError::protocol("Audio packet counter overflow"))?;
      }
      (self.snapshot.audio_frames, self.snapshot.audio_silence) = audio.counts();
      self.snapshot.audio_diagnostics = audio.diagnostics();
      self.snapshot.microphone_lost = audio.microphone_lost();
      self.snapshot.microphone_interrupted = audio.microphone_interrupted();
    }
    Ok(())
  }
  pub(crate) fn write_audio(&mut self, until: u64) -> Result<()> {
    if let Some(audio) = &self.aac {
      audio.advance(until);
    }
    Ok(())
  }
  pub(crate) fn tick(&mut self) -> Result<bool> {
    self.tick_before(None)
  }
  /// Phase-lock sampling delay for the next slot (zero without a lock). Its nominal media time is
  /// mapped to QPC through this tick's own (now, elapsed) observation of the active span. The
  /// delay is below one frame period, so a pause or stop cut never loses the slot before it.
  pub(crate) fn slot_delay(&self, now: u64, elapsed: u64, nominal: u64) -> Result<u64> {
    let Some(lock) = &self.phase_lock else {
      return Ok(0);
    };
    let qpc = now
      .checked_add(nominal)
      .and_then(|value| value.checked_sub(elapsed))
      .ok_or_else(|| EngineError::protocol("Slot time precedes the clock origin"))?;
    Ok(lock.delay(qpc))
  }
  /// A locked slot that captured the present after or before the one it aimed at is dated on the
  /// present it shows. An earlier present counts only when it arrived for this slot.
  pub(crate) fn dated_by_capture(
    &mut self,
    now: u64,
    elapsed: u64,
    delay: u64,
    slot: time::Slot,
    fresh: bool,
  ) -> Result<time::Slot> {
    let Some(lock) = &mut self.phase_lock else {
      return Ok(slot);
    };
    // A due slot's dated PTS is never after the current media time.
    let sample = elapsed
      .checked_sub(slot.pts)
      .and_then(|behind| now.checked_sub(behind))
      .ok_or_else(|| EngineError::protocol("Sampled slot precedes the clock origin"))?;
    if let Some(shift) = lock.late_capture(delay, sample, self.last_source_qpc_100ns) {
      self.snapshot.phase_lock = Some(lock.report());
      return slot.sampled(shift);
    }
    let back = if fresh {
      lock.early_capture(sample, self.last_source_qpc_100ns)
    } else {
      None
    };
    let Some(back) = back.filter(|back| {
      slot
        .pts
        .checked_sub(*back)
        .is_some_and(|pts| self.last_dated.is_none_or(|last| pts > last))
    }) else {
      return Ok(slot);
    };
    lock.record_early();
    self.snapshot.phase_lock = Some(lock.report());
    slot.earlier(back)
  }
  pub(crate) fn tick_before(&mut self, cutoff: Option<u64>) -> Result<bool> {
    let limit = if self.snapshot.state == SessionState::Starting {
      limits::START_TIMEOUT
    } else {
      limits::CONTROL_TIMEOUT
    };
    let _native = self.watchdog.begin(Stage::Capture, limit)?;
    self.gpu_timers.collect(&self.gpu, &mut self.timings)?;
    let now = M::qpc()?;
    let elapsed = self.timeline.at(now)?;
    self.audio_packets()?;
    if self.timeline.paused() {
      if let Some(clicks) = &mut self.clicks {
        clicks.pause();
      }
      self.acquire()?;
    }
    if !self.timeline.paused() && cutoff.is_none_or(|cut| elapsed < cut) {
      let delay = self.slot_delay(now, elapsed, self.scheduler.next_time()?)?;
      // A slot is due only once its sampling instant has passed; saturating here made the
      // first slot due at once and dated it after the current media time.
      if let Some(due_at) = elapsed.checked_sub(delay)
        && let Some(slot) = self.scheduler.due(due_at)?
      {
        // A locked slot is dated when it was sampled (zero delay without a lock), with the delay
        // that made it due: after skipped slots the due slot's own delay can differ, and would
        // date it after the current media time.
        if let Some(lock) = &mut self.phase_lock {
          lock.commit(delay);
        }
        let slot = slot.sampled(delay)?;
        if self.spec.trace_frames {
          self.journal.push(&serde_json::json!({"kind":"frame_slot","qpc_100ns":now,"index":slot.index,"pts":slot.pts,"skipped":slot.skipped}))?;
        }
        self.capture.synthetic_index(slot.index);
        let fresh = matches!(self.acquire()?, Acquisition::New { .. });
        let slot = self.dated_by_capture(now, elapsed, delay, slot, fresh)?;
        self.last_dated = Some(slot.pts);
        self.record_lost_slots(slot.skipped)?;
        let pointer = self.capture.pointer();
        let cursor_key = (pointer.x, pointer.y, pointer.visible, pointer.generation);
        if self.last_cursor != Some(cursor_key) {
          self.snapshot.cursor_updates += 1;
        }
        self.conversion_dirty |= self.compositor.is_some() && self.last_cursor != Some(cursor_key);
        if let Some(clicks) = &mut self.clicks {
          self.conversion_dirty |= clicks.tick(now);
        }
        let dirty = self.conversion_dirty;
        let pool = 0..self.gpu.surfaces().len() as u32;
        // While a lost source is recovering, the last converted picture is repeated, for
        // example while Windows withholds the desktop for a UAC prompt.
        let holding =
          !self.capture.valid() && self.capture_recovery.is_some() && self.last_slot.is_some();
        let index = if !self.capture.valid() && !holding {
          None
        } else if !dirty || holding {
          self
            .last_slot
            .filter(|i| !self.encoder.busy(*i))
            .or_else(|| pool.clone().find(|i| !self.encoder.busy(*i)))
        } else {
          pool.clone().find(|i| !self.encoder.busy(*i))
        };
        if let Some(index) = index {
          if (!dirty || holding) && self.last_slot.is_some() {
            let previous = self
              .last_slot
              .ok_or_else(|| EngineError::protocol("Missing NV12 cache"))?;
            if previous != index {
              self.gpu.copy_surface(index, previous);
            }
          } else {
            let source = if let Some(compositor) = &mut self.compositor {
              compositor.compose(&self.gpu, self.capture.pointer())?
            } else {
              self.gpu.desktop()
            };
            let source = match &mut self.clicks {
              Some(clicks) => clicks.paint(&self.gpu, source, now)?,
              None => source,
            };
            let conversion = Instant::now();
            let query = self.gpu_timers.begin(&self.gpu);
            self.gpu.convert(source, index as usize)?;
            if let Some(query) = query {
              self.gpu_timers.end(&self.gpu, query);
            } else {
              self.timings.gpu_samples_skipped += 1;
            }
            self
              .timings
              .conversion_submit
              .record(conversion.elapsed().as_micros() as u64);
          }
          self.last_slot = Some(index);
          self.conversion_dirty = false;
          self.last_cursor = Some(cursor_key);
          // Publish recorded GPU commands before the encoder's native owner consumes the texture.
          self.gpu.flush();
          let keyframe = self.keyframes.due(slot.index);
          if self.encoder.submit_with_source(
            &self.gpu.surfaces()[index as usize],
            index,
            slot.pts,
            slot.duration,
            keyframe,
            self.last_source_qpc_100ns,
          )? {
            if keyframe {
              self.keyframes.submitted(slot.index);
            }
            if self.spec.trace_frames {
              self.journal.push(&serde_json::json!({"kind":"video_input_queued","index":slot.index,"source_qpc_100ns":self.last_source_qpc_100ns,"presents":self.capture.take_presents(),"queued_qpc_100ns":M::qpc()?}))?;
            }
            if self.content_dirty {
              self.snapshot.frames_new += 1;
            } else {
              self.snapshot.frames_reused += 1;
            }
            self.content_dirty = false;
          } else {
            self.record_lost_slots(1)?;
          }
        } else {
          self.record_lost_slots(1)?;
        }
      }
      self.write_audio(elapsed.saturating_sub(time::SECOND / 20))?;
    }
    let mut first = false;
    for _ in 0..16 {
      let Some(packet) = self.encoder.poll()? else {
        break;
      };
      self.snapshot.frames_encoded += 1;
      self
        .keyframes
        .encoded(packet.keyframe, packet.data.len() as u64);
      self.last_progress = Instant::now();
      if self.writer.is_none() {
        self.writer = Some(M::Writer::start_with_watchdog(
          &self.artifact.partial,
          (self.gpu.width(), self.gpu.height(), self.spec.fps),
          self.encoder.extra().to_vec(),
          self.aac.as_ref().map(|audio| AudioLayout {
            extra: audio.extra().to_vec(),
            tracks: self.spec.audio_tracks(),
          }),
          self.watchdog.clone(),
        )?);
        self.writer_metrics = self.writer.as_ref().map(PacketWriter::metrics_handle);
      }
      self
        .writer
        .as_ref()
        .ok_or_else(|| EngineError::protocol("Writer unavailable"))?
        .push(packet)?;
      if !self.first_encoded {
        if let Some(start) = self.start_requested.take() {
          self
            .timings
            .first_frame
            .record(start.elapsed().as_micros() as u64);
        }
        self.first_encoded = true;
        first = true;
      }
    }
    if let Some(writer) = &self.writer {
      writer.check()?;
    }
    if !self.timeline.paused()
      && self.capture.valid()
      && self.last_progress.elapsed() > limits::ENCODER_STALL_TIMEOUT
    {
      return Err(EngineError::new(
        ErrorKind::Timeout,
        "encoder",
        format!(
          "No compressed frame for {} seconds",
          limits::ENCODER_STALL_TIMEOUT.as_secs()
        ),
      ));
    }
    self.snapshot.media_100ns = cutoff.map_or(elapsed, |cut| elapsed.min(cut));
    Ok(first)
  }
  pub(crate) fn check_topology(&self) -> Result<()> {
    self.display.check(&self.gpu)
  }
  pub(crate) fn record_lost_slots(&mut self, count: u64) -> Result<()> {
    if count != 0 {
      self.snapshot.slots_dropped = self
        .snapshot
        .slots_dropped
        .checked_add(count)
        .ok_or_else(|| EngineError::protocol("Lost-slot counter overflow"))?;
      self.snapshot.degraded = true;
    }
    Ok(())
  }
  pub(crate) fn acquire(&mut self) -> Result<Acquisition> {
    self.check_capture_recovery()?;
    let result = self.acquire_frame()?;
    self.check_capture_recovery()?;
    for error in self.capture.take_pointer_failures() {
      self
        .journal
        .push(&serde_json::json!({"kind":"pointer_seed_failed","error":&error}))?;
    }
    if self.capture.valid() && self.capture_recovery.take().is_some() {
      // Source downtime is measured as lost slots; give resumed production its own output-progress budget.
      self.last_progress = Instant::now();
    }
    if let Acquisition::New { source_qpc_100ns } = &result {
      self.last_source_qpc_100ns = *source_qpc_100ns;
      if let (Some(lock), Some(present)) = (&mut self.phase_lock, source_qpc_100ns) {
        lock.observe(*present);
        self.snapshot.phase_lock = Some(lock.report());
      }
      // A full pool or a pause must not forget a newer desktop already copied to the GPU cache.
      self.conversion_dirty = true;
      self.content_dirty = true;
    }
    Ok(result)
  }
  pub(crate) fn check_capture_recovery(&self) -> Result<()> {
    if let Some(recovery) = &self.capture_recovery
      && recovery.denied_since.is_none()
      && recovery.since.elapsed() >= limits::CONTROL_TIMEOUT
    {
      let mut error = recovery.original.clone();
      error
        .reason
        .push_str("; no valid replacement capture frame within two seconds");
      return Err(error);
    }
    Ok(())
  }
  pub(crate) fn acquire_frame(&mut self) -> Result<Acquisition> {
    // Between recreation attempts the lost source is already released: hold the last picture.
    if let Some(recovery) = &self.capture_recovery
      && recovery.released
    {
      if Instant::now() < recovery.next_attempt {
        return Ok(Acquisition::Unchanged);
      }
      return self.recreate_capture();
    }
    match self.capture.acquire(&self.gpu) {
      Ok(value) => Ok(value),
      Err(error) => {
        if !self.spec.capture.is_duplication() || !M::access_lost(&error) {
          return Err(self.capture_recovery_error(error));
        }
        if self.capture_recovery.is_none() {
          let now = Instant::now();
          self.capture_recovery = Some(CaptureRecovery {
            since: now,
            attempts: 0,
            original: error.clone(),
            last: error.clone(),
            released: false,
            next_attempt: now,
            denied_since: None,
          });
          self
            .journal
            .push(&serde_json::json!({"kind":"capture_recovery","error":&error}))
            .map_err(|diagnostic| self.capture_recovery_error(diagnostic))?;
        }
        self.release_lost_capture(error)?;
        self.recreate_capture()
      },
    }
  }
  /// Windows refuses a second duplication of an output this process still duplicates, so every
  /// part of the lost composite is released before any part is recreated. The pointer generation
  /// survives the stop and still seeds the replacement's.
  pub(crate) fn release_lost_capture(&mut self, cause: EngineError) -> Result<()> {
    self
      .capture
      .stop()
      .map_err(|error| self.capture_recovery_error(error))?;
    let recovery = self.recovery_mut()?;
    recovery.released = true;
    recovery.last = cause;
    Ok(())
  }
  pub(crate) fn recovery_mut(&mut self) -> Result<&mut CaptureRecovery> {
    self
      .capture_recovery
      .as_mut()
      .ok_or_else(|| EngineError::protocol("Capture recovery context missing"))
  }
  /// One recreation attempt. A refusal while the secure desktop shows keeps holding the last
  /// picture and retries on a steady timer; other failures have a bounded number of spaced attempts.
  pub(crate) fn recreate_capture(&mut self) -> Result<Acquisition> {
    let recovery = self.recovery_mut()?;
    if recovery.attempts >= limits::CAPTURE_RECREATION_ATTEMPTS {
      let last = recovery.last.clone();
      return Err(self.capture_recovery_error(last));
    }
    self
      .check_topology()
      .map_err(|error| self.capture_recovery_error(error))?;
    let now = Instant::now();
    match self.display.recreate(&self.gpu, &self.spec) {
      Err(error) if M::access_denied(&error) => {
        self.snapshot.degraded = true;
        let recovery = self.recovery_mut()?;
        let first = recovery.denied_since.is_none();
        recovery.denied_since.get_or_insert(now);
        recovery.since = now;
        recovery.next_attempt = now + limits::CAPTURE_DENIED_RETRY;
        recovery.last = error.clone();
        if first {
          self
            .journal
            .push(&serde_json::json!({"kind":"capture_access_denied","error":&error}))
            .map_err(|diagnostic| self.capture_recovery_error(diagnostic))?;
        }
        Ok(Acquisition::Unchanged)
      },
      Err(error) => self.failed_attempt(error, now),
      Ok(mut capture) => {
        let recovery = self.recovery_mut()?;
        recovery.attempts += 1;
        recovery.released = false;
        recovery.since = now;
        let held = recovery.denied_since.take();
        if let Some(denied) = held {
          self
            .journal
            .push(&serde_json::json!({"kind":"capture_access_restored","held_ms":denied.elapsed().as_millis() as u64}))
            .map_err(|diagnostic| self.capture_recovery_error(diagnostic))?;
        }
        capture.pointer_mut().generation = self
          .capture
          .pointer()
          .generation
          .checked_add(1)
          .ok_or_else(|| {
            EngineError::protocol("Pointer revision overflow during source recreation")
          })
          .map_err(|error| self.capture_recovery_error(error))?;
        self.capture = capture;
        self.last_source_qpc_100ns = None;
        self.conversion_dirty = true;
        self
          .capture
          .start()
          .map_err(|error| self.capture_recovery_error(error))?;
        self.snapshot.degraded = true;
        match self.capture.acquire(&self.gpu) {
          Ok(value) => Ok(value),
          // Access can be lost again during the same transition: release and try once more.
          Err(error) if M::access_lost(&error) => {
            self.release_lost_capture(error.clone())?;
            self.spaced_retry(error, now)
          },
          Err(error) => Err(self.capture_recovery_error(error)),
        }
      },
    }
  }
  /// An ordinary failed recreation: counted, then retried after a spacing or reported.
  pub(crate) fn failed_attempt(&mut self, error: EngineError, now: Instant) -> Result<Acquisition> {
    let recovery = self.recovery_mut()?;
    recovery.attempts += 1;
    // A refusal before this one no longer explains the outage; the two-second window applies.
    recovery.denied_since = None;
    self.spaced_retry(error, now)
  }
  pub(crate) fn spaced_retry(&mut self, error: EngineError, now: Instant) -> Result<Acquisition> {
    let recovery = self.recovery_mut()?;
    recovery.last = error.clone();
    if recovery.attempts >= limits::CAPTURE_RECREATION_ATTEMPTS {
      return Err(self.capture_recovery_error(error));
    }
    recovery.next_attempt = now + limits::CAPTURE_RETRY_SPACING;
    Ok(Acquisition::Unchanged)
  }
  pub(crate) fn capture_recovery_error(&self, secondary: EngineError) -> EngineError {
    let Some(recovery) = &self.capture_recovery else {
      return secondary;
    };
    let mut original = recovery.original.clone();
    original.reason.push_str(&format!(
      "; capture recreation after {} attempt(s): {secondary}",
      recovery.attempts
    ));
    original
  }
  pub(crate) fn pause(&mut self) -> Result<()> {
    self.interrupts.checkpoint("pause", true)?;
    let requested = Instant::now();
    let now = M::qpc()?;
    let elapsed = self.timeline.at(now)?;
    let boundary = time::frame_time(time::frame_ceil(elapsed, self.spec.fps)?, self.spec.fps)?;
    let cut = now + (boundary - elapsed);
    while M::qpc()? < cut {
      self.interrupts.checkpoint("pause cutoff", true)?;
      self.tick_before(Some(boundary))?;
      std::thread::sleep(Duration::from_millis(1));
    }
    if let Some(audio) = &self.aac {
      audio.pause(boundary)?;
    }
    self.interrupts.checkpoint("pause audio", true)?;
    self.audio_packets()?;
    self.timeline.pause_at(cut, M::qpc()?)?;
    self.snapshot.media_100ns = boundary;
    self.snapshot.state = SessionState::Paused;
    self
      .timings
      .pause
      .record(requested.elapsed().as_micros() as u64);
    Ok(())
  }
  /// Mutes or unmutes the microphone from now: while recording at the current media time, while
  /// paused from where the recording resumes.
  pub(crate) fn microphone(&mut self, audible: bool) -> Result<()> {
    let audio = self
      .aac
      .as_ref()
      .filter(|_| self.spec.microphone)
      .ok_or_else(|| {
        EngineError::new(
          ErrorKind::InvalidState,
          "microphone",
          "This recording has no microphone",
        )
      })?;
    let media = if self.timeline.paused() {
      self.snapshot.media_100ns
    } else {
      self.timeline.at(M::qpc()?)?
    };
    audio.microphone(audible, media)?;
    self.snapshot.microphone_muted = !audible;
    Ok(())
  }
  pub(crate) fn resume(&mut self) -> Result<()> {
    let _native = self
      .watchdog
      .begin(Stage::Capture, limits::CONTROL_TIMEOUT)?;
    self.interrupts.checkpoint("resume", false)?;
    let requested = Instant::now();
    self.acquire()?;
    while !self.capture.valid() {
      self.check_capture_recovery()?;
      if requested.elapsed() >= limits::CONTROL_TIMEOUT {
        return Err(EngineError::new(
          ErrorKind::Timeout,
          "resume current frame",
          "No valid current source before the Resume deadline",
        ));
      }
      self
        .interrupts
        .checkpoint("resume source recovery", false)?;
      self.acquire()?;
      std::thread::sleep(Duration::from_millis(1));
    }
    self.interrupts.checkpoint("resume capture", false)?;
    let now = M::qpc()?;
    self.active_media = self.timeline.at(now)?;
    self.active_qpc = now;
    self.timeline.resume(now)?;
    if let Some(audio) = &self.aac {
      audio.map(now, self.active_media)?;
    }
    self.last_progress = Instant::now();
    self.snapshot.state = SessionState::Recording;
    self
      .timings
      .resume
      .record(requested.elapsed().as_micros() as u64);
    Ok(())
  }
  pub(crate) fn finish(&mut self) -> Result<()> {
    self.interrupts.checkpoint("finalize", true)?;
    let requested = Instant::now();
    if !self.timeline.paused() {
      self.pause()?;
    }
    let now = M::qpc()?;
    let cut = self.timeline.stop(now)?;
    {
      let _native = self
        .watchdog
        .begin(Stage::Capture, limits::CONTROL_TIMEOUT)?;
      self
        .capture
        .stop()
        .inspect_err(|error| self.watchdog.remember(error))?;
    }
    if let Some(audio) = &self.aac {
      audio.finish(cut)?;
    }
    self.audio_packets()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut draining = false;
    while !self.encoder.drained() {
      self.interrupts.checkpoint("encoder drain", true)?;
      if !draining {
        draining = self.encoder.drain()?;
      }
      if let Some(packet) = self.encoder.poll()? {
        self
          .writer
          .as_ref()
          .ok_or_else(|| EngineError::protocol("Writer unavailable"))?
          .push(packet)?;
        self.snapshot.frames_encoded += 1;
      }
      if Instant::now() > deadline {
        return Err(EngineError::new(
          ErrorKind::Timeout,
          "AMF drain",
          "Encoder drain exceeded five seconds",
        ));
      }
      std::thread::sleep(Duration::from_millis(1));
    }
    // The encoder has drained, so the last surface holds the file's final frame. A thumbnail is
    // a convenience: without one the app asks the Shell, so a failure is only reported.
    let picturing = Instant::now();
    self.thumbnail =
      self.last_slot.and_then(
        |slot| match self.gpu.last_frame(slot, &self.artifact.directory) {
          Ok(thumbnail) => Some(thumbnail),
          Err(error) => {
            eprintln!("Recording thumbnail unavailable: {error}");
            None
          },
        },
      );
    self
      .timings
      .thumbnail
      .record(picturing.elapsed().as_micros() as u64);
    let interrupts = self.interrupts.clone();
    self
      .writer
      .take()
      .ok_or_else(|| EngineError::protocol("Writer already finalized"))?
      .finish_cancellable(requested + limits::STOP_TIMEOUT, Some(cut), || {
        interrupts.checkpoint("writer finalization", true)
      })?;
    self.interrupts.checkpoint("file publication", true)?;
    self.snapshot.media_100ns = cut;
    // Windows players stop at a fragment split across their 256 KiB reads; move such fragments.
    let interrupts = self.interrupts.clone();
    let realigning = Instant::now();
    let realigned = crate::interop::realign(&self.artifact.partial, || {
      interrupts.checkpoint("file realignment", true)
    })?;
    // The elapsed time is Stop-path evidence: a rewrite is proportional to the file size.
    artifact::write_json(
      &self.artifact.directory.join("interop.json"),
      &serde_json::json!({
        "realignment": realigned,
        "elapsed_us": realigning.elapsed().as_micros() as u64,
      }),
    )?;
    let tracks = self.spec.audio_tracks();
    if tracks.len() > 1 {
      crate::interop::prefer_first_audio(&self.artifact.partial)?;
    }
    let check = crate::recovery::inspect(&self.artifact.partial)?;
    if check.chunk_straddles != 0 {
      return Err(EngineError::new(
        ErrorKind::Io,
        "file realignment",
        format!(
          "{} fragments still straddle a 256 KiB read",
          check.chunk_straddles
        ),
      ));
    }
    check.validate_recording(tracks.len(), self.spec.fps, cut)?;
    let audio: Vec<u64> = tracks
      .iter()
      .map(|track| self.audio_packets_queued[track.index()])
      .collect();
    check.validate_packet_counts(self.snapshot.frames_encoded, &audio)?;
    artifact::write_json(&self.artifact.directory.join("container.json"), &check)?;
    self.snapshot.bytes_written = std::fs::metadata(&self.artifact.partial)
      .map_err(|e| EngineError::io("final file size", e))?
      .len();
    self
      .timings
      .finalize
      .record(requested.elapsed().as_micros() as u64);
    self.report_metrics()?;
    self.journal.push(&self.snapshot)?;
    self.journal.finish()?;
    self.watchdog.check()?;
    self.interrupts.checkpoint("publish", true)?;
    self.artifact.publish()?;
    Ok(())
  }
  pub(crate) fn abandon(&mut self) -> Result<()> {
    // Withdraw producers before a potentially blocking native close. Their owners
    // observe cancellation; the parent remains the bound on native teardown.
    if let Some(audio) = &self.aac {
      audio.cancel();
    }
    self.encoder.cancel();
    drop(self.writer.take());
    let _native = self.watchdog.begin(Stage::Capture, limits::ABORT_TIMEOUT)?;
    self
      .capture
      .stop()
      .inspect_err(|error| self.watchdog.remember(error))
  }
  pub(crate) fn sample_resources(&mut self) -> Result<()> {
    if let Some(report) = self.encoder.report()? {
      self.timings.encoder = Some(report);
      self.snapshot.encoder_metrics = Some(report);
      self.snapshot.first_media.submit_qpc_100ns = report.first_input_qpc_100ns;
      self.snapshot.first_media.encoded_qpc_100ns = report.first_output_qpc_100ns;
    }
    if let Some(metrics) = &self.writer_metrics
      && let Some(mut report) = metrics.read()?
    {
      (report.reports_coalesced, report.report_reads_contended) = metrics.coalesced();
      self.timings.writer = Some(report);
      self.snapshot.writer_metrics = Some(report);
      self.snapshot.first_media.sink_accept_qpc_100ns = report.first_packet_qpc_100ns;
    }
    let (cpu, sample) = self.resources.sample_detailed()?;
    self.snapshot.gpu_memory = self.display.memory()?;
    self.snapshot.first_media.validate()?;
    self.snapshot.cpu_core_equivalents = cpu;
    self.snapshot.private_bytes = sample.private_bytes;
    self.snapshot.process_resources = Some(sample);
    self.snapshot.resource_metrics_available = true;
    self.snapshot.diagnostics_lost = self.journal.lost;
    self.journal.push(&self.snapshot)?;
    Ok(())
  }
  pub(crate) fn report_metrics(&mut self) -> Result<()> {
    self.sample_resources()?;
    artifact::write_json(
      &self.artifact.directory.join("timings.json"),
      &self.timings.report(),
    )
  }
}
