//! AAC-LC through rusty_aac (pure Rust): 48 kHz stereo at 192 kbps, the rate the Windows encoder
//! uses, encoded as the PCM arrives. Access units go into the MP4 raw, with the
//! AudioSpecificConfig as the track's decoder configuration (never ADTS).
//!
//! The encoder starts with one priming frame, so access unit `k` decodes to input frames
//! `(k - 1) * 1024 .. k * 1024`. Units are dated as if unit `k` held input frame `k * 1024`, and
//! the MP4's edit list skips the priming (`PRIMING_FRAMES`), which puts every sample back in
//! place. The flush adds one unit past the input's last frame; it is left out, so the track ends
//! within one frame of the cut, as the engine's stop check requires.
use crate::{
  EngineError, ErrorKind, Result,
  audio::service::AacEncoding,
  time,
  types::{EncodedPacket, Track},
};
use std::collections::VecDeque;

/// The track's sample rate and channels: the shared audio owner's output.
const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// Windows' AAC bitrate.
const BITRATE: u32 = 192_000;
/// One AAC frame.
pub(crate) const FRAME: u64 = 1024;
/// The encoder's delay, which the MP4 edit list skips.
pub(crate) const PRIMING_FRAMES: u64 = FRAME;

fn failed(stage: &'static str, error: rusty_aac::Error) -> EngineError {
  EngineError::new(ErrorKind::Native, stage, error.to_string())
}

pub(crate) struct RustyAac {
  encoder: rusty_aac::AacEncoder,
  extra: Vec<u8>,
  /// Media frame of the first input sample, and of the next one expected.
  origin: Option<u64>,
  next: u64,
  pcm: Vec<f32>,
  /// After the flush: every unit but the last, which holds only the flush.
  tail: Option<VecDeque<rusty_aac::EncodedPacket>>,
}

impl RustyAac {
  pub(crate) fn new() -> Self {
    let mut encoder = rusty_aac::AacEncoder::new(rusty_aac::AacEncoderConfig {
      bitrate_bps: BITRATE,
      ..Default::default()
    });
    encoder.set_streaming(true);
    Self {
      encoder,
      extra: rusty_aac::audio_specific_config_bytes(RATE, CHANNELS),
      origin: None,
      next: 0,
      pcm: Vec::new(),
      tail: None,
    }
  }

  fn packet(&self, unit: rusty_aac::EncodedPacket) -> Result<EncodedPacket> {
    let origin = self
      .origin
      .ok_or_else(|| EngineError::protocol("AAC output before input"))?;
    let index = u64::try_from(unit.pts).map_err(|_| EngineError::protocol("Negative AAC PTS"))?;
    let first = origin
      .checked_add(index)
      .ok_or_else(|| EngineError::protocol("AAC sample index overflow"))?;
    let start = time::scale(first, time::SECOND, u64::from(RATE))?;
    let end = time::scale(
      first + u64::from(unit.duration),
      time::SECOND,
      u64::from(RATE),
    )?;
    Ok(EncodedPacket {
      track: Track::Audio,
      pts: i64::try_from(start).map_err(|_| EngineError::protocol("AAC PTS out of range"))?,
      dts: i64::try_from(start).map_err(|_| EngineError::protocol("AAC PTS out of range"))?,
      duration: end - start,
      keyframe: true,
      data: unit.data,
    })
  }
}

impl AacEncoding for RustyAac {
  fn extra(&self) -> &[u8] {
    &self.extra
  }

  fn input(&mut self, pcm: &[i16], first_frame: u64) -> Result<()> {
    if !pcm.len().is_multiple_of(2) {
      return Err(EngineError::protocol("AAC input not stereo"));
    }
    if pcm.is_empty() {
      return Ok(());
    }
    if self.tail.is_some() {
      return Err(EngineError::protocol("AAC input after drain"));
    }
    match self.origin {
      None => self.origin = Some(first_frame),
      Some(_) if first_frame != self.next => {
        return Err(EngineError::protocol("AAC input is not contiguous"));
      },
      Some(_) => {},
    }
    self.next = first_frame + (pcm.len() / 2) as u64;
    self.pcm.clear();
    self
      .pcm
      .extend(pcm.iter().map(|sample| f32::from(*sample) / 32768.0));
    self
      .encoder
      .push_pcm(&self.pcm, CHANNELS, RATE)
      .map_err(|e| failed("AAC input", e))
  }

  fn output(&mut self) -> Result<Option<EncodedPacket>> {
    let unit = match &mut self.tail {
      Some(tail) => tail.pop_front(),
      None => match self.encoder.next_packet() {
        Ok(unit) => Some(unit),
        Err(rusty_aac::Error::Again) => None,
        Err(error) => return Err(failed("AAC output", error)),
      },
    };
    unit.map(|unit| self.packet(unit)).transpose()
  }

  fn drain(&mut self) -> Result<()> {
    if self.tail.is_some() {
      return Ok(());
    }
    self.encoder.finish();
    let mut tail = VecDeque::new();
    loop {
      match self.encoder.next_packet() {
        Ok(unit) => tail.push_back(unit),
        Err(rusty_aac::Error::Eof) => break,
        Err(error) => return Err(failed("AAC drain", error)),
      }
    }
    tail.pop_back();
    self.tail = Some(tail);
    Ok(())
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures only; production remains deny.
mod tests {
  use super::*;

  /// Encodes `frames` of a 1 kHz tone from media frame `origin`, in 960-frame chunks as the audio
  /// owner feeds it.
  fn encode(origin: u64, frames: u64) -> Vec<EncodedPacket> {
    let mut aac = RustyAac::new();
    let mut packets = Vec::new();
    let mut first = origin;
    while first < origin + frames {
      let count = (origin + frames - first).min(960);
      let pcm: Vec<i16> = (first..first + count)
        .flat_map(|frame| {
          let value =
            ((frame as f64 * std::f64::consts::TAU * 1000.0 / 48000.0).sin() * 8000.0) as i16;
          [value, value]
        })
        .collect();
      aac.input(&pcm, first).expect("input");
      while let Some(packet) = aac.output().expect("output") {
        packets.push(packet);
      }
      first += count;
    }
    aac.drain().expect("drain");
    while let Some(packet) = aac.output().expect("tail") {
      packets.push(packet);
    }
    packets
  }

  #[test]
  fn units_are_contiguous_and_end_within_a_frame_of_the_input() {
    let frames = 48_000 * 3 + 500;
    let packets = encode(0, frames);
    assert_eq!(packets.len() as u64, frames.div_ceil(FRAME));
    assert_eq!(packets[0].pts, 0);
    for pair in packets.windows(2) {
      assert_eq!(pair[0].pts as u64 + pair[0].duration, pair[1].pts as u64);
    }
    let last = packets.last().expect("units");
    let end = last.pts as u64 + last.duration;
    let input_end = time::scale(frames, time::SECOND, 48_000).expect("end");
    assert!(
      end >= input_end
        && end - input_end < time::scale(FRAME, time::SECOND, 48_000).expect("frame")
    );
    assert_eq!(RustyAac::new().extra(), [0x11, 0x90]);
  }

  #[test]
  fn units_are_dated_from_the_first_input_frame_and_gaps_are_refused() {
    let packets = encode(48_000, 4096);
    assert_eq!(packets[0].pts as u64, time::SECOND);
    let mut aac = RustyAac::new();
    aac.input(&[0; 20], 0).expect("first");
    aac.input(&[0; 20], 11).expect_err("a gap");
  }

  #[test]
  fn a_decoder_reads_the_units_back() {
    let packets = encode(0, 48_000);
    let mut decoder = rusty_aac::AacDecoder::with_config_bytes(&RustyAac::new().extra)
      .expect("decoder configuration");
    let mut decoded = 0;
    for packet in &packets {
      decoded += decoder.decode(&packet.data, None).expect("decode").frames();
    }
    assert_eq!(decoded as u64, packets.len() as u64 * FRAME);
  }
}
