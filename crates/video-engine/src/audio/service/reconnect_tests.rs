//! A microphone that disappears and returns, on scripted endpoints: no device is opened.
#![allow(clippy::expect_used)]
use super::*;
use crate::audio::PcmBlock;
use crate::types::Track;
use std::{
  collections::{BTreeMap, VecDeque},
  sync::{LazyLock, Mutex, atomic::AtomicUsize},
};

const SYSTEM: f32 = 0.25;
const MICROPHONE: f32 = 0.5;
const PACKET_FRAMES: usize = 480;
const PACKET_100NS: u64 = time::SECOND / 100;

/// One endpoint as the test plugs and unplugs it.
#[derive(Default)]
struct Script {
  unplugged: AtomicBool,
  /// Opening waits, as a stuck driver does, until this clears.
  stuck: AtomicBool,
  /// The device goes away while its capture is being stopped.
  gone_at_finish: AtomicBool,
  opens: AtomicUsize,
  /// Captures not dropped yet.
  live: AtomicUsize,
}
/// Endpoints by device id: the platform's functions have no instance to carry them.
static SCRIPTS: LazyLock<Mutex<BTreeMap<String, Arc<Script>>>> = LazyLock::new(Mutex::default);
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn gone() -> EngineError {
  EngineError::new(ErrorKind::DeviceLost, "scripted microphone", "unplugged")
}
struct FakeAudio;
struct FakeCapture {
  info: AudioSourceInfo,
  script: Arc<Script>,
  level: f32,
  started: u64,
  packets: Cell<u64>,
  paused: AtomicBool,
}
#[derive(Default)]
struct FakeEncoder(VecDeque<EncodedPacket>);

impl AudioPlatform for FakeAudio {
  type Runtime = ();
  type Capture = FakeCapture;
  type Encoder = FakeEncoder;
  const MICROPHONE_RETRY: Duration = Duration::from_millis(20);
  fn runtime(_: &Arc<Watchdog>) -> Result<()> {
    Ok(())
  }
  fn encoder() -> Result<FakeEncoder> {
    Ok(FakeEncoder::default())
  }
  fn open(endpoint: Endpoint, device: Option<String>, _: Arc<Watchdog>) -> Result<FakeCapture> {
    let id = device.expect("scripted endpoints are named");
    let script = SCRIPTS
      .lock()
      .expect("scripts")
      .get(&id)
      .cloned()
      .expect("scripted endpoint");
    script.opens.fetch_add(1, Ordering::AcqRel);
    while script.stuck.load(Ordering::Acquire) {
      std::thread::sleep(Duration::from_millis(1));
    }
    if script.unplugged.load(Ordering::Acquire) {
      return Err(gone());
    }
    script.live.fetch_add(1, Ordering::AcqRel);
    Ok(FakeCapture {
      info: AudioSourceInfo {
        device_id: id,
        ..Default::default()
      },
      script,
      level: match endpoint {
        Endpoint::System => SYSTEM,
        Endpoint::Microphone => MICROPHONE,
      },
      started: 0,
      packets: Cell::new(0),
      paused: AtomicBool::new(false),
    })
  }
  fn now() -> Result<u64> {
    Ok(100 * time::SECOND + EPOCH.elapsed().as_nanos() as u64 / 100)
  }
  fn device_lost(_: &EngineError) -> bool {
    false
  }
}
impl Drop for FakeCapture {
  fn drop(&mut self) {
    self.script.live.fetch_sub(1, Ordering::AcqRel);
  }
}
impl AudioInput for FakeCapture {
  fn source(&self) -> &AudioSourceInfo {
    &self.info
  }
  fn begin(&mut self) -> Result<()> {
    self.started = FakeAudio::now()?;
    Ok(())
  }
  fn set_paused(&self, paused: bool) {
    self.paused.store(paused, Ordering::Release);
  }
  /// Every opened endpoint counts its positions from zero again, as real ones do.
  fn try_packet(&self) -> Result<Option<AudioPacket>> {
    if self.script.unplugged.load(Ordering::Acquire) {
      return Err(gone());
    }
    loop {
      let index = self.packets.get();
      let dated = self.started + index * PACKET_100NS;
      if FakeAudio::now()? < dated + PACKET_100NS {
        return Ok(None);
      }
      self.packets.set(index + 1);
      if self.paused.load(Ordering::Acquire) {
        continue;
      }
      return Ok(Some(AudioPacket {
        data: PcmBlock::owned(vec![self.level; PACKET_FRAMES * 2]),
        raw_device_position: index * PACKET_FRAMES as u64,
        device_rate: 48000,
        position_rate: 48000,
        qpc_100ns: dated,
        read_qpc_100ns: None,
        client_rate: 48000,
        silent: false,
        discontinuity: false,
        wasapi_flags: 0,
        drift_ppm: 0.0,
      }));
    }
  }
  fn finish(self) -> Result<()> {
    if self.script.gone_at_finish.load(Ordering::Acquire) {
      return Err(gone());
    }
    Ok(())
  }
}
/// "Encodes" by keeping the PCM, so a test hears exactly what the track would carry.
impl AacEncoding for FakeEncoder {
  fn extra(&self) -> &[u8] {
    &[]
  }
  fn input(&mut self, pcm: &[i16], first_frame: u64) -> Result<()> {
    self.0.push_back(EncodedPacket {
      track: Track::Audio,
      pts: first_frame as i64,
      dts: first_frame as i64,
      duration: 0,
      keyframe: true,
      data: pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect(),
    });
    Ok(())
  }
  fn output(&mut self) -> Result<Option<EncodedPacket>> {
    Ok(self.0.pop_front())
  }
  fn drain(&mut self) -> Result<()> {
    Ok(())
  }
}

/// A recording of both endpoints, driven in real time like the session drives it.
struct Recording {
  audio: AudioService<FakeAudio>,
  microphone: Arc<Script>,
  /// Where the current mapping started: session clock and media time.
  mapped: (u64, u64),
  left: Vec<i16>,
  /// The separate tracks' left channels: system audio, microphone.
  stems: [Vec<i16>; 2],
}
impl Recording {
  fn start(name: &str) -> Self {
    Self::start_with(name, &[Track::Audio])
  }
  fn start_with(name: &str, tracks: &'static [Track]) -> Self {
    let (system_id, microphone_id) = (format!("{name} system"), format!("{name} microphone"));
    let microphone = Arc::new(Script::default());
    {
      let mut scripts = SCRIPTS.lock().expect("scripts");
      scripts.insert(system_id.clone(), Arc::default());
      scripts.insert(microphone_id.clone(), microphone.clone());
    }
    let audio = AudioService::new(
      false,
      Inputs {
        system: true,
        system_device: Some(system_id),
        microphone: true,
        microphone_device: Some(microphone_id),
        tracks,
      },
    )
    .expect("scripted audio");
    audio.start().expect("start");
    let mut recording = Self {
      audio,
      microphone,
      mapped: (0, 0),
      left: Vec::new(),
      stems: [Vec::new(), Vec::new()],
    };
    recording.resume(0);
    recording
  }
  fn resume(&mut self, media: u64) {
    let now = FakeAudio::now().expect("clock");
    self.audio.map(now, media).expect("mapping");
    self.mapped = (now, media);
  }
  fn media(&self) -> u64 {
    FakeAudio::now().expect("clock") - self.mapped.0 + self.mapped.1
  }
  fn drain(&mut self) {
    while let Some(packet) = self.audio.poll().expect("the recording goes on") {
      let left = match packet.track {
        Track::SystemAudio => &mut self.stems[0],
        Track::MicrophoneAudio => &mut self.stems[1],
        _ => &mut self.left,
      };
      assert_eq!(packet.pts as usize, left.len(), "no frame is skipped");
      left.extend(
        packet
          .data
          .as_chunks::<4>()
          .0
          .iter()
          .map(|frame| i16::from_le_bytes([frame[0], frame[1]])),
      );
    }
  }
  fn record(&mut self, length: Duration) {
    let end = Instant::now() + length;
    while Instant::now() < end {
      self.audio.advance(self.media());
      self.drain();
      std::thread::sleep(Duration::from_millis(1));
    }
  }
  fn record_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(self) {
      assert!(Instant::now() < deadline, "{what}");
      self.record(Duration::from_millis(2));
    }
  }
  fn pause(&mut self) -> u64 {
    let cut = self.media();
    self.audio.pause(cut).expect("pause");
    cut
  }
  /// Stops and returns the recorded level of every 10 ms, where it is steady.
  fn finish(self) -> Vec<Level> {
    self.finish_all()[0].clone()
  }
  /// [`finish`](Self::finish) for the mix, system audio and the microphone.
  fn finish_all(mut self) -> [Vec<Level>; 3] {
    let cut = self.media();
    self.audio.finish(cut).expect("the recording is saved");
    self.drain();
    let frames = time::sample_boundary(cut, 48000).expect("cut") as usize;
    assert_eq!(self.left.len(), frames, "the track is as long as the video");
    let levels = |left: &[i16]| {
      left
        .as_chunks::<PACKET_FRAMES>()
        .0
        .iter()
        .map(|chunk| Level::steady(chunk))
        .collect()
    };
    let [system, microphone] = &self.stems;
    for stem in [system, microphone] {
      assert!(
        stem.is_empty() || stem.len() == frames,
        "tracks end together"
      );
    }
    [levels(&self.left), levels(system), levels(microphone)]
  }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
  Silent,
  System,
  Microphone,
  Both,
  /// The first or last samples of a stream, or a mute ramp.
  Edge,
}
impl Level {
  /// The level a chunk keeps from start to end; a ramp passes through levels it does not hold.
  fn steady(chunk: &[i16]) -> Self {
    let level = Self::of(chunk[0]);
    if chunk.iter().all(|sample| Self::of(*sample) == level) {
      level
    } else {
      Self::Edge
    }
  }
  fn of(sample: i16) -> Self {
    let near = |level: f32| (i32::from(sample) - i32::from(to_i16(level))).abs() < 400;
    if near(SYSTEM + MICROPHONE) {
      Self::Both
    } else if near(MICROPHONE) {
      Self::Microphone
    } else if near(SYSTEM) {
      Self::System
    } else if near(0.0) {
      Self::Silent
    } else {
      Self::Edge
    }
  }
}
/// The levels in order, without repeats and edges.
fn sequence(levels: &[Level]) -> Vec<Level> {
  let mut sequence: Vec<Level> = levels
    .iter()
    .copied()
    .filter(|level| *level != Level::Edge)
    .collect();
  sequence.dedup();
  sequence
}

#[test]
fn a_microphone_that_returns_is_recorded_again_after_the_silence() {
  let mut recording = Recording::start("returns");
  recording.record(Duration::from_millis(200));
  assert!(!recording.audio.microphone_interrupted());
  recording
    .microphone
    .unplugged
    .store(true, Ordering::Release);
  recording.record_until("the loss is noticed", |r| r.audio.microphone_lost());
  let opens = recording.microphone.opens.load(Ordering::Acquire);
  recording.record_until("attempts repeat", |r| {
    r.microphone.opens.load(Ordering::Acquire) >= opens + 3
  });
  assert!(recording.audio.microphone_lost(), "still unplugged");
  recording
    .microphone
    .unplugged
    .store(false, Ordering::Release);
  recording.record_until("the microphone is back", |r| !r.audio.microphone_lost());
  assert!(
    recording.audio.microphone_interrupted(),
    "and that it was gone is kept"
  );
  recording.record(Duration::from_millis(250));
  let microphone = recording.microphone.clone();
  let levels = recording.finish();
  assert_eq!(
    sequence(&levels),
    [Level::Both, Level::System, Level::Both],
    "system audio never stops, the gap has no microphone: {levels:?}"
  );
  assert_eq!(microphone.live.load(Ordering::Acquire), 0, "all closed");
}

#[test]
fn a_driver_stuck_while_reopening_never_holds_up_the_recording() {
  let mut recording = Recording::start("stuck");
  recording.record(Duration::from_millis(150));
  recording.microphone.stuck.store(true, Ordering::Release);
  recording
    .microphone
    .unplugged
    .store(true, Ordering::Release);
  recording.record_until("one attempt hangs", |r| {
    r.microphone.opens.load(Ordering::Acquire) == 2
  });
  let before = recording.left.len();
  recording.record(Duration::from_millis(200));
  assert!(
    recording.left.len() >= before + 4800,
    "system audio keeps flowing beside the hung attempt"
  );
  assert_eq!(
    recording.microphone.opens.load(Ordering::Acquire),
    2,
    "never a second attempt beside a hung one"
  );
  let microphone = recording.microphone.clone();
  let levels = recording.finish();
  assert_eq!(sequence(&levels), [Level::Both, Level::System]);
  // The attempt that outlived its recording closes what it opens.
  microphone.unplugged.store(false, Ordering::Release);
  microphone.stuck.store(false, Ordering::Release);
  let deadline = Instant::now() + Duration::from_secs(5);
  std::thread::sleep(Duration::from_millis(20));
  while microphone.live.load(Ordering::Acquire) != 0 {
    assert!(Instant::now() < deadline, "an abandoned capture stays open");
    std::thread::sleep(Duration::from_millis(1));
  }
}

#[test]
fn a_microphone_returning_during_a_pause_stays_muted_until_it_is_unmuted() {
  let mut recording = Recording::start("paused");
  recording.record(Duration::from_millis(150));
  let muted = recording.media();
  recording.audio.microphone(false, muted).expect("mute");
  recording.record(Duration::from_millis(150));
  let cut = recording.pause();
  recording
    .microphone
    .unplugged
    .store(true, Ordering::Release);
  recording.record_until_paused("lost while paused", |r| r.audio.microphone_lost());
  recording
    .microphone
    .unplugged
    .store(false, Ordering::Release);
  recording.record_until_paused("back while paused", |r| !r.audio.microphone_lost());
  std::thread::sleep(Duration::from_millis(50));
  recording.resume(cut);
  recording.record(Duration::from_millis(200));
  let audible = recording.media();
  recording.audio.microphone(true, audible).expect("unmute");
  recording.record(Duration::from_millis(200));
  let levels = recording.finish();
  assert_eq!(
    sequence(&levels),
    [Level::Both, Level::System, Level::Both],
    "{levels:?}"
  );
  let unmuted = (audible / PACKET_100NS) as usize;
  assert!(
    !levels[..unmuted.saturating_sub(1)][(muted / PACKET_100NS) as usize + 3..]
      .contains(&Level::Both),
    "the mute outlives the loss: {levels:?}"
  );
}
impl Recording {
  fn record_until_paused(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(self) {
      assert!(Instant::now() < deadline, "{what}");
      self.drain();
      std::thread::sleep(Duration::from_millis(1));
    }
  }
}

#[test]
fn a_microphone_gone_at_stop_still_saves_the_recording() {
  // Regression: its failing stop failed the finish, and with it a complete recording.
  let mut recording = Recording::start("stop");
  recording.record(Duration::from_millis(150));
  recording
    .microphone
    .gone_at_finish
    .store(true, Ordering::Release);
  assert_eq!(sequence(&recording.finish()), [Level::Both]);
}

#[test]
fn separate_tracks_carry_one_source_each_and_a_muted_microphone_is_in_none_of_them() {
  let mut recording = Recording::start_with(
    "separate",
    &[Track::Audio, Track::SystemAudio, Track::MicrophoneAudio],
  );
  recording.record(Duration::from_millis(200));
  let muted = recording.media();
  recording.audio.microphone(false, muted).expect("mute");
  recording.record(Duration::from_millis(200));
  let audible = recording.media();
  recording.audio.microphone(true, audible).expect("unmute");
  recording.record(Duration::from_millis(200));
  let [mix, system, microphone] = recording.finish_all();
  assert_eq!(sequence(&mix), [Level::Both, Level::System, Level::Both]);
  assert_eq!(sequence(&system), [Level::System]);
  assert_eq!(
    sequence(&microphone),
    [Level::Microphone, Level::Silent, Level::Microphone]
  );
}
