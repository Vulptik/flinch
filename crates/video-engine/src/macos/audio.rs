//! macOS's audio pieces for the shared audio owner (`crate::audio::service`): ScreenCaptureKit
//! streams (`sck`), rusty_aac, and the host clock ScreenCaptureKit dates its samples with.
//!
//! Each endpoint is its own stream: system audio is a stream's audio output (what the Mac plays),
//! a microphone a stream's microphone output, the chosen input or the default one. Both ask for
//! 48 kHz stereo float (a mono microphone is duplicated). Each sample buffer becomes one packet,
//! dated by its presentation time and positioned by it in frames, so a gap in the stream is a
//! gap in the timeline; a packet that does not follow the last one is a discontinuity that the
//! owner places by its date, as WASAPI's glitch flag is.
use super::sck::{Handlers, Running, Settings};
use super::stream::host_time;
use crate::audio::{
  AudioPacket, AudioSourceInfo, Endpoint, EndpointClock, PcmBlock,
  devices::{Microphone, ordered},
  service::{AudioInput, AudioPlatform},
};
use crate::software::aac::RustyAac;
use crate::watchdog::Watchdog;
use crate::{EngineError, ErrorKind, Result, time, types::MICROPHONE_MISSING_STAGE};
use objc2_av_foundation::{
  AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDevicePosition,
  AVCaptureDeviceTypeExternal, AVCaptureDeviceTypeMicrophone, AVMediaTypeAudio,
};
use objc2_core_audio_types::{
  AudioBuffer, AudioBufferList, AudioStreamBasicDescription, kAudioFormatFlagIsFloat,
  kAudioFormatFlagIsNonInterleaved, kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
  CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer,
  kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use objc2_foundation::{NSArray, NSString};
use objc2_screen_capture_kit::SCStreamOutputType;
use std::sync::{
  Arc, Mutex, MutexGuard,
  atomic::{AtomicBool, Ordering},
  mpsc::{self, Receiver, SyncSender, TrySendError},
};

/// The rate and channels every endpoint is asked for, the shared audio owner's input.
const CLIENT_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// One second of 10 ms packets.
const QUEUE: usize = 100;
/// Larger sample buffers are refused.
const MAX_FRAMES: usize = 16_384;
/// How far a packet may start from where the last one ended before it is a discontinuity.
const FOLLOW_TOLERANCE_FRAMES: u64 = 480;

fn stage(endpoint: Endpoint) -> &'static str {
  match endpoint {
    Endpoint::System => "ScreenCaptureKit system audio",
    Endpoint::Microphone => "ScreenCaptureKit microphone",
  }
}

fn stream_error(endpoint: Endpoint, reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::DeviceLost, stage(endpoint), reason)
}

pub(crate) struct MacAudio;

impl AudioPlatform for MacAudio {
  type Runtime = ();
  type Capture = Capture;
  type Encoder = RustyAac;
  fn runtime(_: &Arc<Watchdog>) -> Result<()> {
    Ok(())
  }
  fn encoder() -> Result<RustyAac> {
    Ok(RustyAac::new())
  }
  fn open(endpoint: Endpoint, device: Option<String>, watchdog: Arc<Watchdog>) -> Result<Capture> {
    Capture::open(endpoint, device, watchdog)
  }
  fn now() -> Result<u64> {
    crate::software::frames::qpc()
  }
  /// The capture reports a vanished device as `DeviceLost` itself.
  fn device_lost(_: &EngineError) -> bool {
    false
  }
}

struct Shared {
  error: Mutex<Option<EngineError>>,
  /// Packets flow only after Start, and not while paused.
  running: AtomicBool,
  paused: AtomicBool,
  /// The owner is closing the stream; its end is not a failure.
  closing: AtomicBool,
}
impl Shared {
  /// The stream callbacks never panic while holding the lock.
  fn lock(&self) -> MutexGuard<'_, Option<EngineError>> {
    self
      .error
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }
  fn fail(&self, error: EngineError) {
    if self.closing.load(Ordering::Acquire) {
      return;
    }
    let mut state = self.lock();
    if state.is_none() {
      *state = Some(error);
    }
  }
  fn error(&self) -> Option<EngineError> {
    self.lock().clone()
  }
}

/// One endpoint's ScreenCaptureKit stream.
pub(crate) struct Capture {
  source: AudioSourceInfo,
  endpoint: Endpoint,
  shared: Arc<Shared>,
  packets: Receiver<AudioPacket>,
  stream: Option<Running>,
  /// Supervises preparing and stopping the stream, under the endpoint's own stage.
  watchdog: Arc<Watchdog>,
}

impl Capture {
  /// Starts the endpoint's stream; no packet is kept before `begin`.
  fn open(endpoint: Endpoint, device: Option<String>, watchdog: Arc<Watchdog>) -> Result<Self> {
    let _prepare = watchdog.begin(endpoint.stage(), crate::limits::PREPARE_TIMEOUT)?;
    let shared = Arc::new(Shared {
      error: Mutex::new(None),
      running: AtomicBool::new(false),
      paused: AtomicBool::new(false),
      closing: AtomicBool::new(false),
    });
    let (sender, packets) = mpsc::sync_channel(QUEUE);
    // The microphone records `device` when it is connected, otherwise the default one.
    let device = match endpoint {
      Endpoint::System => None,
      Endpoint::Microphone => Some(microphone(device.as_deref())?),
    };
    let device_id = device
      .clone()
      .unwrap_or_else(|| "screencapturekit:system".to_owned());
    let wanted = match endpoint {
      Endpoint::System => SCStreamOutputType::Audio,
      Endpoint::Microphone => SCStreamOutputType::Microphone,
    };
    let reader = Mutex::new(Reader {
      endpoint,
      shared: shared.clone(),
      sender,
      clock: EndpointClock::default(),
      next: None,
      stopped: false,
    });
    let ends = shared.clone();
    let stream = Running::start(
      Settings {
        stage: stage(endpoint),
        display: None,
        configure: Box::new(move |configuration| {
          // SAFETY: plain property writes on a new configuration. The picture is the smallest
          // ScreenCaptureKit makes, once a second: a sound stream still shows a display.
          unsafe {
            configuration.setWidth(2);
            configuration.setHeight(2);
            configuration.setMinimumFrameInterval(objc2_core_media::CMTime {
              value: 1,
              timescale: 1,
              flags: objc2_core_media::CMTimeFlags::Valid,
              epoch: 0,
            });
            configuration.setShowsCursor(false);
            configuration.setSampleRate(CLIENT_RATE as isize);
            configuration.setChannelCount(CHANNELS as isize);
            match endpoint {
              Endpoint::System => configuration.setCapturesAudio(true),
              Endpoint::Microphone => {
                configuration.setCaptureMicrophone(true);
                let device = device.as_deref().map(NSString::from_str);
                configuration.setMicrophoneCaptureDeviceID(device.as_deref());
              },
            }
          }
          Ok(())
        }),
        // The screen output takes the stream's pictures, which are dropped.
        outputs: vec![SCStreamOutputType::Screen, wanted],
      },
      Handlers {
        sample: Box::new(move |sample, kind| {
          if kind == wanted {
            reader
              .lock()
              .unwrap_or_else(std::sync::PoisonError::into_inner)
              .read(sample);
          }
        }),
        stopped: Box::new(move |reason| {
          ends.fail(stream_error(
            endpoint,
            format!("The stream ended: {reason}"),
          ));
        }),
      },
    )?;
    Ok(Self {
      source: AudioSourceInfo {
        device_id,
        device_rate: CLIENT_RATE,
        mix_rate: CLIENT_RATE,
        mix_channels: CHANNELS as u16,
        mix_bits: 32,
        mix_valid_bits: 32,
        mix_format_tag: 3,
        mix_encoding: crate::audio::Encoding::PcmFloat,
        client_rate: CLIENT_RATE,
        client_channels: CHANNELS as u16,
        client_bits: 32,
        timestamp_mode: "screencapturekit_host_time_v1".into(),
        packet_position_rate: CLIENT_RATE,
        ..Default::default()
      },
      endpoint,
      shared,
      packets,
      stream: Some(stream),
      watchdog,
    })
  }

  /// Stops the stream; a failing stop is the capture's failure.
  fn close(&mut self) {
    self.shared.running.store(false, Ordering::Release);
    if let Some(mut stream) = self.stream.take()
      && let Err(error) = stream.stop()
    {
      self.shared.fail(error);
    }
    self.shared.closing.store(true, Ordering::Release);
  }
}

impl Drop for Capture {
  fn drop(&mut self) {
    self.close();
  }
}

impl AudioInput for Capture {
  fn source(&self) -> &AudioSourceInfo {
    &self.source
  }
  fn begin(&mut self) -> Result<()> {
    if let Some(error) = self.shared.error() {
      return Err(error);
    }
    self.shared.running.store(true, Ordering::Release);
    Ok(())
  }
  fn set_paused(&self, paused: bool) {
    self.shared.paused.store(paused, Ordering::Release);
  }
  fn try_packet(&self) -> Result<Option<AudioPacket>> {
    match self.packets.try_recv() {
      Ok(packet) => Ok(Some(packet)),
      Err(mpsc::TryRecvError::Empty) => match self.shared.error() {
        Some(error) => Err(error),
        None => Ok(None),
      },
      Err(mpsc::TryRecvError::Disconnected) => Err(
        self
          .shared
          .error()
          .unwrap_or_else(|| stream_error(self.endpoint, "The stream stopped")),
      ),
    }
  }
  fn finish(mut self) -> Result<()> {
    let _stop = self
      .watchdog
      .begin(self.endpoint.stage(), crate::limits::ABORT_TIMEOUT)?;
    self.close();
    match self.shared.error() {
      Some(error) => Err(error),
      None => Ok(()),
    }
  }
}

/// Turns each sample buffer into one packet for the owner.
struct Reader {
  endpoint: Endpoint,
  shared: Arc<Shared>,
  sender: SyncSender<AudioPacket>,
  clock: EndpointClock,
  /// Where the last packet ended, in frames.
  next: Option<u64>,
  /// A failure was reported; later buffers are dropped.
  stopped: bool,
}

impl Reader {
  fn read(&mut self, sample: &CMSampleBuffer) {
    if self.stopped || !self.shared.running.load(Ordering::Acquire) {
      return;
    }
    let read = crate::software::frames::qpc();
    let result = (|| {
      let read = read?;
      let Some((samples, frames, dated)) = pcm(sample, self.endpoint)? else {
        return Ok(None);
      };
      let position = time::scale(dated, u64::from(CLIENT_RATE), time::SECOND)?;
      let follows = self
        .next
        .is_none_or(|next| next.abs_diff(position) <= FOLLOW_TOLERANCE_FRAMES);
      // A packet that follows the last one continues its frames, so rounding never opens gaps.
      let position = match self.next {
        Some(next) if follows => next,
        _ => position,
      };
      if !follows {
        // A new timeline: its drift is measured afresh.
        self.clock = EndpointClock::default();
      }
      self.next = Some(position + frames as u64);
      self
        .clock
        .observe(position, CLIENT_RATE, dated, dated)
        .map_err(|mut error| {
          error
            .reason
            .push_str(&format!("; position={position}, frames={frames}"));
          error
        })?;
      if self.shared.paused.load(Ordering::Acquire) {
        return Ok(None);
      }
      Ok(Some(AudioPacket {
        data: PcmBlock::owned(samples),
        raw_device_position: position,
        device_rate: CLIENT_RATE,
        position_rate: CLIENT_RATE,
        qpc_100ns: dated,
        read_qpc_100ns: Some(read),
        client_rate: CLIENT_RATE,
        silent: false,
        discontinuity: !follows,
        wasapi_flags: 0,
        drift_ppm: self.clock.drift_ppm,
      }))
    })();
    match result {
      Ok(None) => {},
      Ok(Some(packet)) => match self.sender.try_send(packet) {
        Ok(()) => {},
        Err(TrySendError::Full(_)) => self.stop(EngineError::new(
          ErrorKind::Saturation,
          stage(self.endpoint),
          "One-second audio queue exhausted",
        )),
        // The owner closed the capture; the stream is ending.
        Err(TrySendError::Disconnected(_)) => self.stopped = true,
      },
      Err(error) => self.stop(error),
    }
  }

  fn stop(&mut self, error: EngineError) {
    self.stopped = true;
    self.shared.fail(error);
  }
}

/// A sample buffer's PCM as interleaved stereo, its frame count and its date, or none for an
/// empty buffer.
fn pcm(sample: &CMSampleBuffer, endpoint: Endpoint) -> Result<Option<(Vec<f32>, usize, u64)>> {
  // SAFETY: plain reads of a valid sample buffer.
  if !unsafe { sample.is_valid() } {
    return Ok(None);
  }
  // SAFETY: as above.
  let frames = usize::try_from(unsafe { sample.num_samples() }).unwrap_or(0);
  if frames == 0 {
    return Ok(None);
  }
  if frames > MAX_FRAMES {
    return Err(EngineError::new(
      ErrorKind::Saturation,
      stage(endpoint),
      "An audio buffer exceeds its bound",
    ));
  }
  // SAFETY: as above.
  let dated = host_time(unsafe { sample.presentation_time_stamp() })
    .ok_or_else(|| stream_error(endpoint, "An audio buffer has no time"))?;
  // SAFETY: as above.
  let format = unsafe { sample.format_description() }
    .ok_or_else(|| stream_error(endpoint, "An audio buffer has no format"))?;
  // SAFETY: a valid audio format description; the description lives as long as `format`.
  let description = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref() }
    .copied()
    .ok_or_else(|| stream_error(endpoint, "An audio buffer has no stream format"))?;
  let layout = Layout::of(&description).ok_or_else(|| {
    stream_error(
      endpoint,
      format!(
        "Unexpected audio format: {} Hz, {} channels, {} bits, flags {:#x}",
        description.mSampleRate,
        description.mChannelsPerFrame,
        description.mBitsPerChannel,
        description.mFormatFlags
      ),
    )
  })?;
  let mut needed = 0usize;
  // SAFETY: asks only for the buffer list's size.
  let status = unsafe {
    sample.audio_buffer_list_with_retained_block_buffer(
      &mut needed,
      std::ptr::null_mut(),
      0,
      None,
      None,
      kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
      std::ptr::null_mut(),
    )
  };
  if status != 0 || needed < std::mem::size_of::<AudioBufferList>() {
    return Err(stream_error(
      endpoint,
      format!("An audio buffer cannot be read (error {status})"),
    ));
  }
  // u64 storage keeps the list's pointers aligned.
  let mut storage = vec![0u64; needed.div_ceil(8)];
  let list = storage.as_mut_ptr().cast::<AudioBufferList>();
  let mut block = std::ptr::null_mut();
  // SAFETY: `list` has `needed` writable bytes; `block` receives a +1 block buffer that keeps
  // the list's data alive.
  let status = unsafe {
    sample.audio_buffer_list_with_retained_block_buffer(
      std::ptr::null_mut(),
      list,
      needed,
      None,
      None,
      kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
      &mut block,
    )
  };
  let block = std::ptr::NonNull::new(block)
    .filter(|_| status == 0)
    // SAFETY: the call returned a +1 reference.
    .map(|block| unsafe { CFRetained::from_raw(block) })
    .ok_or_else(|| {
      stream_error(
        endpoint,
        format!("An audio buffer cannot be read (error {status})"),
      )
    })?;
  // SAFETY: the list was filled above; its `mNumberBuffers` buffers follow its header within
  // `needed` bytes.
  let buffers: &[AudioBuffer] = unsafe {
    let count = (*list).mNumberBuffers as usize;
    if std::mem::offset_of!(AudioBufferList, mBuffers) + count * std::mem::size_of::<AudioBuffer>()
      > needed
    {
      return Err(stream_error(endpoint, "An audio buffer list is malformed"));
    }
    std::slice::from_raw_parts((&raw const (*list).mBuffers).cast::<AudioBuffer>(), count)
  };
  let mut planes = Vec::with_capacity(buffers.len());
  for buffer in buffers {
    let floats = buffer.mDataByteSize as usize / 4;
    if buffer.mData.is_null() || floats == 0 {
      return Err(stream_error(endpoint, "An audio buffer is empty"));
    }
    // SAFETY: the block buffer holds `mDataByteSize` bytes at `mData`, 16-byte aligned, until it
    // is released after the copy below.
    planes.push(unsafe { std::slice::from_raw_parts(buffer.mData.cast::<f32>(), floats) });
  }
  let samples = interleave(&planes, layout, frames)
    .ok_or_else(|| stream_error(endpoint, "An audio buffer is shorter than its frames"))?;
  drop(block);
  Ok(Some((samples, frames, dated)))
}

/// How a buffer's channels are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
  channels: usize,
  /// One buffer per channel rather than one interleaved buffer.
  planar: bool,
}

impl Layout {
  /// The layout of 48 kHz 32-bit float PCM with one or two channels; anything else is refused.
  fn of(description: &AudioStreamBasicDescription) -> Option<Self> {
    let float = description.mFormatID == kAudioFormatLinearPCM
      && description.mFormatFlags & kAudioFormatFlagIsFloat != 0
      && description.mBitsPerChannel == 32;
    let channels = description.mChannelsPerFrame as usize;
    (float
      && description.mSampleRate == f64::from(CLIENT_RATE)
      && (1..=CHANNELS).contains(&channels))
    .then_some(Self {
      channels,
      planar: description.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0,
    })
  }
}

/// `frames` frames of `planes` as interleaved stereo; a mono source is duplicated.
fn interleave(planes: &[&[f32]], layout: Layout, frames: usize) -> Option<Vec<f32>> {
  let mut out = Vec::with_capacity(frames * CHANNELS);
  for frame in 0..frames {
    for channel in 0..CHANNELS {
      let source = channel.min(layout.channels - 1);
      let value = if layout.planar {
        planes.get(source)?.get(frame)?
      } else {
        planes.first()?.get(frame * layout.channels + source)?
      };
      out.push(*value);
    }
  }
  Some(out)
}

/// The microphone a recording opens: `device` when it is connected, otherwise the default one.
fn microphone(device: Option<&str>) -> Result<String> {
  let connected = microphones()?;
  let found = match device {
    Some(device) => connected.iter().find(|microphone| microphone.id == device),
    None => connected.first(),
  };
  found
    .map(|microphone| microphone.id.clone())
    .ok_or_else(|| {
      // As on Windows, a recording does not start without its microphone; the app explains it.
      EngineError::new(
        ErrorKind::DeviceLost,
        MICROPHONE_MISSING_STAGE,
        "No microphone is connected",
      )
    })
}

/// The microphones the settings picker offers, the default one first.
pub fn microphones() -> Result<Vec<Microphone>> {
  // SAFETY: the device type and media type constants are valid strings; the discovery session
  // only lists devices.
  let (found, default) = unsafe {
    let audio = AVMediaTypeAudio.ok_or_else(|| {
      EngineError::new(
        ErrorKind::Capability,
        "microphones",
        "AVFoundation has no audio media type",
      )
    })?;
    let types = NSArray::from_slice(&[AVCaptureDeviceTypeMicrophone, AVCaptureDeviceTypeExternal]);
    let session =
      AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
        &types,
        Some(audio),
        AVCaptureDevicePosition::Unspecified,
      );
    let found: Vec<Microphone> = session
      .devices()
      .iter()
      .map(|device| Microphone {
        id: device.uniqueID().to_string(),
        name: device.localizedName().to_string(),
      })
      .collect();
    let default = AVCaptureDevice::defaultDeviceWithMediaType(audio)
      .map(|device| device.uniqueID().to_string());
    (found, default)
  };
  Ok(ordered(found, default.as_deref()))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn description(rate: f64, channels: u32, flags: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
      mSampleRate: rate,
      mFormatID: kAudioFormatLinearPCM,
      mFormatFlags: flags,
      mBytesPerPacket: 4,
      mFramesPerPacket: 1,
      mBytesPerFrame: 4,
      mChannelsPerFrame: channels,
      mBitsPerChannel: 32,
      mReserved: 0,
    }
  }

  #[test]
  fn only_48_khz_float_with_one_or_two_channels_is_read() {
    let planar = kAudioFormatFlagIsFloat | kAudioFormatFlagIsNonInterleaved;
    assert_eq!(
      Layout::of(&description(48_000.0, 2, planar)),
      Some(Layout {
        channels: 2,
        planar: true
      })
    );
    assert_eq!(
      Layout::of(&description(48_000.0, 1, kAudioFormatFlagIsFloat)),
      Some(Layout {
        channels: 1,
        planar: false
      })
    );
    assert_eq!(Layout::of(&description(44_100.0, 2, planar)), None);
    assert_eq!(Layout::of(&description(48_000.0, 3, planar)), None);
    assert_eq!(Layout::of(&description(48_000.0, 2, 0)), None);
  }

  #[test]
  fn channels_are_interleaved_and_mono_is_duplicated() {
    let planar = Layout {
      channels: 2,
      planar: true,
    };
    assert_eq!(
      interleave(&[&[1.0, 2.0], &[3.0, 4.0]], planar, 2),
      Some(vec![1.0, 3.0, 2.0, 4.0])
    );
    let packed = Layout {
      channels: 2,
      planar: false,
    };
    assert_eq!(
      interleave(&[&[1.0, 3.0, 2.0, 4.0]], packed, 2),
      Some(vec![1.0, 3.0, 2.0, 4.0])
    );
    let mono = Layout {
      channels: 1,
      planar: false,
    };
    assert_eq!(
      interleave(&[&[1.0, 2.0]], mono, 2),
      Some(vec![1.0, 1.0, 2.0, 2.0])
    );
    assert_eq!(interleave(&[&[1.0]], planar, 2), None, "short planes");
  }
}
