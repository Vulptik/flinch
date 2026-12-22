//! The Linux worker process: the shared request loop serving sessions from the screen stream its
//! host handed over, the X11 screen, or the synthetic source.
use super::session::{Opening, Portal, PreparedSession, Source};
use super::supervisor::INHERITED_FD;
use super::x11::Area;
use crate::{EngineError, ErrorKind, Result};
use std::os::fd::{FromRawFd, OwnedFd};

/// Followed by the stream's PipeWire node; the connection is file descriptor 3.
pub const PIPEWIRE_NODE_ARGUMENT: &str = "--pipewire-node";
/// Followed by the size the portal reported for the stream, `WIDTHxHEIGHT`; optional.
pub const PIPEWIRE_SIZE_ARGUMENT: &str = "--pipewire-size";
/// Records the synthetic source instead of a screen stream.
pub const SYNTHETIC_ARGUMENT: &str = "--synthetic";
/// Followed by the monitor's rectangle on the X screen, `x,y,WIDTHxHEIGHT`: records it from the
/// X display the worker inherited (`DISPLAY`), in an X11 session.
pub const X11_SCREEN_ARGUMENT: &str = "--x11-screen";

/// Runs a worker with the arguments after the app's worker switch.
pub fn worker(arguments: &[String]) -> Result<()> {
  let mut source = Some(source(arguments)?);
  crate::worker::serve::<super::media::Software, ()>(
    None,
    || Ok(()),
    move |spec, interrupts, watchdog| {
      // One screen stream serves one recording; the host launches a worker per recording.
      let source = source.take().ok_or_else(|| {
        EngineError::new(
          ErrorKind::InvalidState,
          "prepare",
          "This worker's screen stream was already used",
        )
      })?;
      PreparedSession::prepare(spec, source, interrupts, watchdog)
    },
  )
}

fn source(arguments: &[String]) -> Result<Source> {
  match arguments {
    [flag] if flag == SYNTHETIC_ARGUMENT => Ok(Source::Synthetic),
    [flag, area] if flag == X11_SCREEN_ARGUMENT => Area::parse(area)
      .map(|area| Source::Stream(Opening::X11(area)))
      .ok_or_else(|| EngineError::protocol("Invalid X11 monitor area")),
    [flag, node] if flag == PIPEWIRE_NODE_ARGUMENT => stream(node, None),
    [flag, node, size_flag, size]
      if flag == PIPEWIRE_NODE_ARGUMENT && size_flag == PIPEWIRE_SIZE_ARGUMENT =>
    {
      stream(node, Some(parse_size(size)?))
    },
    _ => Err(EngineError::protocol(
      "The Linux worker needs a screen stream or the synthetic source",
    )),
  }
}

fn stream(node: &str, size: Option<(u32, u32)>) -> Result<Source> {
  let node = node
    .parse()
    .map_err(|_| EngineError::protocol("Invalid PipeWire node"))?;
  Ok(Source::Stream(Opening::Portal(Portal {
    remote: inherited()?,
    node,
    size,
  })))
}

/// `WIDTHxHEIGHT`, both above zero.
fn parse_size(text: &str) -> Result<(u32, u32)> {
  text
    .split_once('x')
    .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
    .filter(|&(width, height): &(u32, u32)| width > 0 && height > 0)
    .ok_or_else(|| EngineError::protocol("Invalid PipeWire stream size"))
}

/// Takes ownership of the inherited connection after checking it is an open socket.
fn inherited() -> Result<OwnedFd> {
  // SAFETY: fstat writes into a zeroed stat that is not retained.
  let mut status: libc::stat = unsafe { std::mem::zeroed() };
  // SAFETY: fstat only reads the descriptor table entry.
  if unsafe { libc::fstat(INHERITED_FD, &mut status) } != 0
    || status.st_mode & libc::S_IFMT != libc::S_IFSOCK
  {
    return Err(EngineError::new(
      ErrorKind::Capability,
      "PipeWire connection",
      "The worker was not given the screen stream's connection",
    ));
  }
  // SAFETY: descriptor 3 is open, a socket, and owned by nothing else in this process: the host
  // placed it there for the worker alone.
  Ok(unsafe { OwnedFd::from_raw_fd(INHERITED_FD) })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn worker_arguments_name_one_source() {
    assert!(matches!(
      source(&[SYNTHETIC_ARGUMENT.into()]),
      Ok(Source::Synthetic)
    ));
    assert!(matches!(
      source(&[X11_SCREEN_ARGUMENT.into(), "0,0,1366x768".into()]),
      Ok(Source::Stream(Opening::X11(Area {
        x: 0,
        y: 0,
        width: 1366,
        height: 768
      })))
    ));
    for arguments in [
      vec![],
      vec![X11_SCREEN_ARGUMENT.to_owned()],
      vec![X11_SCREEN_ARGUMENT.to_owned(), "1366x768".to_owned()],
      vec![PIPEWIRE_NODE_ARGUMENT.to_owned()],
      vec![PIPEWIRE_NODE_ARGUMENT.to_owned(), "node".to_owned()],
      vec!["--other".to_owned()],
      vec![
        PIPEWIRE_NODE_ARGUMENT.to_owned(),
        "63".to_owned(),
        PIPEWIRE_SIZE_ARGUMENT.to_owned(),
      ],
      vec![
        PIPEWIRE_NODE_ARGUMENT.to_owned(),
        "63".to_owned(),
        PIPEWIRE_SIZE_ARGUMENT.to_owned(),
        "2560".to_owned(),
      ],
      vec![
        PIPEWIRE_NODE_ARGUMENT.to_owned(),
        "63".to_owned(),
        "--other".to_owned(),
        "2560x1440".to_owned(),
      ],
    ] {
      assert!(source(&arguments).is_err(), "{arguments:?}");
    }
  }

  #[test]
  fn the_stream_size_is_width_by_height() {
    assert_eq!(parse_size("2560x1440").ok(), Some((2560, 1440)));
    for text in [
      "2560",
      "2560x",
      "x1440",
      "0x1440",
      "2560x0",
      "-1x5",
      "2560x1440x2",
      "",
    ] {
      assert!(parse_size(text).is_err(), "{text}");
    }
  }
}
