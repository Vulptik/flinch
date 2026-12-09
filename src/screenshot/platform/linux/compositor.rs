//! Whole-desktop screenshots straight from the compositor, without the Screenshot portal, on
//! wlroots desktops: each output is copied into shared memory through `ext-image-copy-capture`
//! (Sway 1.11+, newer wlroots) or `wlr-screencopy` (older wlroots) and placed where it sits on
//! the desktop. GNOME and KDE offer neither, so they keep the portal or KWin's own interface. A
//! rotated output, or several outputs without names to place them by, leaves the capture to the
//! portal.

use super::super::stitch::{Desktop, Shot, place, stitch};
use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wayland_client::{
  Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
  globals::{GlobalList, GlobalListContents, registry_queue_init},
  protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::{
  image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
  },
  image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
    ext_image_copy_capture_session_v1,
  },
};
use wayland_protocols_wlr::screencopy::v1::client::{
  zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};

/// A compositor that has not answered by then is not going to.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Whether this compositor lets Flinch copy its outputs, so the portal is not needed.
pub(super) fn available() -> bool {
  Connection::connect_to_env()
    .ok()
    .and_then(|connection| registry_queue_init::<State>(&connection).ok())
    .is_some_and(|(globals, _)| route(&globals).is_some())
}

/// Set once the session turns out to have no copy protocol (GNOME), so later captures skip asking.
static NO_ROUTE: AtomicBool = AtomicBool::new(false);

/// The desktop, or `None` when the compositor offers no copy protocol or a rotated output needs
/// the portal.
pub(super) fn capture() -> Result<Option<Desktop>> {
  if NO_ROUTE.load(Ordering::Relaxed) {
    return Ok(None);
  }
  let Ok(connection) = Connection::connect_to_env() else {
    NO_ROUTE.store(true, Ordering::Relaxed);
    return Ok(None);
  };
  let (globals, mut queue) =
    registry_queue_init::<State>(&connection).context("Cannot read the Wayland globals")?;
  let Some(route) = route(&globals) else {
    NO_ROUTE.store(true, Ordering::Relaxed);
    return Ok(None);
  };
  let handle = queue.handle();
  let shm: wl_shm::WlShm = globals
    .bind(&handle, 1..=1, ())
    .context("The compositor offers no shared memory")?;
  let mut state = State::default();
  let outputs: Vec<wl_output::WlOutput> = globals
    .contents()
    .clone_list()
    .into_iter()
    .filter(|global| global.interface == "wl_output")
    .enumerate()
    .map(|(index, global)| {
      state.outputs.push(OutputInfo::default());
      globals
        .registry()
        .bind(global.name, global.version.min(4), &handle, index)
    })
    .collect();
  queue
    .roundtrip(&mut state)
    .context("Cannot read the Wayland outputs")?;
  if let Some(index) = state.outputs.iter().position(|output| output.rotated) {
    tracing::debug!(index, "A rotated output is captured through the portal");
    return Ok(None);
  }
  let copier = match route {
    Route::ImageCopy => Copier::ImageCopy(
      globals
        .bind(&handle, 1..=1, ())
        .context("Image capture sources vanished")?,
      globals
        .bind(&handle, 1..=1, ())
        .context("Image copy capture vanished")?,
    ),
    Route::Screencopy => Copier::Screencopy(
      globals
        .bind(&handle, 1..=3, ())
        .context("Screencopy vanished")?,
    ),
  };
  let mut shots = Vec::with_capacity(outputs.len());
  let mut copied = Ok(());
  for (index, output) in outputs.iter().enumerate() {
    let shot = match &copier {
      Copier::ImageCopy(sources, manager) => image_copy(
        &connection,
        &mut queue,
        &mut state,
        &shm,
        sources,
        manager,
        output,
      ),
      Copier::Screencopy(manager) => {
        screencopy(&connection, &mut queue, &mut state, &shm, manager, output)
      },
    };
    match shot {
      Ok(shot) => {
        let name = state.outputs.get(index).and_then(|info| info.name.clone());
        shots.push((name, shot));
      },
      Err(error) => {
        copied = Err(error);
        break;
      },
    }
  }
  match &copier {
    Copier::ImageCopy(sources, manager) => {
      manager.destroy();
      sources.destroy();
    },
    Copier::Screencopy(manager) => manager.destroy(),
  }
  copied?;
  let placed = place(shots)?;
  Ok(Some(stitch(placed)))
}

/// The bound copy protocol.
enum Copier {
  ImageCopy(
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
  ),
  Screencopy(zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1),
}

enum Route {
  ImageCopy,
  Screencopy,
}

/// The newer protocol first; both copy an output into memory the app provides.
fn route(globals: &GlobalList) -> Option<Route> {
  let offered = |interface: &str| {
    globals
      .contents()
      .with_list(|list| list.iter().any(|global| global.interface == interface))
  };
  if offered("ext_image_copy_capture_manager_v1")
    && offered("ext_output_image_capture_source_manager_v1")
  {
    Some(Route::ImageCopy)
  } else if offered("zwlr_screencopy_manager_v1") {
    Some(Route::Screencopy)
  } else {
    None
  }
}

#[derive(Clone, Default)]
struct OutputInfo {
  name: Option<String>,
  rotated: bool,
}

/// What the compositor has said about the copy in progress.
#[derive(Default)]
struct State {
  outputs: Vec<OutputInfo>,
  /// The copy's buffer size, offered formats and, for screencopy, its stride.
  size: Option<(u32, u32)>,
  formats: Vec<wl_shm::Format>,
  stride: Option<u32>,
  described: bool,
  y_inverted: bool,
  transformed: bool,
  ready: bool,
  failed: Option<String>,
}

impl State {
  fn reset(&mut self) {
    let outputs = std::mem::take(&mut self.outputs);
    *self = Self {
      outputs,
      ..Self::default()
    };
  }
}

fn image_copy(
  connection: &Connection,
  queue: &mut EventQueue<State>,
  state: &mut State,
  shm: &wl_shm::WlShm,
  sources: &ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
  manager: &ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
  output: &wl_output::WlOutput,
) -> Result<Shot> {
  use ext_image_copy_capture_manager_v1::Options;
  state.reset();
  let handle = queue.handle();
  let source = sources.create_source(output, &handle, ());
  let session = manager.create_session(&source, Options::empty(), &handle, ());
  let shot = (|| {
    dispatch_until(connection, queue, state, |state| {
      state.described || state.failed.is_some()
    })?;
    if let Some(reason) = state.failed.take() {
      bail!("The compositor refused the copy: {reason}");
    }
    let (width, height) = state.size.context("The compositor named no buffer size")?;
    let format = preferred(&state.formats).context("No shared memory format Flinch reads")?;
    let stride = width.checked_mul(4).context("Output too wide")?;
    let (buffer, memory) = crate::wayland_shm::shm_buffer(
      shm,
      &handle,
      "flinch-screenshot",
      format,
      (width, height, stride),
      (),
    )?;
    let frame = session.create_frame(&handle, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, width as i32, height as i32);
    frame.capture();
    let done = dispatch_until(connection, queue, state, |state| {
      state.ready || state.failed.is_some()
    });
    frame.destroy();
    buffer.destroy();
    done?;
    if let Some(reason) = state.failed.take() {
      bail!("The copy failed: {reason}");
    }
    if state.transformed {
      bail!("The copy came back transformed");
    }
    read(&memory, format, width, height, stride, false)
  })();
  session.destroy();
  source.destroy();
  shot
}

fn screencopy(
  connection: &Connection,
  queue: &mut EventQueue<State>,
  state: &mut State,
  shm: &wl_shm::WlShm,
  manager: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
  output: &wl_output::WlOutput,
) -> Result<Shot> {
  state.reset();
  let handle = queue.handle();
  let frame = manager.capture_output(0, output, &handle, ());
  let shot = (|| {
    // Version 3 ends the buffer description with `buffer_done`; earlier ones send one `buffer`.
    let version = manager.version();
    dispatch_until(connection, queue, state, |state| {
      state.failed.is_some()
        || if version >= 3 {
          state.described
        } else {
          state.size.is_some()
        }
    })?;
    if let Some(reason) = state.failed.take() {
      bail!("The compositor refused the copy: {reason}");
    }
    let (width, height) = state.size.context("The compositor named no buffer size")?;
    let format = preferred(&state.formats).context("No shared memory format Flinch reads")?;
    let stride = state.stride.context("The compositor named no stride")?;
    let (buffer, memory) = crate::wayland_shm::shm_buffer(
      shm,
      &handle,
      "flinch-screenshot",
      format,
      (width, height, stride),
      (),
    )?;
    frame.copy(&buffer);
    let done = dispatch_until(connection, queue, state, |state| {
      state.ready || state.failed.is_some()
    });
    buffer.destroy();
    done?;
    if let Some(reason) = state.failed.take() {
      bail!("The copy failed: {reason}");
    }
    read(&memory, format, width, height, stride, state.y_inverted)
  })();
  frame.destroy();
  shot
}

/// 32-bit formats with the colour bytes in a known order; alpha, if any, is ignored.
fn preferred(formats: &[wl_shm::Format]) -> Option<wl_shm::Format> {
  use wl_shm::Format;
  [
    Format::Xbgr8888,
    Format::Abgr8888,
    Format::Xrgb8888,
    Format::Argb8888,
  ]
  .into_iter()
  .find(|wanted| formats.contains(wanted))
}

/// The copied pixels as upright RGBA.
pub(super) fn read(
  memory: &[u8],
  format: wl_shm::Format,
  width: u32,
  height: u32,
  stride: u32,
  y_inverted: bool,
) -> Result<Shot> {
  let (width_px, height_px, stride) = (width as usize, height as usize, stride as usize);
  if stride < width_px * 4 || memory.len() < stride * height_px {
    bail!("The copied buffer is smaller than its size");
  }
  // Little-endian: `xbgr8888` is R, G, B, X in memory and `xrgb8888` is B, G, R, X.
  let swap = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
  let mut rgba = Vec::with_capacity(width_px * height_px * 4);
  for row in 0..height_px {
    let source = if y_inverted { height_px - 1 - row } else { row };
    let line = &memory[source * stride..source * stride + width_px * 4];
    for pixel in line.as_chunks::<4>().0 {
      if swap {
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
      } else {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
      }
    }
  }
  Ok(Shot {
    width,
    height,
    rgba,
  })
}

/// Dispatches until `done`, waiting on the connection at most `TIMEOUT` in all.
fn dispatch_until(
  connection: &Connection,
  queue: &mut EventQueue<State>,
  state: &mut State,
  done: impl Fn(&State) -> bool,
) -> Result<()> {
  let deadline = Instant::now() + TIMEOUT;
  loop {
    queue
      .dispatch_pending(state)
      .context("Cannot read the compositor's answer")?;
    if done(state) {
      return Ok(());
    }
    connection.flush().context("Cannot reach the compositor")?;
    let Some(guard) = queue.prepare_read() else {
      continue;
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
      bail!("The compositor did not answer");
    }
    let fd = guard.connection_fd();
    let mut fds = [rustix::event::PollFd::new(
      &fd,
      rustix::event::PollFlags::IN,
    )];
    let timeout = rustix::event::Timespec {
      tv_sec: remaining.as_secs() as i64,
      tv_nsec: i64::from(remaining.subsec_nanos()),
    };
    if rustix::event::poll(&mut fds, Some(&timeout)).context("Cannot wait for the compositor")? > 0
    {
      guard.read().context("Cannot read from the compositor")?;
    }
  }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
  fn event(
    _: &mut Self,
    _: &wl_registry::WlRegistry,
    _: wl_registry::Event,
    _: &GlobalListContents,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
  fn event(
    state: &mut Self,
    _: &wl_output::WlOutput,
    event: wl_output::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    let Some(output) = state.outputs.get_mut(*index) else {
      return;
    };
    match event {
      wl_output::Event::Name { name } => output.name = Some(name),
      wl_output::Event::Geometry {
        transform: WEnum::Value(transform),
        ..
      } => output.rotated = !matches!(transform, wl_output::Transform::Normal),
      _ => {},
    }
  }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()> for State {
  fn event(
    state: &mut Self,
    _: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    event: ext_image_copy_capture_session_v1::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use ext_image_copy_capture_session_v1::Event;
    match event {
      Event::BufferSize { width, height } => state.size = Some((width, height)),
      Event::ShmFormat {
        format: WEnum::Value(format),
      } => state.formats.push(format),
      Event::Done => state.described = true,
      Event::Stopped => state.failed = Some("the capture session stopped".into()),
      _ => {},
    }
  }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ()> for State {
  fn event(
    state: &mut Self,
    _: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
    event: ext_image_copy_capture_frame_v1::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use ext_image_copy_capture_frame_v1::Event;
    match event {
      Event::Transform { transform } => {
        state.transformed = !matches!(transform, WEnum::Value(wl_output::Transform::Normal));
      },
      Event::Ready => state.ready = true,
      Event::Failed { reason } => state.failed = Some(format!("{reason:?}")),
      _ => {},
    }
  }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for State {
  fn event(
    state: &mut Self,
    _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    event: zwlr_screencopy_frame_v1::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    use zwlr_screencopy_frame_v1::{Event, Flags};
    match event {
      Event::Buffer {
        format: WEnum::Value(format),
        width,
        height,
        stride,
      } => {
        state.size = Some((width, height));
        state.stride = Some(stride);
        state.formats.push(format);
      },
      Event::BufferDone => state.described = true,
      Event::Flags {
        flags: WEnum::Value(flags),
      } => state.y_inverted = flags.contains(Flags::YInvert),
      Event::Ready { .. } => state.ready = true,
      Event::Failed => state.failed = Some("the copy failed".into()),
      _ => {},
    }
  }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ext_image_capture_source_v1::ExtImageCaptureSourceV1);
delegate_noop!(State: ignore ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ignore ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn copies_become_upright_rgba_in_either_byte_order() {
    // Two rows of one pixel with a 2-pixel stride; screencopy may hand them over bottom up.
    let memory = [1, 2, 3, 9, 0, 0, 0, 0, 4, 5, 6, 9, 0, 0, 0, 0];
    let shot = read(&memory, wl_shm::Format::Xbgr8888, 1, 2, 8, false).unwrap();
    assert_eq!(shot.rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
    let shot = read(&memory, wl_shm::Format::Xrgb8888, 1, 2, 8, true).unwrap();
    assert_eq!(shot.rgba, [6, 5, 4, 255, 3, 2, 1, 255]);
    assert!(read(&memory[..8], wl_shm::Format::Xrgb8888, 1, 2, 8, false).is_err());
  }

  #[test]
  fn formats_with_a_known_byte_order_are_preferred() {
    use wl_shm::Format;
    assert_eq!(
      preferred(&[Format::Rgb565, Format::Argb8888, Format::Xbgr8888]),
      Some(Format::Xbgr8888)
    );
    assert_eq!(preferred(&[Format::Rgb565]), None);
  }

  #[test]
  #[ignore = "copies the running Wayland desktop: run inside a KDE or wlroots session"]
  fn copies_the_running_desktop() {
    assert!(available());
    let (x, y, width, height, rgba) = capture().unwrap().unwrap();
    assert!(
      rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[..3] != [0, 0, 0])
    );
    let path = std::env::temp_dir().join("flinch-compositor.png");
    image::RgbaImage::from_raw(width, height, rgba)
      .unwrap()
      .save(&path)
      .unwrap();
    println!("{x},{y} {width}x{height} -> {}", path.display());
  }
}
