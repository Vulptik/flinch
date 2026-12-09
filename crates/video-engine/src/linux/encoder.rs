//! The x264 encoder behind the shared encoder trait. Submission copies the NV12 surface, so a
//! pool slot is never held by the encoder; a full input queue loses the slot, as a busy pool does
//! on Windows. Output order is input order (no B frames), so each packet keeps its slot's
//! duration.
use super::x264::X264;
use crate::software::frames::{Frames, Plane};
use crate::{
  EngineError, ErrorKind, Result, metrics::EncoderReport, recorder::VideoEncoder, types::*,
};
use std::{
  collections::VecDeque,
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError},
  },
  thread,
};

/// x264's speed preset; chosen for real-time capture on modest CPUs until measured on real frames.
pub(crate) const PRESET: &str = "veryfast";

enum Input {
  Frame {
    nv12: Vec<u8>,
    pts: u64,
    duration: u64,
    key: bool,
  },
  Drain,
}
enum Output {
  Packet(EncodedPacket),
  /// Every frame is out; nothing follows.
  Drained,
  Failed(EngineError),
}

pub(crate) struct X264Service {
  input: SyncSender<Input>,
  output: Receiver<Output>,
  recycled: Receiver<Vec<u8>>,
  extra: Vec<u8>,
  stop: Arc<AtomicBool>,
  drained: bool,
  failure: Option<EngineError>,
}
impl X264Service {
  /// Opens x264 here, so Prepare reports its refusal, then hands it to the encoder thread.
  pub(crate) fn new(width: u32, height: u32, spec: &SessionSpec) -> Result<Self> {
    let Quality::Cqp { i, p } = spec.quality else {
      return Err(EngineError::new(
        ErrorKind::Capability,
        "encoder",
        "Linux recordings use constant quality",
      ));
    };
    let encoder = X264::open(width, height, spec.fps, u32::from(i), u32::from(p), PRESET)?;
    let extra = encoder.headers()?;
    let (input, inputs) = mpsc::sync_channel(crate::limits::wanted_surfaces(spec.fps));
    let (outputs, output) = mpsc::channel();
    let (recycle, recycled) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    thread::Builder::new()
      .name("x264 encoder".into())
      .spawn(move || {
        if let Err(error) = encode(
          encoder,
          width as usize,
          &inputs,
          &outputs,
          &recycle,
          &stopped,
        ) {
          // The owner may be gone already; nothing is left to tell.
          let _ = outputs.send(Output::Failed(error));
        }
      })
      .map_err(|e| EngineError::io("encoder thread", e))?;
    Ok(Self {
      input,
      output,
      recycled,
      extra,
      stop,
      drained: false,
      failure: None,
    })
  }
  fn ensure_active(&self) -> Result<()> {
    if self.stop.load(Ordering::Acquire) {
      return Err(EngineError::new(
        ErrorKind::Cancelled,
        "encoder",
        "Encoder was cancelled",
      ));
    }
    match &self.failure {
      Some(error) => Err(error.clone()),
      None => Ok(()),
    }
  }
}

/// The encoder thread: frames in submission order, then a flush on Drain. Surfaces are tightly
/// packed, so `stride` is the picture width.
fn encode(
  mut encoder: X264,
  stride: usize,
  inputs: &Receiver<Input>,
  outputs: &Sender<Output>,
  recycle: &Sender<Vec<u8>>,
  stop: &AtomicBool,
) -> Result<()> {
  let mut durations = VecDeque::new();
  let emit = |frame: super::x264::Frame, durations: &mut VecDeque<(i64, u64)>| -> Result<()> {
    let (pts, duration) = durations
      .pop_front()
      .ok_or_else(|| EngineError::protocol("x264 returned an unsubmitted frame"))?;
    if frame.pts != pts {
      return Err(EngineError::protocol("x264 reordered frames"));
    }
    outputs
      .send(Output::Packet(EncodedPacket {
        track: Track::Video,
        pts,
        dts: pts,
        duration,
        keyframe: frame.keyframe,
        data: frame.data,
      }))
      .map_err(|_| EngineError::new(ErrorKind::Cancelled, "encoder", "Owner disconnected"))
  };
  while let Ok(input) = inputs.recv() {
    if stop.load(Ordering::Acquire) {
      break;
    }
    match input {
      Input::Frame {
        nv12,
        pts,
        duration,
        key,
      } => {
        let pts = i64::try_from(pts).map_err(|_| EngineError::protocol("Video PTS overflow"))?;
        durations.push_back((pts, duration));
        let frame = encoder.encode(&nv12, stride, pts, key)?;
        // The owner may be gone; the buffer is then simply freed.
        let _ = recycle.send(nv12);
        if let Some(frame) = frame {
          emit(frame, &mut durations)?;
        }
      },
      Input::Drain => {
        while let Some(frame) = encoder.flush()? {
          emit(frame, &mut durations)?;
        }
        if !durations.is_empty() {
          return Err(EngineError::protocol("x264 kept frames after its flush"));
        }
        outputs
          .send(Output::Drained)
          .map_err(|_| EngineError::new(ErrorKind::Cancelled, "encoder", "Owner disconnected"))?;
        return Ok(());
      },
    }
  }
  Ok(())
}

impl VideoEncoder<Frames> for X264Service {
  fn busy(&self, _: u32) -> bool {
    false
  }
  fn submit_with_source(
    &self,
    texture: &Plane,
    _slot: u32,
    pts: u64,
    duration: u64,
    key: bool,
    _source_qpc_100ns: Option<u64>,
  ) -> Result<bool> {
    self.ensure_active()?;
    if duration == 0
      || pts
        .checked_add(duration)
        .is_none_or(|end| end > i64::MAX as u64)
    {
      return Err(EngineError::protocol(
        "Video input exceeds the native signed timestamp extent",
      ));
    }
    let mut nv12 = self.recycled.try_recv().unwrap_or_default();
    nv12.clear();
    nv12.extend_from_slice(&texture.lock());
    match self.input.try_send(Input::Frame {
      nv12,
      pts,
      duration,
      key,
    }) {
      Ok(()) => Ok(true),
      Err(TrySendError::Full(_)) => Ok(false),
      Err(TrySendError::Disconnected(_)) => Err(EngineError::new(
        ErrorKind::Native,
        "encoder submission",
        "The encoder thread has ended",
      )),
    }
  }
  fn poll(&mut self) -> Result<Option<EncodedPacket>> {
    self.ensure_active()?;
    if self.drained {
      return Ok(None);
    }
    match self.output.try_recv() {
      Ok(Output::Packet(packet)) => Ok(Some(packet)),
      Ok(Output::Drained) => {
        self.drained = true;
        Ok(None)
      },
      Ok(Output::Failed(error)) => {
        self.failure = Some(error.clone());
        Err(error)
      },
      Err(TryRecvError::Empty) => Ok(None),
      Err(TryRecvError::Disconnected) => {
        let error = EngineError::new(
          ErrorKind::Native,
          "encoder",
          "The encoder thread ended before draining",
        );
        self.failure = Some(error.clone());
        Err(error)
      },
    }
  }
  fn extra(&self) -> &[u8] {
    &self.extra
  }
  fn drain(&self) -> Result<bool> {
    self.ensure_active()?;
    match self.input.try_send(Input::Drain) {
      Ok(()) => Ok(true),
      Err(TrySendError::Full(_)) => Ok(false),
      Err(TrySendError::Disconnected(_)) => Err(EngineError::new(
        ErrorKind::Native,
        "encoder drain",
        "The encoder thread has ended",
      )),
    }
  }
  fn drained(&self) -> bool {
    self.drained
  }
  fn cancel(&self) {
    self.stop.store(true, Ordering::Release);
  }
  fn report(&self) -> Result<Option<EncoderReport>> {
    Ok(None)
  }
}
impl Drop for X264Service {
  /// The thread ends once its input closes; a cancel skips the frames still queued.
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Release);
  }
}
