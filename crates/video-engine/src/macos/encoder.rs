//! VideoToolbox H.264 behind the shared encoder trait: High profile, real time, no frame
//! reordering (output order is input order, so each packet keeps its frame's time), a keyframe
//! every `keyframe_interval` or when forced, limited-range BT.709 NV12 in, and constant QP where
//! the encoder takes one. VideoToolbox encodes asynchronously on its own threads: submission
//! copies the NV12 surface into a pixel buffer from the session's pool (so a pool slot is never
//! held by the encoder) and returns; a full encoder queue loses the slot, as a busy pool does on
//! Windows. Output is converted to Annex B with SPS and PPS on each IDR, like x264's and the
//! Windows encoders'.
use crate::software::frames::{Frames, Plane};
use crate::{
  EngineError, ErrorKind, Result, metrics::EncoderReport, recorder::VideoEncoder, types::*,
};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
  CMFormatDescription, CMSampleBuffer, CMTime, CMTimeFlags,
  CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMTimeInvalid, kCMVideoCodecType_H264,
};
use objc2_core_video::{
  CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
  CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
  CVPixelBufferUnlockBaseAddress, kCVImageBufferColorPrimaries_ITU_R_709_2,
  kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
  kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
  kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVReturnSuccess,
};
use objc2_video_toolbox::{
  VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
  kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
  kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
  kVTCompressionPropertyKey_MaxAllowedFrameQP, kVTCompressionPropertyKey_MaxKeyFrameInterval,
  kVTCompressionPropertyKey_MinAllowedFrameQP, kVTCompressionPropertyKey_ProfileLevel,
  kVTCompressionPropertyKey_Quality, kVTCompressionPropertyKey_RealTime,
  kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
  kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_High_AutoLevel,
  kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
};
use std::{
  cell::Cell,
  ffi::c_void,
  ptr::NonNull,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
  },
};

/// The session clock's ticks per second, which frame times are given in.
const TIMESCALE: i32 = 10_000_000;
/// H.264's largest QP.
const MAX_QP: u8 = 51;

fn failed(stage: &'static str, status: i32) -> EngineError {
  EngineError::new(
    ErrorKind::Native,
    stage,
    format!("VideoToolbox error {status}"),
  )
}

/// What the output callback hands back.
enum Output {
  Packet {
    packet: EncodedPacket,
    /// SPS and PPS as Annex B, on each IDR.
    headers: Option<Vec<u8>>,
  },
  Failed(EngineError),
}

/// The output callback's state, owned by the service and freed after the session is torn down.
struct Context {
  outputs: Sender<Output>,
  in_flight: Arc<AtomicUsize>,
}

/// One submitted frame's times, handed through VideoToolbox as the frame's refcon.
struct Submitted {
  pts: i64,
  duration: u64,
}

pub(crate) struct VideoToolboxService {
  session: CFRetained<VTCompressionSession>,
  pool: CFRetained<CVPixelBufferPool>,
  context: NonNull<Context>,
  outputs: Receiver<Output>,
  in_flight: Arc<AtomicUsize>,
  /// Frames VideoToolbox may hold before a submission loses its slot.
  capacity: usize,
  /// Whether the media engine encodes; Apple's software encoder otherwise.
  hardware: bool,
  height: usize,
  extra: Vec<u8>,
  stop: AtomicBool,
  drain_requested: Cell<bool>,
  drained: bool,
  failure: Option<EngineError>,
}

/// A CFDictionary with string keys, for VideoToolbox options.
fn options(entries: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
  let keys: Vec<&CFString> = entries.iter().map(|(key, _)| *key).collect();
  let values: Vec<&CFType> = entries.iter().map(|(_, value)| *value).collect();
  CFDictionary::from_slices(&keys, &values)
}

impl VideoToolboxService {
  /// Creates the compression session here, so Prepare reports a refusal. `hardware` false asks
  /// for Apple's software encoder.
  pub(crate) fn new(width: u32, height: u32, spec: &SessionSpec, hardware: bool) -> Result<Self> {
    let Quality::Cqp { i, p } = spec.quality else {
      return Err(EngineError::new(
        ErrorKind::Capability,
        "encoder",
        "macOS recordings use constant quality",
      ));
    };
    let dimension = |value: u32| i32::try_from(value).map_err(|_| EngineError::protocol("Size"));
    let (width_i32, height_i32) = (dimension(width)?, dimension(height)?);
    let (outputs_tx, outputs) = mpsc::channel();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let context = NonNull::from(Box::leak(Box::new(Context {
      outputs: outputs_tx,
      in_flight: in_flight.clone(),
    })));
    // SAFETY: the static keys and booleans are valid CF constants.
    let (hardware_key, enabled) = unsafe {
      (
        kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
        CFBoolean::new(hardware),
      )
    };
    let specification = options(&[(hardware_key, enabled.as_ref())]);
    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
    let (width_n, height_n) = (CFNumber::new_i32(width_i32), CFNumber::new_i32(height_i32));
    // SAFETY: the static keys are valid CF constants.
    let source = unsafe {
      options(&[
        (kCVPixelBufferPixelFormatTypeKey, format.as_ref()),
        (kCVPixelBufferWidthKey, width_n.as_ref()),
        (kCVPixelBufferHeightKey, height_n.as_ref()),
      ])
    };
    let mut session = std::ptr::null_mut();
    // SAFETY: valid dictionaries and callback; `context` outlives the session (freed in Drop
    // after the session is invalidated), and `session` receives the new session.
    let status = unsafe {
      VTCompressionSession::create(
        None,
        width_i32,
        height_i32,
        kCMVideoCodecType_H264,
        Some(specification.as_opaque()),
        Some(source.as_opaque()),
        None,
        Some(compressed),
        context.as_ptr().cast(),
        NonNull::from(&mut session),
      )
    };
    let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
      // SAFETY: no session holds the context.
      drop(unsafe { Box::from_raw(context.as_ptr()) });
      return Err(failed("VideoToolbox session", status));
    };
    // SAFETY: VTCompressionSessionCreate returns a +1 reference.
    let session = unsafe { CFRetained::from_raw(session) };
    let service = |pool| Self {
      session: session.clone(),
      pool,
      context,
      outputs,
      in_flight,
      capacity: crate::limits::wanted_surfaces(spec.fps),
      hardware,
      height: height as usize,
      extra: Vec::new(),
      stop: AtomicBool::new(false),
      drain_requested: Cell::new(false),
      drained: false,
      failure: None,
    };
    let configured = configure(&session, (width, height), spec.fps, i.min(p), i.max(p));
    // SAFETY: a valid session; the pool exists once the session has its source attributes.
    let pool = unsafe { session.pixel_buffer_pool() };
    match (configured, pool) {
      (Ok(()), Some(pool)) => Ok(service(pool)),
      (configured, _) => {
        // SAFETY: tears down the session before the context it calls back with is freed.
        unsafe { session.invalidate() };
        // SAFETY: the session is invalidated, so nothing calls back with the context.
        drop(unsafe { Box::from_raw(context.as_ptr()) });
        Err(configured.err().unwrap_or_else(|| {
          EngineError::new(
            ErrorKind::Native,
            "VideoToolbox session",
            "The session has no pixel buffer pool",
          )
        }))
      },
    }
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

  /// A pixel buffer from the session's pool holding `nv12` (a tightly packed surface).
  fn picture(&self, nv12: &[u8]) -> Result<CFRetained<CVPixelBuffer>> {
    let mut buffer = std::ptr::null_mut();
    // SAFETY: a valid pool; `buffer` receives a +1 pixel buffer.
    let status = unsafe {
      CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut buffer))
    };
    let buffer = NonNull::new(buffer)
      .filter(|_| status == kCVReturnSuccess)
      .ok_or_else(|| failed("VideoToolbox pixel buffer", status))?;
    // SAFETY: CVPixelBufferPoolCreatePixelBuffer returns a +1 reference.
    let buffer = unsafe { CFRetained::from_raw(buffer) };
    // SAFETY: a valid pixel buffer, unlocked below.
    let locked = unsafe { CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
    if locked != kCVReturnSuccess {
      return Err(failed("VideoToolbox pixel buffer lock", locked));
    }
    let copied = copy_planes(&buffer, nv12, self.height);
    // SAFETY: unlocks the lock taken above.
    unsafe { CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0)) };
    copied.map(|()| buffer)
  }
}

/// Sets the session's properties: real time, High profile, no reordering, the keyframe interval,
/// BT.709, and QP between `min_qp` and `max_qp`. An encoder without QP bounds gets the nearest
/// quality instead, and Apple's software encoder, which takes neither, the bit rate that QP
/// would give.
fn configure(
  session: &VTCompressionSession,
  (width, height): (u32, u32),
  fps: u32,
  min_qp: u8,
  max_qp: u8,
) -> Result<()> {
  let set = |key: &CFString, value: &CFType, stage: &'static str| -> Result<()> {
    // SAFETY: a valid session, key and value of the key's type.
    let status = unsafe { VTSessionSetProperty(session, key, Some(value)) };
    if status == 0 {
      Ok(())
    } else {
      Err(failed(stage, status))
    }
  };
  let keyframes = CFNumber::new_i32(i32::try_from(keyframe_interval(fps)).unwrap_or(i32::MAX));
  let rate = CFNumber::new_i32(i32::try_from(fps).unwrap_or(i32::MAX));
  // SAFETY: the static keys and values are valid CF constants.
  unsafe {
    let yes = CFBoolean::new(true).as_ref();
    let no = CFBoolean::new(false).as_ref();
    set(kVTCompressionPropertyKey_RealTime, yes, "real time")?;
    set(
      kVTCompressionPropertyKey_ProfileLevel,
      kVTProfileLevel_H264_High_AutoLevel.as_ref(),
      "profile",
    )?;
    set(
      kVTCompressionPropertyKey_AllowFrameReordering,
      no,
      "frame reordering",
    )?;
    set(
      kVTCompressionPropertyKey_MaxKeyFrameInterval,
      keyframes.as_ref(),
      "keyframe interval",
    )?;
    set(
      kVTCompressionPropertyKey_ExpectedFrameRate,
      rate.as_ref(),
      "frame rate",
    )?;
    set(
      kVTCompressionPropertyKey_ColorPrimaries,
      kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref(),
      "color primaries",
    )?;
    set(
      kVTCompressionPropertyKey_TransferFunction,
      kCVImageBufferTransferFunction_ITU_R_709_2.as_ref(),
      "transfer function",
    )?;
    set(
      kVTCompressionPropertyKey_YCbCrMatrix,
      kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref(),
      "color matrix",
    )?;
    let low = CFNumber::new_i32(i32::from(min_qp.min(MAX_QP)));
    let high = CFNumber::new_i32(i32::from(max_qp.min(MAX_QP)));
    let bounded = set(
      kVTCompressionPropertyKey_MinAllowedFrameQP,
      low.as_ref(),
      "minimum QP",
    )
    .and_then(|()| {
      set(
        kVTCompressionPropertyKey_MaxAllowedFrameQP,
        high.as_ref(),
        "maximum QP",
      )
    });
    if let Err(error) = bounded {
      // Encoders without QP bounds take a quality from 0 to 1 instead.
      eprintln!("VideoToolbox takes no QP bounds, using its quality setting: {error}");
      let quality = CFNumber::new_f64(quality_for(max_qp));
      let rated = set(
        kVTCompressionPropertyKey_Quality,
        quality.as_ref(),
        "quality",
      );
      if let Err(error) = rated {
        eprintln!("VideoToolbox takes no quality either, using a bit rate: {error}");
        let rate = CFNumber::new_i64(bit_rate_for(max_qp, width, height, fps));
        set(
          kVTCompressionPropertyKey_AverageBitRate,
          rate.as_ref(),
          "bit rate",
        )?;
      }
    }
  }
  Ok(())
}

/// Bits per pixel at QP 26, a screen recording's usual quality; each 6 QP lower doubles it, as
/// H.264's quantizer step does.
const BITS_PER_PIXEL_AT_26: f64 = 0.15;

/// The average bit rate (bits a second) of `width` × `height` at `fps` that `qp` would give.
fn bit_rate_for(qp: u8, width: u32, height: u32, fps: u32) -> i64 {
  let per_pixel = BITS_PER_PIXEL_AT_26 * 2f64.powf((26.0 - f64::from(qp.min(MAX_QP))) / 6.0);
  let rate = per_pixel * f64::from(width) * f64::from(height) * f64::from(fps.max(1));
  rate.round().clamp(100_000.0, i64::MAX as f64) as i64
}

/// VideoToolbox's 0-to-1 quality nearest a QP: QP 0 is 1, QP 51 is 0.
fn quality_for(qp: u8) -> f64 {
  1.0 - f64::from(qp.min(MAX_QP)) / f64::from(MAX_QP)
}

/// Copies a tightly packed NV12 surface into a locked biplanar pixel buffer, row by row, since
/// the buffer's rows may be padded.
fn copy_planes(buffer: &CVPixelBuffer, nv12: &[u8], height: usize) -> Result<()> {
  let width = nv12.len().checked_div(height * 3 / 2).unwrap_or(0);
  for (plane, rows, offset) in [(0, height, 0), (1, height / 2, width * height)] {
    let base = CVPixelBufferGetBaseAddressOfPlane(buffer, plane).cast::<u8>();
    let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane);
    if base.is_null() || stride < width {
      return Err(EngineError::new(
        ErrorKind::Native,
        "VideoToolbox pixel buffer",
        "The pixel buffer has an unusable layout",
      ));
    }
    for row in 0..rows {
      let start = offset + row * width;
      let source = nv12
        .get(start..start + width)
        .ok_or_else(|| EngineError::protocol("The NV12 surface is smaller than its picture"))?;
      // SAFETY: the locked plane holds `rows` rows of `stride >= width` bytes at `base`.
      unsafe {
        std::ptr::copy_nonoverlapping(source.as_ptr(), base.add(row * stride), width);
      }
    }
  }
  Ok(())
}

/// The output callback, on a VideoToolbox thread: one call per submitted frame.
unsafe extern "C-unwind" fn compressed(
  context: *mut c_void,
  frame: *mut c_void,
  status: i32,
  flags: VTEncodeInfoFlags,
  sample: *mut CMSampleBuffer,
) {
  // SAFETY: `context` is the service's Context, alive until the session is invalidated.
  let Some(context) = (unsafe { context.cast::<Context>().as_ref() }) else {
    return;
  };
  context.in_flight.fetch_sub(1, Ordering::AcqRel);
  // SAFETY: every frame's refcon is a leaked Submitted, reclaimed exactly here.
  let Some(submitted) =
    NonNull::new(frame.cast::<Submitted>()).map(|frame| unsafe { Box::from_raw(frame.as_ptr()) })
  else {
    return;
  };
  let output = if status != 0 {
    Some(Output::Failed(failed("VideoToolbox encode", status)))
  } else if flags.contains(VTEncodeInfoFlags::FrameDropped) {
    // A dropped frame leaves the previous picture on screen longer, as a lost slot does.
    None
  } else {
    // SAFETY: VideoToolbox passes a valid sample buffer for an encoded frame.
    unsafe { sample.as_ref() }.map(|sample| match packet(sample, &submitted) {
      Ok((packet, headers)) => Output::Packet { packet, headers },
      Err(error) => Output::Failed(error),
    })
  };
  if let Some(output) = output {
    // The service may be gone; the frame is then simply dropped.
    let _ = context.outputs.send(output);
  }
}

/// An encoded frame as an Annex B packet, with SPS and PPS (also returned) before an IDR.
fn packet(
  sample: &CMSampleBuffer,
  submitted: &Submitted,
) -> Result<(EncodedPacket, Option<Vec<u8>>)> {
  let invalid = |reason: &str| EngineError::new(ErrorKind::Native, "VideoToolbox output", reason);
  // SAFETY: plain reads of a valid sample buffer.
  let block = unsafe { sample.data_buffer() }.ok_or_else(|| invalid("A frame has no data"))?;
  // SAFETY: as above.
  let length = unsafe { block.data_length() };
  let mut avcc = vec![0u8; length];
  if length > 0 {
    // SAFETY: `avcc` holds `length` writable bytes.
    let status = unsafe { block.copy_data_bytes(0, length, NonNull::from(&mut avcc[..]).cast()) };
    if status != 0 {
      return Err(failed("VideoToolbox output", status));
    }
  }
  let units = length_prefixed(&avcc).ok_or_else(|| invalid("A frame's NAL units are damaged"))?;
  let keyframe = units.iter().any(|unit| unit[0] & 0x1f == 5);
  let headers = if keyframe {
    // SAFETY: as above.
    let format =
      unsafe { sample.format_description() }.ok_or_else(|| invalid("An IDR has no format"))?;
    Some(parameter_sets(&format)?)
  } else {
    None
  };
  let mut data = Vec::with_capacity(length + headers.as_ref().map_or(0, Vec::len) + 16);
  if let Some(headers) = &headers {
    data.extend_from_slice(headers);
  }
  for unit in units {
    data.extend_from_slice(&[0, 0, 0, 1]);
    data.extend_from_slice(unit);
  }
  Ok((
    EncodedPacket {
      track: Track::Video,
      pts: submitted.pts,
      dts: submitted.pts,
      duration: submitted.duration,
      keyframe,
      data,
    },
    headers,
  ))
}

/// The NAL units of a sample whose units each start with a 4-byte big-endian length.
fn length_prefixed(sample: &[u8]) -> Option<Vec<&[u8]>> {
  let mut units = Vec::new();
  let mut rest = sample;
  while !rest.is_empty() {
    let (length, tail) = rest.split_first_chunk::<4>()?;
    let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
    if length == 0 || length > tail.len() {
      return None;
    }
    let (unit, tail) = tail.split_at(length);
    units.push(unit);
    rest = tail;
  }
  Some(units)
}

/// The format's SPS and PPS as Annex B.
fn parameter_sets(format: &CMFormatDescription) -> Result<Vec<u8>> {
  let mut count = 0usize;
  // SAFETY: only the count is written.
  let status = unsafe {
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
      format,
      0,
      std::ptr::null_mut(),
      std::ptr::null_mut(),
      &mut count,
      std::ptr::null_mut(),
    )
  };
  if status != 0 || count == 0 {
    return Err(failed("VideoToolbox parameter sets", status));
  }
  let mut sets = Vec::new();
  for index in 0..count {
    let (mut pointer, mut size) = (std::ptr::null::<u8>(), 0usize);
    // SAFETY: the pointer and size are written; the set lives as long as `format`.
    let status = unsafe {
      CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        format,
        index,
        &mut pointer,
        &mut size,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
      )
    };
    if status != 0 || pointer.is_null() || size == 0 {
      return Err(failed("VideoToolbox parameter sets", status));
    }
    sets.extend_from_slice(&[0, 0, 0, 1]);
    // SAFETY: VideoToolbox returned `size` readable bytes at `pointer`, held by `format`.
    sets.extend_from_slice(unsafe { std::slice::from_raw_parts(pointer, size) });
  }
  Ok(sets)
}

/// The session clock's 100 ns as a Core Media time.
fn media_time(value: u64) -> Result<CMTime> {
  Ok(CMTime {
    value: i64::try_from(value).map_err(|_| EngineError::protocol("Video PTS overflow"))?,
    timescale: TIMESCALE,
    flags: CMTimeFlags::Valid,
    epoch: 0,
  })
}

impl VideoEncoder<Frames> for VideoToolboxService {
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
    if self.in_flight.load(Ordering::Acquire) >= self.capacity {
      if self.hardware {
        return Ok(false);
      }
      // Apple's software encoder holds frames back to look ahead and returns none until it holds
      // more than a slot's worth, so it is made to finish the ones it has.
      // SAFETY: a valid session; an invalid time completes every pending frame.
      let status = unsafe { self.session.complete_frames(kCMTimeInvalid) };
      if status != 0 {
        return Err(failed("VideoToolbox flush", status));
      }
      if self.in_flight.load(Ordering::Acquire) >= self.capacity {
        return Ok(false);
      }
    }
    let picture = self.picture(&texture.lock())?;
    // SAFETY: the static key and boolean are valid CF constants.
    let forced = key.then(|| unsafe {
      options(&[(
        kVTEncodeFrameOptionKey_ForceKeyFrame,
        CFBoolean::new(true).as_ref(),
      )])
    });
    let submitted = Box::into_raw(Box::new(Submitted {
      pts: i64::try_from(pts).map_err(|_| EngineError::protocol("Video PTS overflow"))?,
      duration,
    }));
    self.in_flight.fetch_add(1, Ordering::AcqRel);
    // SAFETY: a valid session and picture; the callback reclaims `submitted`.
    let status = unsafe {
      self.session.encode_frame(
        &picture,
        media_time(pts)?,
        media_time(duration)?,
        forced.as_ref().map(|forced| forced.as_opaque()),
        submitted.cast(),
        std::ptr::null_mut(),
      )
    };
    if status != 0 {
      // A refused frame never reaches the callback.
      self.in_flight.fetch_sub(1, Ordering::AcqRel);
      // SAFETY: VideoToolbox did not take the refcon.
      drop(unsafe { Box::from_raw(submitted) });
      return Err(failed("VideoToolbox encode", status));
    }
    Ok(true)
  }
  fn poll(&mut self) -> Result<Option<EncodedPacket>> {
    self.ensure_active()?;
    if self.drained {
      return Ok(None);
    }
    match self.outputs.try_recv() {
      Ok(Output::Packet { packet, headers }) => {
        if let Some(headers) = headers
          && self.extra.is_empty()
        {
          self.extra = headers;
        }
        Ok(Some(packet))
      },
      Ok(Output::Failed(error)) => {
        self.failure = Some(error.clone());
        Err(error)
      },
      Err(TryRecvError::Empty) => {
        // A drain completes every frame before it returns, so an empty queue then is the end.
        if self.drain_requested.get() {
          self.drained = true;
        }
        Ok(None)
      },
      Err(TryRecvError::Disconnected) => {
        let error = EngineError::new(
          ErrorKind::Native,
          "encoder",
          "The encoder output ended before draining",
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
    // SAFETY: a valid session; an invalid time completes every pending frame.
    let status = unsafe { self.session.complete_frames(kCMTimeInvalid) };
    if status != 0 {
      return Err(failed("VideoToolbox drain", status));
    }
    self.drain_requested.set(true);
    Ok(true)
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

impl Drop for VideoToolboxService {
  fn drop(&mut self) {
    // SAFETY: tears the session down; no callback runs after this returns.
    unsafe { self.session.invalidate() };
    // SAFETY: the session is invalidated, so nothing calls back with the context.
    drop(unsafe { Box::from_raw(self.context.as_ptr()) });
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures only; production remains deny.
pub(crate) mod tests {
  use super::*;

  /// Encodes tightly packed NV12 `pictures` the way a session does, a keyframe every
  /// `keyframe_interval`: the headers and every packet.
  pub(crate) fn encode(
    width: u32,
    height: u32,
    fps: u32,
    pictures: impl Iterator<Item = Vec<u8>>,
  ) -> (Vec<u8>, Vec<EncodedPacket>) {
    encode_with(true, width, height, fps, pictures)
  }

  /// `encode` with the media engine (`hardware`) or Apple's software encoder.
  fn encode_with(
    hardware: bool,
    width: u32,
    height: u32,
    fps: u32,
    pictures: impl Iterator<Item = Vec<u8>>,
  ) -> (Vec<u8>, Vec<EncodedPacket>) {
    let spec = SessionSpec {
      monitor: "fixture".into(),
      fps,
      capture: CaptureKind::Synthetic,
      encoder: EncoderKind::Auto,
      quality: Quality::Cqp { i: 26, p: 26 },
      cursor: false,
      clicks: false,
      audio: false,
      audio_device: None,
      microphone: false,
      microphone_device: None,
      separate_audio: false,
      output: std::path::PathBuf::new(),
      trace_frames: false,
      region: None,
      span: Vec::new(),
    };
    let mut service = VideoToolboxService::new(width, height, &spec, hardware).expect("session");
    let period = 10_000_000 / u64::from(fps);
    let keyint = u64::from(keyframe_interval(fps));
    let mut packets = Vec::new();
    let mut collect = |service: &mut VideoToolboxService| {
      while let Some(packet) = service.poll().expect("poll") {
        packets.push(packet);
      }
    };
    for (index, nv12) in (0u64..).zip(pictures) {
      let plane = Plane::filled(nv12);
      while !service
        .submit_with_source(&plane, 0, index * period, period, index % keyint == 0, None)
        .expect("submit")
      {
        collect(&mut service);
        std::thread::sleep(std::time::Duration::from_millis(1));
      }
      collect(&mut service);
    }
    service.drain().expect("drain");
    while !service.drained() {
      collect(&mut service);
    }
    (service.extra().to_vec(), packets)
  }

  #[test]
  fn length_prefixed_units_split_and_damage_is_refused() {
    let sample = [0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41];
    assert_eq!(
      length_prefixed(&sample),
      Some(vec![&[0x65, 1][..], &[0x41][..]])
    );
    assert_eq!(length_prefixed(&[0, 0, 0, 5, 1]), None);
    assert_eq!(length_prefixed(&[0, 0, 0, 0]), None);
    assert_eq!(length_prefixed(&[0, 0]), None);
    assert_eq!(length_prefixed(&[]), Some(Vec::new()));
  }

  #[test]
  fn the_bit_rate_doubles_every_six_qp_lower() {
    let at_26 = bit_rate_for(26, 1920, 1080, 30);
    assert_eq!(at_26, 9_331_200);
    assert_eq!(bit_rate_for(20, 1920, 1080, 30), at_26 * 2);
    assert_eq!(bit_rate_for(32, 1920, 1080, 30), at_26 / 2);
    assert_eq!(bit_rate_for(26, 2, 2, 1), 100_000);
  }

  #[test]
  fn apples_software_encoder_records() {
    let (headers, packets) = encode_with(
      false,
      64,
      64,
      15,
      (0..15).map(|_| vec![128; 64 * 64 * 3 / 2]),
    );
    assert!(!headers.is_empty());
    assert_eq!(packets.len(), 15);
    assert!(packets.windows(2).all(|pair| pair[0].pts < pair[1].pts));
  }

  #[test]
  fn quality_falls_as_qp_rises() {
    assert_eq!(quality_for(0), 1.0);
    assert_eq!(quality_for(51), 0.0);
    assert_eq!(quality_for(99), 0.0);
    assert!(quality_for(20) > quality_for(30));
  }
}
