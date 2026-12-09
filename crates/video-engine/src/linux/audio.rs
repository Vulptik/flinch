//! Linux's audio pieces for the shared audio owner (`crate::audio::service`): PipeWire capture,
//! rusty_aac, and CLOCK_MONOTONIC, the clock PipeWire dates its cycles with.
//!
//! Each endpoint is a PipeWire capture stream on its own main-loop thread: system audio records
//! the default output's monitor (`stream.capture.sink`), the microphone the chosen input or the
//! default one. The stream asks for 48 kHz stereo float, which PipeWire converts to (a mono
//! microphone is duplicated). Each buffer becomes one packet, positioned by the graph's tick
//! counter and dated from the cycle's monotonic time less the stream's delay, as WASAPI dates
//! its packets.
use crate::audio::{
  AudioPacket, AudioSourceInfo, Endpoint, EndpointClock, PcmBlock,
  devices::{Microphone, ordered},
  service::{AudioInput, AudioPlatform},
};
use crate::software::aac::RustyAac;
use crate::watchdog::Watchdog;
use crate::{EngineError, ErrorKind, Result, time, types::MICROPHONE_MISSING_STAGE};
use pipewire as pw;
use pw::spa;
use std::{
  cell::{Cell, RefCell},
  rc::Rc,
  sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TrySendError},
  },
  thread::JoinHandle,
  time::{Duration, Instant},
};

/// The rate and channels the shared owner places and mixes.
const CLIENT_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// How long PipeWire has to link the stream and agree on its format.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(5);
/// One second of packets at PipeWire's smallest common quantum.
const QUEUE: usize = 100;
/// The largest buffer taken: 8192 frames (170 ms) is beyond any quantum PipeWire uses.
const MAX_FRAMES: usize = 8192;

pub(crate) struct LinuxAudio;

impl AudioPlatform for LinuxAudio {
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

fn stream_error(endpoint: Endpoint, reason: impl Into<String>) -> EngineError {
  EngineError::new(
    ErrorKind::DeviceLost,
    match endpoint {
      Endpoint::System => "PipeWire system audio",
      Endpoint::Microphone => "PipeWire microphone",
    },
    reason,
  )
}

/// What the PipeWire thread tells the owner.
#[derive(Default)]
struct State {
  /// The graph rate the stream's ticks count, once the format is agreed.
  rate: Option<u32>,
  error: Option<EngineError>,
}

struct Shared {
  state: Mutex<State>,
  /// Packets flow only after Start, and not while paused.
  running: AtomicBool,
  paused: AtomicBool,
  /// The owner is closing the stream; its disconnection is not a failure.
  closing: AtomicBool,
}
impl Shared {
  /// The PipeWire callbacks never panic while holding the lock.
  fn lock(&self) -> MutexGuard<'_, State> {
    self
      .state
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }
  fn fail(&self, error: EngineError) {
    if self.closing.load(Ordering::Acquire) {
      return;
    }
    let mut state = self.lock();
    if state.error.is_none() {
      state.error = Some(error);
    }
  }
  fn error(&self) -> Option<EngineError> {
    self.lock().error.clone()
  }
}

/// One endpoint's PipeWire stream.
pub(crate) struct Capture {
  source: AudioSourceInfo,
  endpoint: Endpoint,
  shared: Arc<Shared>,
  packets: Receiver<AudioPacket>,
  quit: Option<pw::channel::Sender<()>>,
  thread: Option<JoinHandle<()>>,
  /// Supervises preparing and stopping the stream, under the endpoint's own stage.
  watchdog: Arc<Watchdog>,
}

impl Capture {
  /// Connects the stream and waits until PipeWire has agreed on the format; no packet is kept
  /// before `begin`.
  fn open(endpoint: Endpoint, device: Option<String>, watchdog: Arc<Watchdog>) -> Result<Self> {
    let _prepare = watchdog.begin(endpoint.stage(), crate::limits::PREPARE_TIMEOUT)?;
    let shared = Arc::new(Shared {
      state: Mutex::new(State::default()),
      running: AtomicBool::new(false),
      paused: AtomicBool::new(false),
      closing: AtomicBool::new(false),
    });
    let (sender, packets) = mpsc::sync_channel(QUEUE);
    let (quit, quits) = pw::channel::channel::<()>();
    let owner = shared.clone();
    let device_id = match (endpoint, &device) {
      (Endpoint::System, _) => "pipewire:default-output-monitor".to_owned(),
      (Endpoint::Microphone, Some(name)) => format!("pipewire:{name}"),
      (Endpoint::Microphone, None) => "pipewire:default-input".to_owned(),
    };
    let thread = std::thread::Builder::new()
      .name("PipeWire audio".into())
      .spawn(move || {
        if let Err(error) = run(endpoint, device.as_deref(), &owner, sender, quits) {
          owner.fail(error);
        }
      })
      .map_err(|e| EngineError::io("PipeWire audio thread", e))?;
    let mut capture = Self {
      source: AudioSourceInfo::default(),
      endpoint,
      shared,
      packets,
      quit: Some(quit),
      thread: Some(thread),
      watchdog,
    };
    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    let rate = loop {
      {
        let state = capture.shared.lock();
        if let Some(error) = &state.error {
          let error = error.clone();
          drop(state);
          capture.close();
          return Err(error);
        }
        if let Some(rate) = state.rate {
          break rate;
        }
      }
      if Instant::now() >= deadline {
        capture.close();
        return Err(EngineError::new(
          ErrorKind::Timeout,
          match endpoint {
            Endpoint::System => "PipeWire system audio",
            Endpoint::Microphone => "PipeWire microphone",
          },
          "PipeWire agreed on no audio format",
        ));
      }
      std::thread::sleep(Duration::from_millis(2));
    };
    capture.source = AudioSourceInfo {
      device_id,
      device_rate: rate,
      mix_rate: rate,
      mix_channels: CHANNELS as u16,
      mix_bits: 32,
      mix_valid_bits: 32,
      mix_format_tag: 3,
      mix_encoding: crate::audio::Encoding::PcmFloat,
      client_rate: CLIENT_RATE,
      client_channels: CHANNELS as u16,
      client_bits: 32,
      timestamp_mode: "pipewire_cycle_time_v1".into(),
      packet_position_rate: rate,
      ..Default::default()
    };
    Ok(capture)
  }

  /// Ends the PipeWire loop and waits for its thread.
  fn close(&mut self) {
    self.shared.running.store(false, Ordering::Release);
    self.shared.closing.store(true, Ordering::Release);
    if let Some(quit) = self.quit.take() {
      // The loop may have ended already; then there is nothing to stop.
      let _ = quit.send(());
    }
    if let Some(thread) = self.thread.take()
      && thread.join().is_err()
    {
      let mut state = self.shared.lock();
      if state.error.is_none() {
        state.error = Some(stream_error(self.endpoint, "The PipeWire thread panicked"));
      }
    }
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
          .unwrap_or_else(|| stream_error(self.endpoint, "The PipeWire stream stopped")),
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

/// The PipeWire thread: a main loop that owns the connection, the stream and its callbacks.
fn run(
  endpoint: Endpoint,
  device: Option<&str>,
  shared: &Arc<Shared>,
  sender: SyncSender<AudioPacket>,
  quits: pw::channel::Receiver<()>,
) -> Result<()> {
  let native =
    move |stage: &'static str| move |e: pw::Error| stream_error(endpoint, format!("{stage}: {e}"));
  let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(native("main loop"))?;
  let context = pw::context::ContextRc::new(&main_loop, None).map_err(native("context"))?;
  let core = context.connect_rc(None).map_err(native("connection"))?;
  let target = match endpoint {
    Endpoint::System => device.map(str::to_owned),
    Endpoint::Microphone => Some(microphone(&main_loop, &core, device)?.ok_or_else(|| {
      // As on Windows, a recording does not start without its microphone; the app explains it.
      EngineError::new(
        ErrorKind::DeviceLost,
        MICROPHONE_MISSING_STAGE,
        "No microphone is connected",
      )
    })?),
  };
  let mut properties = pw::properties::properties! {
    *pw::keys::MEDIA_TYPE => "Audio",
    *pw::keys::MEDIA_CATEGORY => "Capture",
    *pw::keys::MEDIA_ROLE => "Production",
  };
  match endpoint {
    Endpoint::System => properties.insert(*pw::keys::STREAM_CAPTURE_SINK, "true"),
    // The microphone stays on the input it opened, as on Windows: when that input goes away
    // the stream ends (the recording keeps silence) instead of moving to another input, or to
    // the speakers' monitor, which would record the system audio twice.
    Endpoint::Microphone => {
      properties.insert("node.dont-reconnect", "true");
      properties.insert("node.dont-fallback", "true");
    },
  }
  if let Some(target) = &target {
    // `target.object` (PW_KEY_TARGET_OBJECT, behind a pipewire crate feature).
    properties.insert("target.object", target.as_str());
  }
  let stream = pw::stream::StreamBox::new(
    &core,
    match endpoint {
      Endpoint::System => "Flinch system audio",
      Endpoint::Microphone => "Flinch microphone",
    },
    properties,
  )
  .map_err(native("stream"))?;
  let formats = shared.clone();
  let states = shared.clone();
  let buffers = shared.clone();
  let mut reader = Reader {
    endpoint,
    shared: buffers,
    sender,
    clock: EndpointClock::default(),
    timeline: Timeline::default(),
    stopped: false,
  };
  let _listener = stream
    .add_local_listener_with_user_data(())
    .state_changed(move |_, _, _, state| match state {
      pw::stream::StreamState::Error(reason) => states.fail(stream_error(endpoint, reason)),
      pw::stream::StreamState::Unconnected => {
        states.fail(stream_error(endpoint, "The audio stream ended"))
      },
      _ => {},
    })
    .param_changed(move |stream, _, id, param| {
      if id != spa::param::ParamType::Format.as_raw() {
        return;
      }
      let Some(param) = param else {
        return;
      };
      let mut info = spa::param::audio::AudioInfoRaw::new();
      if info.parse(param).is_err()
        || info.format() != spa::param::audio::AudioFormat::F32LE
        || info.rate() != CLIENT_RATE
        || info.channels() as usize != CHANNELS
      {
        formats.fail(stream_error(
          endpoint,
          "PipeWire chose another audio format",
        ));
        return;
      }
      // Ticks count the graph's rate, which the stream converts from.
      let rate = stream
        .time()
        .ok()
        .map(|time| time.rate().denom)
        .filter(|rate| (8000..=384_000).contains(rate))
        .unwrap_or(CLIENT_RATE);
      formats.lock().rate = Some(rate);
    })
    .process(move |stream, _| reader.read(stream))
    .register()
    .map_err(native("stream callbacks"))?;
  let format = format_request()?;
  let mut params =
    [spa::pod::Pod::from_bytes(&format).ok_or_else(|| stream_error(endpoint, "Bad format"))?];
  stream
    .connect(
      spa::utils::Direction::Input,
      None,
      pw::stream::StreamFlags::AUTOCONNECT
        | pw::stream::StreamFlags::MAP_BUFFERS
        | pw::stream::StreamFlags::RT_PROCESS,
      &mut params,
    )
    .map_err(native("stream connection"))?;
  let quitting = main_loop.clone();
  let _quit = quits.attach(main_loop.loop_(), move |()| quitting.quit());
  main_loop.run();
  stream
    .disconnect()
    .map_err(native("stream disconnection"))?;
  Ok(())
}

/// Connected inputs (`Audio/Source` nodes), the desktop's default first, then by name. Each id
/// is the node name a recording targets, which stays the same across restarts.
pub fn microphones() -> Result<Vec<Microphone>> {
  let native = |stage: &'static str| {
    move |e: pw::Error| stream_error(Endpoint::Microphone, format!("{stage}: {e}"))
  };
  let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(native("main loop"))?;
  let context = pw::context::ContextRc::new(&main_loop, None).map_err(native("context"))?;
  let core = context.connect_rc(None).map_err(native("connection"))?;
  let inputs = inputs(&main_loop, &core)?;
  let default = default_input(&inputs).map(str::to_owned);
  let found = inputs
    .sources
    .into_iter()
    .map(|input| Microphone {
      id: input.name,
      name: input.description,
    })
    .collect();
  Ok(ordered(found, default.as_deref()))
}

/// The input the microphone records, by node name: `device` when PipeWire has it, otherwise
/// the default input. `None` when there is no input at all.
fn microphone(
  main_loop: &pw::main_loop::MainLoopRc,
  core: &pw::core::CoreRc,
  device: Option<&str>,
) -> Result<Option<String>> {
  let inputs = inputs(main_loop, core)?;
  Ok(match device {
    Some(device) => inputs.knows(device).then(|| device.to_owned()),
    None => default_input(&inputs).map(str::to_owned),
  })
}

/// One PipeWire input.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Input {
  name: String,
  /// The name the desktop shows, such as "Built-in Audio Analog Stereo".
  description: String,
  priority: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Inputs {
  sources: Vec<Input>,
  /// The `default` metadata's `default.audio.source`, when set.
  default: Option<String>,
}
impl Inputs {
  fn knows(&self, name: &str) -> bool {
    self.sources.iter().any(|source| source.name == name)
  }
}

/// The desktop's default input (the `default` metadata's choice), otherwise the input the
/// session manager ranks first.
fn default_input(inputs: &Inputs) -> Option<&str> {
  inputs
    .default
    .as_deref()
    .filter(|name| inputs.knows(name))
    .or_else(|| {
      inputs
        .sources
        .iter()
        .max_by_key(|source| source.priority)
        .map(|source| source.name.as_str())
    })
}

/// PipeWire's inputs and its default one. Two registry roundtrips answer it: the objects, then
/// the default metadata's properties.
fn inputs(main_loop: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> Result<Inputs> {
  #[derive(Default)]
  struct Scan {
    found: Inputs,
    metadata: Option<(pw::metadata::Metadata, pw::metadata::MetadataListener)>,
  }
  let native = |stage: &'static str| {
    move |e: pw::Error| stream_error(Endpoint::Microphone, format!("{stage}: {e}"))
  };
  let registry = core.get_registry_rc().map_err(native("registry"))?;
  let scan = Rc::new(RefCell::new(Scan::default()));
  let (found, binder) = (scan.clone(), registry.clone());
  let _listener = registry
    .add_listener_local()
    .global(move |global| {
      let Some(props) = global.props else {
        return;
      };
      match global.type_ {
        pw::types::ObjectType::Node if props.get("media.class") == Some("Audio/Source") => {
          if let Some(name) = props.get("node.name") {
            let description = ["node.description", "node.nick"]
              .into_iter()
              .find_map(|key| props.get(key).filter(|value| !value.trim().is_empty()))
              .unwrap_or(name);
            let priority = props
              .get("priority.session")
              .and_then(|value| value.parse().ok())
              .unwrap_or(0);
            found.borrow_mut().found.sources.push(Input {
              name: name.to_owned(),
              description: description.to_owned(),
              priority,
            });
          }
        },
        pw::types::ObjectType::Metadata
          if props.get("metadata.name") == Some("default") && found.borrow().metadata.is_none() =>
        {
          let Ok(metadata) = binder.bind::<pw::metadata::Metadata, _>(global) else {
            return;
          };
          let defaults = found.clone();
          let listener = metadata
            .add_listener_local()
            .property(move |_, key, _, value| {
              if key == Some("default.audio.source")
                && let Some(name) = value.and_then(default_name)
              {
                defaults.borrow_mut().found.default = Some(name);
              }
              0
            })
            .register();
          found.borrow_mut().metadata = Some((metadata, listener));
        },
        _ => {},
      }
    })
    .register();
  roundtrip(main_loop, core)?;
  roundtrip(main_loop, core)?;
  let mut scan = scan.borrow_mut();
  // The metadata listener holds the scan: dropping it here frees both.
  scan.metadata = None;
  Ok(std::mem::take(&mut scan.found))
}

/// The node name in a default-device metadata value: `{"name": "..."}`.
fn default_name(value: &str) -> Option<String> {
  serde_json::from_str::<serde_json::Value>(value)
    .ok()?
    .get("name")?
    .as_str()
    .map(str::to_owned)
}

/// Waits until PipeWire has answered everything asked before, running the loop meanwhile.
fn roundtrip(main_loop: &pw::main_loop::MainLoopRc, core: &pw::core::CoreRc) -> Result<()> {
  let native = |stage: &'static str| {
    move |e: pw::Error| stream_error(Endpoint::Microphone, format!("{stage}: {e}"))
  };
  let done = Rc::new(Cell::new(false));
  let pending = core.sync(0).map_err(native("registry roundtrip"))?;
  let finished = done.clone();
  let _listener = core
    .add_listener_local()
    .done(move |id, seq| {
      if id == pw::core::PW_ID_CORE && seq == pending {
        finished.set(true);
      }
    })
    .register();
  let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
  while !done.get() {
    if Instant::now() >= deadline {
      return Err(EngineError::new(
        ErrorKind::Timeout,
        "PipeWire microphone",
        "PipeWire did not list its inputs",
      ));
    }
    main_loop
      .loop_()
      .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
  }
  Ok(())
}

/// How far the graph's ticks may disagree with the cycle dates between two buffers before the
/// ticks are taken to count another device's clock.
const TICK_TOLERANCE_100NS: u64 = 200_000;

/// The packets' device positions. The graph's ticks count the clock of whichever device drives
/// the graph, so they jump (often backwards, sometimes to another rate) when that device changes,
/// such as when a stream starts playing into the microphone's graph. Positions follow the ticks
/// while they agree with the cycle dates; at a jump they carry on from the dates instead, and the
/// packet is a discontinuity that the owner places by its date, as WASAPI's glitch flag is.
#[derive(Default)]
struct Timeline {
  /// The last buffer's ticks, rate, position and date.
  last: Option<(u64, u32, u64, u64)>,
}

impl Timeline {
  /// The position of a buffer at `ticks` of a graph at `rate`, dated `dated`, and whether it
  /// starts a new timeline.
  fn place(&mut self, ticks: u64, rate: u32, dated: u64) -> Result<(u64, bool)> {
    let Some((last_ticks, last_rate, last_position, last_date)) = self.last else {
      self.last = Some((ticks, rate, ticks, dated));
      return Ok((ticks, false));
    };
    let elapsed = dated.saturating_sub(last_date);
    let follows = rate == last_rate
      && ticks >= last_ticks
      && time::scale(ticks - last_ticks, time::SECOND, u64::from(rate))?.abs_diff(elapsed)
        <= TICK_TOLERANCE_100NS;
    let (position, rebased) = if follows {
      (last_position + (ticks - last_ticks), false)
    } else {
      let carried = time::scale(last_position, u64::from(rate), u64::from(last_rate))?;
      let advance = time::scale(elapsed, u64::from(rate), time::SECOND)?.max(1);
      (
        carried
          .checked_add(advance)
          .ok_or_else(|| EngineError::protocol("Audio position overflow"))?,
        true,
      )
    };
    self.last = Some((ticks, rate, position, dated));
    Ok((position, rebased))
  }
}

/// Turns each PipeWire buffer into one packet for the owner.
struct Reader {
  endpoint: Endpoint,
  shared: Arc<Shared>,
  sender: SyncSender<AudioPacket>,
  clock: EndpointClock,
  timeline: Timeline,
  /// A failure was reported; later buffers are dropped.
  stopped: bool,
}

impl Reader {
  fn read(&mut self, stream: &pw::stream::Stream) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
      return;
    };
    if self.stopped || !self.shared.running.load(Ordering::Acquire) {
      return;
    }
    let read = crate::software::frames::qpc();
    let time = stream.time();
    let result = (|| {
      let read = read?;
      let time = time.map_err(|e| stream_error(self.endpoint, format!("stream time: {e}")))?;
      let Some(data) = buffer.datas_mut().first_mut() else {
        return Ok(None);
      };
      let chunk = data.chunk();
      let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
      let frames = size / (CHANNELS * 4);
      if frames == 0 {
        return Ok(None);
      }
      if frames > MAX_FRAMES {
        return Err(EngineError::new(
          ErrorKind::Saturation,
          "PipeWire audio",
          "An audio buffer exceeds its bound",
        ));
      }
      let bytes = data
        .data()
        .and_then(|memory| memory.get(offset..offset + frames * CHANNELS * 4))
        .ok_or_else(|| stream_error(self.endpoint, "Audio data lies outside its buffer"))?;
      let samples: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|sample| f32::from_le_bytes(*sample))
        .collect();
      let rate = time.rate().denom;
      if !(8000..=384_000).contains(&rate) || time.now() <= 0 {
        return Err(stream_error(self.endpoint, "PipeWire gave no stream clock"));
      }
      // The buffer's first frame was captured its own length plus the stream delay before the
      // cycle's time; the graph's ticks number the frames.
      let span = i64::try_from(time::scale(
        frames as u64,
        u64::from(rate),
        u64::from(CLIENT_RATE),
      )?)
      .map_err(|_| EngineError::protocol("Audio buffer span out of range"))?;
      let back = time.delay().saturating_add(span).max(0).unsigned_abs();
      let back = time::scale(back, time::SECOND, u64::from(rate))?;
      let dated = (time.now().unsigned_abs() / 100)
        .checked_sub(back)
        .ok_or_else(|| EngineError::protocol("Audio buffer predates the clock"))?;
      let (position, rebased) = self.timeline.place(time.ticks(), rate, dated)?;
      if rebased {
        // Another device's clock: its drift is measured afresh.
        self.clock = EndpointClock::default();
      }
      self
        .clock
        .observe(position, rate, dated, dated)
        .map_err(|mut error| {
          error
            .reason
            .push_str(&format!("; ticks={position}, frames={frames}"));
          error
        })?;
      if self.shared.paused.load(Ordering::Acquire) {
        return Ok(None);
      }
      Ok(Some(AudioPacket {
        data: PcmBlock::owned(samples),
        raw_device_position: position,
        device_rate: rate,
        position_rate: rate,
        qpc_100ns: dated,
        read_qpc_100ns: Some(read),
        client_rate: CLIENT_RATE,
        silent: false,
        discontinuity: rebased,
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
          "PipeWire audio",
          "One-second audio queue exhausted",
        )),
        // The owner closed the capture; the loop is ending.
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

/// 48 kHz stereo float, front left and right.
fn format_request() -> Result<Vec<u8>> {
  let mut info = spa::param::audio::AudioInfoRaw::new();
  info.set_format(spa::param::audio::AudioFormat::F32LE);
  info.set_rate(CLIENT_RATE);
  info.set_channels(CHANNELS as u32);
  let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
  position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
  position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
  info.set_position(position);
  let value = spa::pod::Value::Object(spa::pod::Object {
    type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
    id: spa::param::ParamType::EnumFormat.as_raw(),
    properties: info.into(),
  });
  spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
    .map(|(bytes, _)| bytes.into_inner())
    .map_err(|e| EngineError::protocol(format!("Audio format encoding: {e:?}")))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn input(name: &str, priority: i64) -> Input {
    Input {
      name: name.into(),
      description: name.into(),
      priority,
    }
  }

  #[test]
  fn the_default_input_is_the_desktops_choice_then_the_highest_ranked() {
    let mut inputs = Inputs {
      sources: vec![input("usb", 1000), input("builtin", 2000)],
      default: Some("usb".into()),
    };
    assert_eq!(default_input(&inputs), Some("usb"));
    inputs.default = Some("unplugged".into());
    assert_eq!(default_input(&inputs), Some("builtin"));
    inputs.default = None;
    assert_eq!(default_input(&inputs), Some("builtin"));
    assert_eq!(default_input(&Inputs::default()), None);
  }

  /// A 1024-frame buffer at 48 kHz, rounded up to whole hundred-nanoseconds.
  const QUANTUM: u64 = 1024;
  const QUANTUM_100NS: u64 = 213_334;

  #[test]
  fn positions_follow_the_ticks_while_they_agree_with_the_dates() {
    let mut timeline = Timeline::default();
    let start = 50_000_000;
    assert_eq!(
      timeline.place(9_000, 48_000, start).ok(),
      Some((9_000, false))
    );
    assert_eq!(
      timeline
        .place(9_000 + QUANTUM, 48_000, start + QUANTUM_100NS)
        .ok(),
      Some((9_000 + QUANTUM, false))
    );
    // A lost cycle moves both the ticks and the dates: still the same clock.
    assert_eq!(
      timeline
        .place(9_000 + 3 * QUANTUM, 48_000, start + 3 * QUANTUM_100NS)
        .ok(),
      Some((9_000 + 3 * QUANTUM, false))
    );
  }

  #[test]
  fn another_driver_carries_the_positions_on_from_the_dates() {
    let mut timeline = Timeline::default();
    let start = 50_000_000;
    timeline.place(2_000_000, 48_000, start).ok();
    // The new driver counts from far behind: the position moves on by one buffer's time.
    assert_eq!(
      timeline.place(5_000, 48_000, start + QUANTUM_100NS).ok(),
      Some((2_000_000 + QUANTUM, true))
    );
    // Then it follows the new ticks again.
    assert_eq!(
      timeline
        .place(5_000 + QUANTUM, 48_000, start + 2 * QUANTUM_100NS)
        .ok(),
      Some((2_000_000 + 2 * QUANTUM, false))
    );
    // A jump far ahead, and a driver at another rate, start new timelines too.
    let (ahead, rebased) = timeline
      .place(90_000_000, 48_000, start + 3 * QUANTUM_100NS)
      .unwrap_or_default();
    assert!(rebased && ahead == 2_000_000 + 3 * QUANTUM);
    let (resampled, rebased) = timeline
      .place(7, 44_100, start + 4 * QUANTUM_100NS)
      .unwrap_or_default();
    assert!(rebased && resampled > (2_000_000 + 3 * QUANTUM) * 44_100 / 48_000);
  }

  #[test]
  fn the_default_metadata_names_its_node() {
    assert_eq!(
      default_name(r#"{ "name": "alsa_input.usb" }"#).as_deref(),
      Some("alsa_input.usb")
    );
    assert_eq!(default_name("not json"), None);
    assert_eq!(default_name(r#"{ "other": 1 }"#), None);
  }
}
