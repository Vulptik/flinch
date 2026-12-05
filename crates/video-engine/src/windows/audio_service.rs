//! Windows' audio pieces for the shared audio owner (`crate::audio::service`): WASAPI endpoints,
//! the Media Foundation AAC encoder under COM and Media Foundation, and QPC as the clock.
use super::audio::{AacEncoder, AudioCapture, Endpoint};
use crate::audio::{
  AudioPacket, AudioSourceInfo,
  service::{AacEncoding, AudioInput, AudioPlatform},
};
use crate::watchdog::{Stage, Watchdog, Watched};
use crate::{EngineError, Result, types::EncodedPacket};
use std::sync::Arc;

pub use crate::audio::service::Inputs;
pub(crate) type AudioService = crate::audio::service::AudioService<WindowsAudio>;

pub(crate) struct WindowsAudio;

/// COM and Media Foundation for the encoder's thread; Media Foundation shuts down first.
pub(crate) struct AudioRuntime {
  _mf: Watched<super::MediaRuntime>,
  _com: Watched<super::Apartment>,
}

impl AudioPlatform for WindowsAudio {
  type Runtime = AudioRuntime;
  type Capture = AudioCapture;
  type Encoder = AacEncoder;
  fn runtime(watchdog: &Arc<Watchdog>) -> Result<AudioRuntime> {
    let com = Watched::new(
      super::Apartment::new()?,
      watchdog.clone(),
      Stage::AudioEncode,
    );
    let mf = Watched::new(
      super::MediaRuntime::new()?,
      watchdog.clone(),
      Stage::AudioEncode,
    );
    Ok(AudioRuntime { _mf: mf, _com: com })
  }
  fn encoder() -> Result<AacEncoder> {
    AacEncoder::new()
  }
  fn open(
    endpoint: Endpoint,
    device: Option<String>,
    watchdog: Arc<Watchdog>,
  ) -> Result<AudioCapture> {
    AudioCapture::prepare_with_watchdog(endpoint, device, watchdog)
  }
  fn now() -> Result<u64> {
    super::qpc()
  }
  fn device_lost(error: &EngineError) -> bool {
    error.native_code == Some(windows::Win32::Media::Audio::AUDCLNT_E_DEVICE_INVALIDATED.0)
  }
}

impl AudioInput for AudioCapture {
  fn source(&self) -> &AudioSourceInfo {
    &self.source
  }
  fn begin(&mut self) -> Result<()> {
    AudioCapture::begin(self)
  }
  fn set_paused(&self, paused: bool) {
    AudioCapture::set_paused(self, paused)
  }
  fn try_packet(&self) -> Result<Option<AudioPacket>> {
    AudioCapture::try_packet(self)
  }
  fn finish(self) -> Result<()> {
    AudioCapture::finish(self)
  }
}

impl AacEncoding for AacEncoder {
  fn extra(&self) -> &[u8] {
    &self.extra
  }
  fn input(&mut self, pcm: &[i16], first_frame: u64) -> Result<()> {
    AacEncoder::input(self, pcm, first_frame)
  }
  fn output(&mut self) -> Result<Option<EncodedPacket>> {
    AacEncoder::output(self)
  }
  fn drain(&mut self) -> Result<()> {
    AacEncoder::drain(self)
  }
}
