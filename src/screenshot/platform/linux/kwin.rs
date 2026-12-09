//! Whole-desktop screenshots from KDE Plasma's KWin, which offers no copy protocol to Wayland
//! clients: its `org.kde.KWin.ScreenShot2` D-Bus interface copies each screen into a pipe.
//! KWin answers only executables a desktop entry runs and lists the interface for
//! (`X-KDE-DBUS-Restricted-Interfaces`, in Flinch's packaged and self-written entries); Flatpak
//! cannot reach it and keeps the portal. KWin copies only while it composites with OpenGL, so a
//! machine without a GPU (software compositing) has no KDE screenshots at all, portal included.

use super::super::stitch::{Desktop, Shot, place, stitch};
use super::compositor::read;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wayland_client::protocol::wl_shm;
use zbus::{Fd, OwnedVariant, Variant};

const SERVICE: &str = "org.kde.KWin.ScreenShot2";
const PATH: &str = "/org/kde/KWin/ScreenShot2";
/// A screen that has not arrived by then is not going to.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Set once KWin turns out not to be there (another desktop, or a sandbox that cannot reach it),
/// so later captures go straight to the portal.
static ABSENT: AtomicBool = AtomicBool::new(false);

/// Why KWin took no screenshot.
#[derive(Debug, PartialEq)]
enum Unavailable {
  /// Not running, or out of reach: it will not appear while Flinch runs.
  Absent,
  /// Running but refusing this executable. That can pass, such as while KDE rebuilds its app
  /// database, so the next capture asks again.
  Refused,
}

/// The desktop, or `None` when KWin is not running or does not let Flinch take screenshots.
pub(super) fn capture() -> Result<Option<Desktop>> {
  if ABSENT.load(Ordering::Relaxed) {
    return Ok(None);
  }
  let monitors = crate::monitors::named_monitors().map_err(|error| anyhow!(error))?;
  let names: Vec<String> = monitors.into_iter().filter_map(|(name, _)| name).collect();
  if names.is_empty() {
    return Ok(None);
  }
  match super::on_own_runtime("flinch-kwin-screenshot", move || screens(names))? {
    Ok(shots) => Ok(Some(stitch(place(shots)?))),
    Err(Unavailable::Absent) => {
      ABSENT.store(true, Ordering::Relaxed);
      Ok(None)
    },
    Err(Unavailable::Refused) => Ok(None),
  }
}

/// Every screen, or why KWin took none.
async fn screens(names: Vec<String>) -> Result<Result<Vec<(Option<String>, Shot)>, Unavailable>> {
  let connection = zbus::Connection::session()
    .await
    .context("Cannot reach the session bus")?;
  let mut shots = Vec::with_capacity(names.len());
  for name in names {
    let (reader, writer) =
      rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).context("Cannot open a pipe")?;
    let options: HashMap<&str, Variant<'_>> = HashMap::from([
      ("native-resolution", Variant::from(true)),
      ("include-cursor", Variant::from(false)),
    ]);
    let reply = connection
      .call_method(
        Some(SERVICE),
        PATH,
        Some(SERVICE),
        "CaptureScreen",
        &(name.as_str(), options, Fd::from(writer.as_fd())),
      )
      .await;
    // KWin writes through its own copy; this end must close for the read to end.
    drop(writer);
    let reply = match reply {
      Ok(reply) => reply,
      Err(error) => match unavailable(&error) {
        Some(why) => {
          tracing::debug!(%error, ?why, "KWin screenshots are not available to Flinch");
          return Ok(Err(why));
        },
        None => return Err(anyhow::Error::new(error).context("KWin did not copy a screen")),
      },
    };
    let results: HashMap<String, OwnedVariant> = reply
      .body()
      .deserialize()
      .context("Cannot read KWin's answer")?;
    let shot = screen(results, reader).with_context(|| format!("Screen {name}"))?;
    shots.push((Some(name), shot));
  }
  Ok(Ok(shots))
}

/// Why `error` means KWin takes no screenshot, or `None` for a failure worth reporting. zbus
/// reports the bus's own errors as `FDO` and KWin's as `MethodError`.
fn unavailable(error: &zbus::Error) -> Option<Unavailable> {
  use zbus::fdo::Error as Fdo;
  match error {
    zbus::Error::MethodError(name, ..) => match name.as_str() {
      "org.kde.KWin.ScreenShot2.Error.NoAuthorized" => Some(Unavailable::Refused),
      "org.freedesktop.DBus.Error.ServiceUnknown"
      | "org.freedesktop.DBus.Error.NameHasNoOwner"
      | "org.freedesktop.DBus.Error.UnknownMethod"
      | "org.freedesktop.DBus.Error.UnknownObject"
      | "org.freedesktop.DBus.Error.UnknownInterface"
      | "org.freedesktop.DBus.Error.AccessDenied" => Some(Unavailable::Absent),
      _ => None,
    },
    zbus::Error::FDO(error) => matches!(
      **error,
      Fdo::ServiceUnknown(_)
        | Fdo::NameHasNoOwner(_)
        | Fdo::UnknownMethod(_)
        | Fdo::UnknownObject(_)
        | Fdo::UnknownInterface(_)
        | Fdo::AccessDenied(_)
    )
    .then_some(Unavailable::Absent),
    _ => None,
  }
}

/// One screen's pixels from KWin's description of them and the pipe they arrive through.
fn screen(mut results: HashMap<String, OwnedVariant>, pipe: OwnedFd) -> Result<Shot> {
  let mut take = |key: &str| -> Result<OwnedVariant> {
    results
      .remove(key)
      .with_context(|| format!("KWin's answer has no {key}"))
  };
  let kind = String::try_from(take("type")?)?;
  if kind != "raw" {
    bail!("KWin sent a {kind} image");
  }
  let width = u32::try_from(take("width")?)?;
  let height = u32::try_from(take("height")?)?;
  let stride = u32::try_from(take("stride")?)?;
  let format = format(u32::try_from(take("format")?)?)?;
  let memory = read_pipe(pipe, stride as usize * height as usize)?;
  read(&memory, format, width, height, stride, false)
}

/// The byte order of KWin's `QImage::Format`, as the matching shared-memory format.
fn format(qimage: u32) -> Result<wl_shm::Format> {
  Ok(match qimage {
    // RGB32, ARGB32, ARGB32_Premultiplied: B, G, R, A in memory.
    4..=6 => wl_shm::Format::Argb8888,
    // RGBX8888, RGBA8888, RGBA8888_Premultiplied: R, G, B, A in memory.
    16..=18 => wl_shm::Format::Abgr8888,
    other => bail!("KWin sent pixels in QImage format {other}"),
  })
}

/// Reads the pipe until KWin closes it or `size` bytes have come, for at most `TIMEOUT`.
fn read_pipe(pipe: OwnedFd, size: usize) -> Result<Vec<u8>> {
  let deadline = Instant::now() + TIMEOUT;
  let mut memory = vec![0u8; size];
  let mut filled = 0;
  while filled < size {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
      bail!("KWin did not send the screen in time");
    }
    let mut fds = [rustix::event::PollFd::new(
      &pipe,
      rustix::event::PollFlags::IN,
    )];
    let timeout = rustix::event::Timespec {
      tv_sec: remaining.as_secs() as i64,
      tv_nsec: i64::from(remaining.subsec_nanos()),
    };
    if rustix::event::poll(&mut fds, Some(&timeout)).context("Cannot wait for KWin")? == 0 {
      continue;
    }
    match rustix::io::read(&pipe, &mut memory[filled..]) {
      Ok(0) => bail!("KWin sent {filled} of {size} bytes"),
      Ok(count) => filled += count,
      Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {},
      Err(error) => return Err(anyhow::Error::new(error).context("Cannot read KWin's pipe")),
    }
  }
  Ok(memory)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn qimage_formats_map_to_their_byte_order() {
    assert_eq!(format(4).ok(), Some(wl_shm::Format::Argb8888));
    assert_eq!(format(6).ok(), Some(wl_shm::Format::Argb8888));
    assert_eq!(format(17).ok(), Some(wl_shm::Format::Abgr8888));
    assert!(format(13).is_err());
  }

  #[test]
  fn a_missing_kwin_is_quiet_and_other_failures_are_not() {
    use zbus::fdo::Error as Fdo;
    let bus = |error: Fdo| zbus::Error::FDO(Box::new(error));
    let absent = Some(Unavailable::Absent);
    assert_eq!(
      unavailable(&bus(Fdo::ServiceUnknown("no KWin".into()))),
      absent
    );
    assert_eq!(
      unavailable(&bus(Fdo::AccessDenied("sandboxed".into()))),
      absent
    );
    assert_eq!(unavailable(&bus(Fdo::Failed("broken".into()))), None);
    assert_eq!(unavailable(&zbus::Error::InvalidReply), None);
  }

  #[test]
  fn a_pipe_is_read_to_the_expected_size() {
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    rustix::io::write(&writer, &[1, 2, 3, 4, 5]).unwrap();
    drop(writer);
    assert_eq!(read_pipe(reader, 5).unwrap(), [1, 2, 3, 4, 5]);
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    rustix::io::write(&writer, &[1, 2]).unwrap();
    drop(writer);
    assert!(read_pipe(reader, 5).is_err());
  }

  /// Saves KWin's desktop to `flinch-kwin.png` in the temp folder; KWin must allow the test
  /// executable (a desktop entry whose `Exec` is its path, listing the interface).
  #[test]
  #[ignore = "asks the running KWin for a screenshot: run inside a Plasma session"]
  fn copies_the_kwin_desktop() {
    let (x, y, width, height, rgba) = capture().unwrap().unwrap();
    assert!(
      rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[..3] != [0, 0, 0])
    );
    let path = std::env::temp_dir().join("flinch-kwin.png");
    image::RgbaImage::from_raw(width, height, rgba)
      .unwrap()
      .save(&path)
      .unwrap();
    println!("{x},{y} {width}x{height} -> {}", path.display());
  }
}
