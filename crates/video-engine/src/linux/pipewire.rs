//! Screen capture from a PipeWire ScreenCast stream. The app asks the desktop portal for the
//! screen and hands the worker the portal's PipeWire connection and the stream's node; this
//! source connects to it and keeps the newest frame. Frames are BGRx or BGRA in shared memory
//! (no DMA-BUF), copied into the session's desktop picture when a slot samples them.
use crate::software::{
  frames::Frames,
  latest::{Reader, Shared},
};
use crate::{
  EngineError, ErrorKind, Result,
  recorder::{Acquisition, CaptureSource, PointerShape},
};
use pipewire as pw;
use pw::spa;
use std::{
  os::fd::OwnedFd,
  sync::Arc,
  thread::JoinHandle,
  time::{Duration, Instant},
};

/// How long the compositor has to agree on a format.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(5);
/// Larger frames are refused rather than copied (8K BGRA is 127 MiB).
const MAX_FRAME_BYTES: usize = 160 * 1024 * 1024;

/// The stage PipeWire capture errors name.
const STAGE: &str = "PipeWire capture";

fn stream_error(reason: impl Into<String>) -> EngineError {
  EngineError::new(ErrorKind::DeviceLost, STAGE, reason)
}

pub(crate) struct ScreenCast {
  reader: Reader,
  quit: Option<pw::channel::Sender<()>>,
  thread: Option<JoinHandle<()>>,
}

impl ScreenCast {
  /// Connects to `node` over the portal's PipeWire connection and waits for the compositor to
  /// agree on a format, asking for `preferred` (the size the portal reported) when known.
  /// Returns the source and the stream's picture size.
  pub(crate) fn connect(
    remote: OwnedFd,
    node: u32,
    preferred: Option<(u32, u32)>,
  ) -> Result<(Self, (u32, u32))> {
    let shared = Arc::new(Shared::new(STAGE));
    let (quit, quits) = pw::channel::channel::<()>();
    let owner = shared.clone();
    let thread = std::thread::Builder::new()
      .name("PipeWire capture".into())
      .spawn(move || {
        if let Err(error) = run(remote, node, preferred, &owner, quits) {
          owner.fail(error);
        }
      })
      .map_err(|e| EngineError::io("PipeWire thread", e))?;
    let mut source = Self {
      reader: Reader::new(shared),
      quit: Some(quit),
      thread: Some(thread),
    };
    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    let size = loop {
      {
        let latest = source.reader.shared.lock();
        if let Some(error) = &latest.error {
          let error = error.clone();
          drop(latest);
          source.close();
          return Err(error);
        }
        if let Some(size) = latest.size {
          break size;
        }
      }
      if Instant::now() >= deadline {
        source.close();
        return Err(EngineError::new(
          ErrorKind::Timeout,
          "PipeWire capture",
          "The compositor agreed on no video format",
        ));
      }
      std::thread::sleep(Duration::from_millis(2));
    };
    Ok((source, size))
  }

  /// Ends the PipeWire loop and waits for its thread.
  fn close(&mut self) {
    // Our own disconnect is not the desktop ending the stream.
    self.reader.shared.lock().ended = true;
    if let Some(quit) = self.quit.take() {
      // The loop may have ended already; then there is nothing to stop.
      let _ = quit.send(());
    }
    if let Some(thread) = self.thread.take()
      && thread.join().is_err()
    {
      self
        .reader
        .shared
        .fail(stream_error("The PipeWire thread panicked"));
    }
  }
}

impl Drop for ScreenCast {
  fn drop(&mut self) {
    self.close();
  }
}

/// The PipeWire thread: a main loop that owns the connection, the stream and its callbacks.
fn run(
  remote: OwnedFd,
  node: u32,
  preferred: Option<(u32, u32)>,
  shared: &Arc<Shared>,
  quits: pw::channel::Receiver<()>,
) -> Result<()> {
  let native = |stage: &'static str| move |e: pw::Error| stream_error(format!("{stage}: {e}"));
  let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(native("main loop"))?;
  let context = pw::context::ContextBox::new(main_loop.loop_(), None).map_err(native("context"))?;
  let core = context
    .connect_fd(remote, None)
    .map_err(native("portal connection"))?;
  let stream = pw::stream::StreamBox::new(
    &core,
    "Flinch screen recording",
    pw::properties::properties! {
      *pw::keys::MEDIA_TYPE => "Video",
      *pw::keys::MEDIA_CATEGORY => "Capture",
      *pw::keys::MEDIA_ROLE => "Screen",
    },
  )
  .map_err(native("stream"))?;
  let formats = shared.clone();
  let states = shared.clone();
  let frames = shared.clone();
  let _listener = stream
    .add_local_listener_with_user_data(())
    .state_changed(move |_, _, _, state| match state {
      pw::stream::StreamState::Error(reason) => states.end(stream_error(reason)),
      pw::stream::StreamState::Unconnected => states.end(stream_error("The screen stream ended")),
      _ => {},
    })
    .param_changed(move |_, _, id, param| {
      if id != spa::param::ParamType::Format.as_raw() {
        return;
      }
      let Some(param) = param else {
        return;
      };
      let mut info = spa::param::video::VideoInfoRaw::default();
      if info.parse(param).is_err() {
        formats.fail(stream_error("Unreadable video format"));
        return;
      }
      if !matches!(
        info.format(),
        spa::param::video::VideoFormat::BGRx | spa::param::video::VideoFormat::BGRA
      ) {
        formats.fail(stream_error(format!(
          "Unsupported video format {:?}",
          info.format()
        )));
        return;
      }
      formats.lock().size = Some((info.size().width, info.size().height));
    })
    .process(move |stream, _| {
      if let Some(mut buffer) = stream.dequeue_buffer() {
        take_frame(&mut buffer, &frames);
      }
    })
    .register()
    .map_err(native("stream callbacks"))?;
  let format = pod(&format_choices(preferred))?;
  let buffers = pod(&shared_memory_buffers())?;
  let header = pod(&header_meta())?;
  let mut params = [
    spa::pod::Pod::from_bytes(&format).ok_or_else(|| stream_error("Bad format request"))?,
    spa::pod::Pod::from_bytes(&buffers).ok_or_else(|| stream_error("Bad buffer request"))?,
    spa::pod::Pod::from_bytes(&header).ok_or_else(|| stream_error("Bad metadata request"))?,
  ];
  stream
    .connect(
      spa::utils::Direction::Input,
      Some(node),
      pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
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

/// Copies a buffer's picture into the newest-frame slot. Buffers without pixels (a cursor-only
/// update, or one marked corrupted) are skipped.
fn take_frame(buffer: &mut pw::buffer::Buffer<'_>, shared: &Shared) {
  let header = buffer
    .find_meta::<spa::buffer::meta::MetaHeader>()
    .map(|header| {
      (
        header
          .flags()
          .contains(spa::buffer::meta::MetaHeaderFlags::CORRUPTED),
        header.pts(),
      )
    });
  if header.is_some_and(|(corrupted, _)| corrupted) {
    return;
  }
  let Some(data) = buffer.datas_mut().first_mut() else {
    return;
  };
  let chunk = data.chunk();
  let (offset, size, stride) = (
    chunk.offset() as usize,
    chunk.size() as usize,
    chunk.stride(),
  );
  let Ok(stride) = usize::try_from(stride) else {
    return;
  };
  if size == 0 || stride == 0 || size > MAX_FRAME_BYTES {
    return;
  }
  // xdg-desktop-portal-wlr marks its shared-memory buffers mappable but not readable, and
  // PipeWire then maps them without read access: those are mapped here read-only instead.
  let mapped;
  let memory = if data.type_() == spa::buffer::DataType::MemFd
    && !data.flags().contains(spa::buffer::DataFlags::READABLE)
  {
    let raw = data.as_raw();
    match ReadOnlyMap::new(data.fd(), raw.mapoffset, raw.maxsize) {
      Ok(map) => {
        mapped = map;
        Some(mapped.bytes())
      },
      Err(error) => {
        shared.fail(error);
        return;
      },
    }
  } else {
    data.data().map(|memory| &*memory)
  };
  let Some(bytes) = memory.and_then(|memory| memory.get(offset..offset + size)) else {
    shared.fail(stream_error("A frame lies outside its buffer"));
    return;
  };
  let mut latest = shared.lock();
  let Some((width, height)) = latest.size else {
    return;
  };
  let row = width as usize * 4;
  if stride < row || size < stride * (height as usize).saturating_sub(1) + row {
    latest.error = Some(stream_error("A frame is smaller than its format"));
    return;
  }
  latest.pixels.clear();
  latest.pixels.extend_from_slice(bytes);
  latest.stride = stride;
  latest.width = width;
  latest.height = height;
  latest.pts = header
    .map(|(_, pts)| pts)
    .filter(|pts| *pts > 0)
    .map(|pts| pts.unsigned_abs() / 100);
  latest.sequence += 1;
}

/// A buffer's file mapped read-only for one frame, unmapped when dropped.
struct ReadOnlyMap {
  address: *mut libc::c_void,
  length: usize,
  start: usize,
}

impl ReadOnlyMap {
  fn new(fd: std::os::fd::RawFd, offset: u32, size: u32) -> Result<Self> {
    let start = offset as usize;
    let length = start + size as usize;
    if fd < 0 || size == 0 {
      return Err(stream_error("A frame has no memory"));
    }
    // The mapping is shared and read-only, owned by this value and unmapped once in `drop`.
    let address = unsafe {
      libc::mmap(
        std::ptr::null_mut(),
        length,
        libc::PROT_READ,
        libc::MAP_SHARED,
        fd,
        0,
      )
    };
    if address == libc::MAP_FAILED {
      return Err(stream_error(format!(
        "Cannot map a frame: {}",
        std::io::Error::last_os_error()
      )));
    }
    Ok(Self {
      address,
      length,
      start,
    })
  }

  fn bytes(&self) -> &[u8] {
    // `length` readable bytes, mapped for as long as `self` lives.
    let all = unsafe { std::slice::from_raw_parts(self.address.cast::<u8>(), self.length) };
    all.get(self.start..).unwrap_or_default()
  }
}

impl Drop for ReadOnlyMap {
  fn drop(&mut self) {
    unsafe {
      libc::munmap(self.address, self.length);
    }
  }
}

fn pod(value: &spa::pod::Value) -> Result<Vec<u8>> {
  spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), value)
    .map(|(bytes, _)| bytes.into_inner())
    .map_err(|e| stream_error(format!("Parameter encoding: {e:?}")))
}

/// The largest picture asked for; the frame byte limit refuses anything bigger anyway.
const MAX_SIDE: u32 = 8192;

/// BGRx or BGRA at any size and rate; the compositor picks. A compositor that offers a range of
/// sizes (KWin does) settles on the default, so it is the screen's own size when the portal gave
/// one: any other default would make the compositor scale the screen to it.
fn format_choices(preferred: Option<(u32, u32)>) -> spa::pod::Value {
  use spa::param::{format::*, video::VideoFormat};
  use spa::utils::{Fraction, Rectangle};
  let (width, height) = preferred
    .map(|(width, height)| (width.clamp(1, MAX_SIDE), height.clamp(1, MAX_SIDE)))
    .unwrap_or((1920, 1080));
  spa::pod::Value::Object(spa::pod::object!(
    spa::utils::SpaTypes::ObjectParamFormat,
    spa::param::ParamType::EnumFormat,
    spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
    spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
    spa::pod::property!(
      FormatProperties::VideoFormat,
      Choice,
      Enum,
      Id,
      VideoFormat::BGRx,
      VideoFormat::BGRx,
      VideoFormat::BGRA
    ),
    spa::pod::property!(
      FormatProperties::VideoSize,
      Choice,
      Range,
      Rectangle,
      Rectangle { width, height },
      Rectangle {
        width: 1,
        height: 1
      },
      Rectangle {
        width: MAX_SIDE,
        height: MAX_SIDE
      }
    ),
    spa::pod::property!(
      FormatProperties::VideoFramerate,
      Choice,
      Range,
      Fraction,
      Fraction { num: 60, denom: 1 },
      Fraction { num: 0, denom: 1 },
      Fraction {
        num: 1000,
        denom: 1
      }
    ),
  ))
}

/// Shared memory only: the CPU conversion reads the pixels directly.
fn shared_memory_buffers() -> spa::pod::Value {
  let types =
    (1 << spa::buffer::DataType::MemPtr.as_raw()) | (1 << spa::buffer::DataType::MemFd.as_raw());
  spa::pod::Value::Object(spa::pod::Object {
    type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
    id: spa::param::ParamType::Buffers.as_raw(),
    properties: vec![spa::pod::Property::new(
      spa::sys::SPA_PARAM_BUFFERS_dataType,
      spa::pod::Value::Int(types),
    )],
  })
}

/// The buffer header, for each frame's presentation time.
fn header_meta() -> spa::pod::Value {
  spa::pod::Value::Object(spa::pod::Object {
    type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
    id: spa::param::ParamType::Meta.as_raw(),
    properties: vec![
      spa::pod::Property::new(
        spa::sys::SPA_PARAM_META_type,
        spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_Header)),
      ),
      spa::pod::Property::new(
        spa::sys::SPA_PARAM_META_size,
        spa::pod::Value::Int(std::mem::size_of::<spa::sys::spa_meta_header>() as i32),
      ),
    ],
  })
}

impl CaptureSource<Frames> for ScreenCast {
  fn start(&self) -> Result<()> {
    Ok(())
  }
  fn stop(&mut self) -> Result<()> {
    self.close();
    self.reader.invalidate();
    Ok(())
  }
  fn acquire(&mut self, gpu: &Frames) -> Result<Acquisition> {
    let running = self.thread.is_some();
    self.reader.acquire(gpu, running)
  }
  fn valid(&self) -> bool {
    self.reader.valid()
  }
  fn pointer(&self) -> &PointerShape {
    self.reader.pointer()
  }
  fn pointer_mut(&mut self) -> &mut PointerShape {
    self.reader.pointer_mut()
  }
  fn synthetic_index(&mut self, _: u64) {}
  fn take_presents(&mut self) -> u32 {
    self.reader.take_presents()
  }
  fn take_pointer_failures(&mut self) -> Vec<EngineError> {
    Vec::new()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use spa::pod::{ChoiceValue, Value};
  use spa::utils::{Choice, ChoiceEnum};

  /// The default of the format's size range.
  fn default_size(value: Value) -> Option<(u32, u32)> {
    let Value::Object(object) = value else {
      return None;
    };
    let key = spa::param::format::FormatProperties::VideoSize.as_raw();
    match object.properties.into_iter().find(|p| p.key == key)?.value {
      Value::Choice(ChoiceValue::Rectangle(Choice(_, ChoiceEnum::Range { default, .. }))) => {
        Some((default.width, default.height))
      },
      _ => None,
    }
  }

  #[test]
  fn the_screen_size_is_the_default_size() {
    assert_eq!(
      default_size(format_choices(Some((2560, 1440)))),
      Some((2560, 1440))
    );
    assert_eq!(default_size(format_choices(None)), Some((1920, 1080)));
    assert_eq!(
      default_size(format_choices(Some((20000, 0)))),
      Some((MAX_SIDE, 1))
    );
    assert!(pod(&format_choices(Some((2560, 1440)))).is_ok());
  }
}
