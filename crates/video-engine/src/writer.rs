//! The packet writer thread shared by every platform: a bounded queue with the packet byte and
//! media-span budgets, ordered finalization against a deadline, and the native owner's
//! watchdog. A platform supplies its MP4 container through [`Container`].
use crate::watchdog::{Stage, Watchdog, Watched};
use crate::{
  EngineError, ErrorKind, Result,
  metrics::{ReportSlot, WriterMeasurements, WriterReport},
  recorder::PacketWriter,
  types::*,
};
use std::{
  marker::PhantomData,
  path::Path,
  sync::mpsc::{self, Receiver, SyncSender, TrySendError},
  thread,
};

/// A platform's MP4 container, created and owned by the writer thread.
pub(crate) trait Container: Sized + 'static {
  /// Native runtime the container needs on its thread (Windows: COM and Media Foundation). It is
  /// created before the container and dropped after it.
  type Runtime;
  fn runtime(watchdog: &std::sync::Arc<Watchdog>) -> Result<Self::Runtime>;
  fn create(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    extra: &[u8],
    audio: Option<&AudioLayout>,
  ) -> Result<Self>;
  fn write(&mut self, packet: EncodedPacket) -> Result<()>;
  /// Finalize; `video_end` is the stop cut the last video packet must reach (100 ns).
  fn finish_at(self, video_end: Option<u64>) -> Result<()>;
  /// The session clock in 100 ns units.
  fn qpc() -> Result<u64>;
}

struct QueuedPacket {
  packet: EncodedPacket,
  queued_at: std::time::Instant,
}
enum Message {
  Packet(QueuedPacket),
  /// Finalize, lengthening the last video packet to this stop cut (100 ns) when given.
  Finish(Option<u64>),
}
pub(crate) struct Writer<C: Container> {
  metrics: std::sync::Arc<ReportSlot<WriterReport>>,
  sender: SyncSender<Message>,
  completion: Receiver<Result<()>>,
  terminal: std::sync::Mutex<Option<Result<()>>>,
  pub(crate) outstanding: std::sync::Arc<std::sync::atomic::AtomicUsize>,
  budget: std::sync::Arc<std::sync::Mutex<crate::limits::PacketBudget>>,
  _container: PhantomData<fn() -> C>,
}
impl<C: Container> Writer<C> {
  #[cfg(windows)]
  pub fn start(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    extra: Vec<u8>,
    audio: Option<AudioLayout>,
  ) -> Result<Self> {
    Self::start_with_watchdog(
      path,
      (width, height, fps),
      extra,
      audio,
      std::sync::Arc::new(Watchdog::default()),
    )
  }
  pub(crate) fn start_with_watchdog(
    path: &Path,
    dimensions: (u32, u32, u32),
    extra: Vec<u8>,
    audio: Option<AudioLayout>,
    watchdog: std::sync::Arc<Watchdog>,
  ) -> Result<Self> {
    let (width, height, fps) = dimensions;
    let path = path.to_owned();
    let metrics = std::sync::Arc::new(ReportSlot::default());
    let reports = metrics.clone();
    let (sender, receiver) = mpsc::sync_channel(crate::limits::WRITER_PACKETS);
    let (done, completion) = mpsc::sync_channel(1);
    let (ready_tx, ready) = mpsc::sync_channel(1);
    let outstanding = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = outstanding.clone();
    let budget = std::sync::Arc::new(std::sync::Mutex::new(crate::limits::PacketBudget::default()));
    let in_flight = budget.clone();
    thread::Builder::new()
      .name("video MP4 writer".into())
      .spawn(move || {
        let mut announced = false;
        let mut measurements = WriterMeasurements::default();
        let result = (|| {
          let startup = watchdog.begin(Stage::Write, crate::limits::PREPARE_TIMEOUT)?;
          let _runtime = C::runtime(&watchdog)?;
          let mut mux = Watched::new(
            C::create(&path, width, height, fps, &extra, audio.as_ref())?,
            watchdog.clone(),
            Stage::Write,
          );
          drop(startup);
          ready_tx
            .send(Ok(()))
            .map_err(|_| EngineError::protocol("Writer owner disconnected"))?;
          announced = true;
          let mut last_report = std::time::Instant::now();
          while let Ok(message) = receiver.recv() {
            match message {
              Message::Packet(queued) => {
                let _native = watchdog.begin(Stage::Write, crate::limits::CONTROL_TIMEOUT)?;
                let bytes = queued.packet.data.len();
                measurements
                  .queue_wait
                  .record(queued.queued_at.elapsed().as_micros() as u64);
                let started = std::time::Instant::now();
                let result = mux
                  .write(queued.packet)
                  .inspect_err(|error| watchdog.remember(error));
                measurements
                  .native_write
                  .record(started.elapsed().as_micros() as u64);
                result?;
                if measurements.first_packet_qpc_100ns.is_none() {
                  measurements.first_packet_qpc_100ns = Some(C::qpc()?);
                }
                measurements.packets_written = measurements.packets_written.saturating_add(1);
                measurements.bytes_written =
                  measurements.bytes_written.saturating_add(bytes as u64);
                let mut budget = in_flight
                  .lock()
                  .map_err(|_| EngineError::protocol("Writer budget poisoned"))?;
                budget.complete()?;
                // Keep the byte mirror and the reservation ledger consistent under the same lock.
                count.fetch_sub(bytes, std::sync::atomic::Ordering::AcqRel);
              },
              Message::Finish(video_end) => {
                let _native = watchdog.begin(Stage::Finalize, crate::limits::STOP_TIMEOUT)?;
                let started = std::time::Instant::now();
                let result = mux
                  .into_inner()
                  .finish_at(video_end)
                  .inspect_err(|error| watchdog.remember(error));
                measurements
                  .native_finalize
                  .record(started.elapsed().as_micros() as u64);
                return result;
              },
            }
            if last_report.elapsed() >= std::time::Duration::from_secs(1) {
              reports.publish(measurements.report(false))?;
              last_report = std::time::Instant::now();
            }
          }
          Err(EngineError::new(
            ErrorKind::Cancelled,
            "writer",
            "Media producer disconnected before finalization",
          ))
        })();
        let report = reports.publish(measurements.report(result.is_ok()));
        let result = match (result, report) {
          (Err(mut original), Err(diagnostic)) => {
            original
              .reason
              .push_str(&format!("; metrics: {diagnostic}"));
            Err(original)
          },
          (Err(original), _) => Err(original),
          (Ok(()), Err(error)) => Err(error),
          (Ok(()), Ok(_)) => Ok(()),
        };
        if !announced
          && let Err(error) = &result
          && ready_tx.try_send(Err(error.clone())).is_err()
        {
          eprintln!("MP4 readiness receiver closed: {error}");
        }
        if done.send(result).is_err() {
          eprintln!("MP4 completion receiver closed");
        }
      })
      .map_err(|e| EngineError::io("writer thread", e))?;
    ready
      .recv_timeout(crate::limits::PREPARE_TIMEOUT)
      .map_err(|e| EngineError::new(ErrorKind::Timeout, "writer prepare", e.to_string()))??;
    Ok(Self {
      metrics,
      sender,
      completion,
      terminal: std::sync::Mutex::new(None),
      outstanding,
      budget,
      _container: PhantomData,
    })
  }
  pub fn push(&self, packet: EncodedPacket) -> Result<()> {
    self.check()?;
    packet.validate()?;
    let bytes = packet.data.len();
    // This lock covers only bookkeeping and a nonblocking channel submission, never a native call.
    let mut budget = self
      .budget
      .lock()
      .map_err(|_| EngineError::protocol("Writer budget poisoned"))?;
    budget.reserve(
      bytes,
      packet.track,
      u64::try_from(packet.pts).map_err(|_| EngineError::protocol("Negative queued PTS"))?,
      std::time::Instant::now(),
    )?;
    let reservation = self.outstanding.try_update(
      std::sync::atomic::Ordering::AcqRel,
      std::sync::atomic::Ordering::Acquire,
      |n| {
        n.checked_add(bytes)
          .filter(|v| *v <= crate::limits::PACKET_LIMIT)
      },
    );
    if reservation.is_err() {
      budget.cancel_last();
      return Err(EngineError::new(
        ErrorKind::Saturation,
        "writer",
        "Encoded packet budget exceeded",
      ));
    }
    if let Err(error) = self.sender.try_send(Message::Packet(QueuedPacket {
      packet,
      queued_at: std::time::Instant::now(),
    })) {
      budget.cancel_last();
      self
        .outstanding
        .fetch_sub(bytes, std::sync::atomic::Ordering::AcqRel);
      let disconnected = matches!(error, TrySendError::Disconnected(_));
      let submission_error = EngineError::new(
        if matches!(error, TrySendError::Full(_)) {
          ErrorKind::Saturation
        } else {
          ErrorKind::Io
        },
        "writer",
        error.to_string(),
      );
      drop(budget);
      if disconnected && let Some(Err(original)) = self.poll_completion() {
        return Err(original);
      }
      return Err(submission_error);
    }
    Ok(())
  }
  pub fn metrics_handle(&self) -> std::sync::Arc<ReportSlot<WriterReport>> {
    self.metrics.clone()
  }
  pub fn check(&self) -> Result<()> {
    if let Some(result) = self.poll_completion() {
      return result.and_then(|_| Err(EngineError::protocol("Writer completed before requested")));
    }
    self
      .budget
      .lock()
      .map_err(|_| EngineError::protocol("Writer budget poisoned"))?
      .check(std::time::Instant::now())
  }
  fn poll_completion(&self) -> Option<Result<()>> {
    let mut terminal = match self.terminal.lock() {
      Ok(terminal) => terminal,
      Err(_) => {
        return Some(Err(EngineError::protocol(
          "Writer terminal status poisoned",
        )));
      },
    };
    if terminal.is_none() {
      match self.completion.try_recv() {
        Ok(result) => *terminal = Some(result),
        Err(mpsc::TryRecvError::Empty) => {},
        Err(error) => {
          *terminal = Some(Err(EngineError::new(
            ErrorKind::Io,
            "writer",
            error.to_string(),
          )));
        },
      }
    }
    terminal.clone()
  }
  #[cfg(test)]
  pub fn finish(self) -> Result<()> {
    self.finish_by(std::time::Instant::now() + crate::limits::STOP_TIMEOUT)
  }
  #[cfg(any(windows, test))]
  pub(crate) fn finish_by(self, deadline: std::time::Instant) -> Result<()> {
    self.finish_cancellable(deadline, None, || Ok(()))
  }
  /// `video_end` is the recording's stop cut (100 ns), which the last video packet must reach.
  pub(crate) fn finish_cancellable(
    self,
    deadline: std::time::Instant,
    video_end: Option<u64>,
    checkpoint: impl Fn() -> Result<()>,
  ) -> Result<()> {
    loop {
      if let Some(result) = self.poll_completion() {
        return result;
      }
      checkpoint()?;
      match self.sender.try_send(Message::Finish(video_end)) {
        Ok(()) | Err(TrySendError::Disconnected(_)) => break,
        Err(TrySendError::Full(_)) => {
          if std::time::Instant::now() >= deadline {
            return Err(EngineError::new(
              ErrorKind::Timeout,
              "writer finalization",
              "Timed out queuing finalization",
            ));
          }
          // A full media queue is drained before Finish; never drop an accepted packet.
          thread::sleep(std::time::Duration::from_millis(1));
        },
      }
    }
    loop {
      if let Some(result) = self.poll_completion() {
        return result;
      }
      checkpoint()?;
      let remaining = deadline.saturating_duration_since(std::time::Instant::now());
      if remaining.is_zero() {
        return Err(EngineError::new(
          ErrorKind::Timeout,
          "writer finalization",
          "Native finalization deadline exceeded",
        ));
      }
      self
        .budget
        .lock()
        .map_err(|_| EngineError::protocol("Writer budget poisoned"))?
        .check(std::time::Instant::now())?;
      match self
        .completion
        .recv_timeout(remaining.min(std::time::Duration::from_millis(5)))
      {
        Ok(result) => return result,
        Err(mpsc::RecvTimeoutError::Timeout) => {},
        Err(error) => {
          return Err(EngineError::new(
            ErrorKind::Io,
            "writer finalization",
            error.to_string(),
          ));
        },
      }
    }
  }
}
impl<C: Container> PacketWriter for Writer<C> {
  fn start_with_watchdog(
    path: &Path,
    dimensions: (u32, u32, u32),
    extra: Vec<u8>,
    audio: Option<AudioLayout>,
    watchdog: std::sync::Arc<Watchdog>,
  ) -> Result<Self> {
    Writer::start_with_watchdog(path, dimensions, extra, audio, watchdog)
  }
  fn push(&self, packet: EncodedPacket) -> Result<()> {
    Writer::push(self, packet)
  }
  fn check(&self) -> Result<()> {
    Writer::check(self)
  }
  fn metrics_handle(&self) -> std::sync::Arc<ReportSlot<WriterReport>> {
    Writer::metrics_handle(self)
  }
  fn finish_cancellable(
    self,
    deadline: std::time::Instant,
    video_end: Option<u64>,
    checkpoint: impl Fn() -> Result<()>,
  ) -> Result<()> {
    Writer::finish_cancellable(self, deadline, video_end, checkpoint)
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
  /// The queue tests never start the writer thread, so no container is created.
  struct Unused;
  impl Container for Unused {
    type Runtime = ();
    fn runtime(_: &std::sync::Arc<Watchdog>) -> Result<()> {
      Ok(())
    }
    fn create(_: &Path, _: u32, _: u32, _: u32, _: &[u8], _: Option<&AudioLayout>) -> Result<Self> {
      Err(EngineError::protocol("Unused test container"))
    }
    fn write(&mut self, _: EncodedPacket) -> Result<()> {
      Ok(())
    }
    fn finish_at(self, _: Option<u64>) -> Result<()> {
      Ok(())
    }
    fn qpc() -> Result<u64> {
      Ok(1)
    }
  }
  use super::*;
  fn controlled_writer(
    capacity: usize,
  ) -> (Writer<Unused>, Receiver<Message>, SyncSender<Result<()>>) {
    let (sender, messages) = mpsc::sync_channel(capacity);
    let (done, completion) = mpsc::sync_channel(1);
    (
      Writer {
        metrics: std::sync::Arc::new(ReportSlot::default()),
        sender,
        completion,
        terminal: std::sync::Mutex::new(None),
        outstanding: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        budget: std::sync::Arc::new(std::sync::Mutex::new(crate::limits::PacketBudget::default())),
        _container: PhantomData,
      },
      messages,
      done,
    )
  }
  fn packet() -> EncodedPacket {
    EncodedPacket {
      track: Track::Video,
      pts: 0,
      dts: 0,
      duration: 166666,
      keyframe: true,
      data: vec![1, 2, 3],
    }
  }
  #[test]
  fn abort_interrupts_both_queuing_finish_and_waiting_for_the_native_owner() {
    for full in [true, false] {
      let (writer, _messages, _done) = controlled_writer(1);
      if full {
        writer.push(packet()).expect("full media queue");
      }
      let attempts = std::sync::atomic::AtomicU32::new(0);
      let error = writer
        .finish_cancellable(
          std::time::Instant::now() + std::time::Duration::from_secs(1),
          None,
          || {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::AcqRel) >= 2 {
              Err(EngineError::new(
                ErrorKind::Cancelled,
                "scripted Abort",
                "aborted",
              ))
            } else {
              Ok(())
            }
          },
        )
        .expect_err("priority Abort");
      assert_eq!(error.kind, ErrorKind::Cancelled);
      assert_eq!(error.stage, "scripted Abort");
    }
  }
  #[test]
  fn finish_waits_for_a_full_queue_without_losing_accepted_packets() {
    let (writer, messages, done) = controlled_writer(1);
    writer.push(packet()).expect("accepted packet");
    let consumer = thread::spawn(move || {
      thread::sleep(std::time::Duration::from_millis(10));
      assert!(matches!(
        messages.recv_timeout(std::time::Duration::from_secs(1)),
        Ok(Message::Packet(_))
      ));
      assert!(matches!(
        messages.recv_timeout(std::time::Duration::from_secs(1)),
        Ok(Message::Finish(None))
      ));
      done.send(Ok(())).expect("finalized");
    });
    writer
      .finish_by(std::time::Instant::now() + std::time::Duration::from_secs(1))
      .expect("queue drainage precedes finalization");
    consumer.join().expect("bounded consumer");
  }
  #[test]
  fn original_writer_failure_survives_repeated_observation_and_finish() {
    let (writer, messages, done) = controlled_writer(1);
    let original = EngineError::new(ErrorKind::Io, "scripted disk write", "disk full");
    done.send(Err(original.clone())).expect("original cause");
    drop(messages);
    for _ in 0..2 {
      let error = writer.check().expect_err("same failure");
      assert_eq!(error.stage, original.stage);
      assert_eq!(error.reason, original.reason);
    }
    let error = writer.finish().expect_err("preserved finalization cause");
    assert_eq!(error.stage, original.stage);
    assert_eq!(error.reason, original.reason);
  }
  #[test]
  fn full_queue_deadline_and_byte_reservation_failure_are_explicit() {
    let (writer, _messages, _done) = controlled_writer(1);
    writer.outstanding.store(
      crate::limits::PACKET_LIMIT,
      std::sync::atomic::Ordering::Release,
    );
    assert_eq!(
      writer.push(packet()).expect_err("byte cap").kind,
      ErrorKind::Saturation
    );
    assert!(writer.budget.lock().expect("budget").complete().is_err());
    writer
      .outstanding
      .store(0, std::sync::atomic::Ordering::Release);
    writer.push(packet()).expect("reservation was rolled back");
    let error = writer
      .finish_by(std::time::Instant::now())
      .expect_err("full queue deadline");
    assert_eq!(error.kind, ErrorKind::Timeout);
    assert_eq!(error.stage, "writer finalization");
  }
  /// Regression for the coverage gate: a backlog over the media-span budget was only reached
  /// when a slow machine fell behind, so the measured lines differed per machine.
  #[test]
  fn a_backlog_over_two_seconds_of_one_track_is_refused_before_queuing() {
    let (writer, messages, _done) = controlled_writer(2);
    writer.push(packet()).expect("first packet queued");
    let late = EncodedPacket {
      pts: 2 * crate::time::SECOND as i64 + 1,
      dts: 2 * crate::time::SECOND as i64 + 1,
      keyframe: false,
      ..packet()
    };
    let error = writer.push(late).expect_err("span budget");
    assert_eq!(
      (error.kind, error.stage.as_str()),
      (ErrorKind::Saturation, "writer budget")
    );
    // Only the first packet was queued and only its bytes stay reserved.
    assert_eq!(messages.try_iter().count(), 1);
    assert_eq!(
      writer
        .outstanding
        .load(std::sync::atomic::Ordering::Acquire),
      3
    );
  }
  #[test]
  fn finish_returns_a_completion_that_lands_before_or_during_its_wait() {
    // The checkpoint runs once before Finish is queued and once per wait; completing inside the
    // first lands before the post-queue check, inside the second before the bounded receive.
    for completes_at in [1, 2] {
      let (writer, messages, done) = controlled_writer(1);
      let calls = std::sync::atomic::AtomicU32::new(0);
      writer
        .finish_cancellable(
          std::time::Instant::now() + std::time::Duration::from_secs(5),
          Some(42),
          || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1 == completes_at {
              done.send(Ok(())).expect("completion slot");
            }
            Ok(())
          },
        )
        .expect("completed finalization");
      assert_eq!(
        calls.load(std::sync::atomic::Ordering::Acquire),
        completes_at
      );
      assert!(matches!(messages.try_recv(), Ok(Message::Finish(Some(42)))));
    }
  }
}
