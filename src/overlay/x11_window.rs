//! What Flinch's own windows on an X11 desktop share (the recording HUD and the notification
//! cards): cutting a painted panel to its rounded shape, since X11 without a compositor shows no
//! transparency, showing its pixels, pointer shapes, and waiting for events with a limit.

use std::os::fd::AsFd;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
  ClipOrdering, ConnectionExt as _, Cursor, Gcontext, ImageFormat, Rectangle, Window,
};
use x11rb::rust_connection::RustConnection;

/// Panel pixels at least this opaque are kept; a soft shadow is cut away.
const SHAPE_ALPHA: u8 = 200;

/// Fails where windows cannot be cut to shape.
pub(crate) fn require_shapes(connection: &RustConnection) -> Result<()> {
  connection
    .extension_information(shape::X11_EXTENSION_NAME)
    .context("Cannot ask the X display for its extensions")?
    .ok_or_else(|| anyhow!("The X display cannot shape windows (no Shape extension)"))?;
  Ok(())
}

/// Each row's runs of pixels at least `SHAPE_ALPHA` opaque, as rectangles, from BGRA rows.
fn opaque_runs(pixels: &[u8], width: usize, height: usize) -> Vec<Rectangle> {
  let mut runs = Vec::new();
  for (y, row) in pixels.chunks_exact(width * 4).take(height).enumerate() {
    let mut start = None;
    for x in 0..=width {
      let opaque = x < width && row[x * 4 + 3] >= SHAPE_ALPHA;
      match (opaque, start) {
        (true, None) => start = Some(x),
        (false, Some(from)) => {
          runs.push(Rectangle {
            x: from as i16,
            y: y as i16,
            width: (x - from) as u16,
            height: 1,
          });
          start = None;
        },
        _ => {},
      }
    }
  }
  runs
}

/// Cuts `window` to the opaque part of its `pixels` (BGRA, `size`).
pub(crate) fn cut_to_shape(
  connection: &RustConnection,
  window: Window,
  pixels: &[u8],
  size: (i32, i32),
) -> Result<()> {
  connection
    .shape_rectangles(
      shape::SO::SET,
      shape::SK::BOUNDING,
      ClipOrdering::YX_SORTED,
      window,
      0,
      0,
      &opaque_runs(pixels, size.0 as usize, size.1 as usize),
    )?
    .check()
    .context("Cannot cut the window to its shape")
}

/// Shows `pixels` (BGRA, `size`) in `window`. BGRA rows are what a 24-bit TrueColor ZPixmap
/// holds; the alpha byte is ignored.
pub(crate) fn show_pixels(
  connection: &RustConnection,
  window: Window,
  gc: Gcontext,
  depth: u8,
  pixels: &[u8],
  size: (i32, i32),
) -> Result<()> {
  connection.put_image(
    ImageFormat::Z_PIXMAP,
    window,
    gc,
    size.0 as u16,
    size.1 as u16,
    0,
    0,
    0,
    depth,
    pixels,
  )?;
  Ok(())
}

/// Black pointer shapes with a white edge from the cursor font, by glyph (`X11/cursorfont.h`).
pub(crate) fn font_cursors<const N: usize>(
  connection: &RustConnection,
  glyphs: [u16; N],
) -> Result<[Cursor; N]> {
  let font = connection.generate_id()?;
  connection.open_font(font, b"cursor")?;
  let mut cursors = [0; N];
  for (cursor, glyph) in cursors.iter_mut().zip(glyphs) {
    *cursor = connection.generate_id()?;
    connection.create_glyph_cursor(
      *cursor,
      font,
      font,
      glyph,
      glyph + 1,
      0,
      0,
      0,
      u16::MAX,
      u16::MAX,
      u16::MAX,
    )?;
  }
  connection.close_font(font)?;
  Ok(cursors)
}

/// Sends what is pending, then waits up to `timeout` for the X display. The caller drains the
/// connection's events either way: some may have been queued while waiting for a reply.
pub(crate) fn wait(connection: &RustConnection, timeout: Duration) -> Result<()> {
  connection.flush()?;
  let fd = connection.stream().as_fd();
  let mut fds = [rustix::event::PollFd::new(
    &fd,
    rustix::event::PollFlags::IN,
  )];
  let timeout = rustix::event::Timespec {
    tv_sec: timeout.as_secs() as i64,
    tv_nsec: i64::from(timeout.subsec_nanos()),
  };
  match rustix::event::poll(&mut fds, Some(&timeout)) {
    Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
    Err(error) => Err(error.into()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn opaque_runs_follow_each_row() {
    // 4x2 BGRA: row 0 opaque in columns 1..3, row 1 in 0 and 3; the shadow (alpha 100) is cut.
    let pixel = |alpha: u8| [0, 0, 0, alpha];
    let rows = [
      [pixel(0), pixel(255), pixel(255), pixel(100)],
      [pixel(255), pixel(100), pixel(0), pixel(200)],
    ];
    let pixels: Vec<u8> = rows.iter().flatten().flatten().copied().collect();
    let runs: Vec<_> = opaque_runs(&pixels, 4, 2)
      .into_iter()
      .map(|r| (r.x, r.y, r.width, r.height))
      .collect();
    assert_eq!(runs, [(1, 0, 2, 1), (0, 1, 1, 1), (3, 1, 1, 1)]);
  }
}
