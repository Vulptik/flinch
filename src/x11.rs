//! The X11 session, for desktops that run no Wayland compositor (Trinity, Xfce, MATE, Openbox and
//! other X11-only desktops): the whole screen read from the root window, the monitor layout from
//! RandR and the pointer position. X11 lets any client read the screen, so no portal or permission
//! is involved. A Wayland session's Xwayland server is never used: its root window shows only X11
//! windows, so Wayland sessions keep their own routes.

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Screen};
use x11rb::rust_connection::RustConnection;

/// RandR 1.5 lists monitors (`GetMonitors`), which also covers one output split into several.
const RANDR_MONITORS: (u32, u32) = (1, 5);

/// Whether Flinch runs in an X11 session: an X display and no Wayland compositor.
pub(crate) fn session() -> bool {
  session_from(
    std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
    std::env::var_os("WAYLAND_DISPLAY").is_some(),
    std::env::var_os("DISPLAY").is_some(),
  )
}

/// Whether recordings read the X screen itself. The sandbox keeps to the portal.
pub(crate) fn recorded_directly() -> bool {
  session() && !crate::app::desktop_entry::sandboxed()
}

fn session_from(session_type: Option<&str>, wayland_display: bool, display: bool) -> bool {
  display && !wayland_display && session_type != Some("wayland")
}

fn connect() -> Result<(RustConnection, usize), String> {
  x11rb::connect(None).map_err(|error| format!("Cannot connect to the X display: {error}"))
}

fn screen(connection: &RustConnection, number: usize) -> Result<&Screen, String> {
  connection
    .setup()
    .roots
    .get(number)
    .ok_or_else(|| format!("The X display has no screen {number}"))
}

/// The whole X screen (every monitor), upright, in RGBA, with its width and height.
pub(crate) fn capture_screen() -> Result<(u32, u32, Vec<u8>), String> {
  let (connection, number) = connect()?;
  let screen = screen(&connection, number)?;
  let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
  let reply = connection
    .get_image(
      ImageFormat::Z_PIXMAP,
      screen.root,
      0,
      0,
      width,
      height,
      u32::MAX,
    )
    .map_err(|error| format!("Cannot ask the X display for the screen: {error}"))?
    .reply()
    .map_err(|error| format!("The X display did not return the screen: {error}"))?;
  let setup = connection.setup();
  let format = setup
    .pixmap_formats
    .iter()
    .find(|format| format.depth == reply.depth)
    .ok_or_else(|| {
      format!(
        "The X display has no pixel format for depth {}",
        reply.depth
      )
    })?;
  let visual = screen
    .allowed_depths
    .iter()
    .flat_map(|depth| &depth.visuals)
    .find(|visual| visual.visual_id == reply.visual)
    .ok_or_else(|| format!("The X display's root visual {} is not listed", reply.visual))?;
  let layout = PixelLayout {
    bits_per_pixel: format.bits_per_pixel,
    scanline_pad: format.scanline_pad,
    msb_first: setup.image_byte_order == ImageOrder::MSB_FIRST,
    masks: [visual.red_mask, visual.green_mask, visual.blue_mask],
  };
  let rgba = to_rgba(&reply.data, u32::from(width), u32::from(height), &layout)?;
  Ok((u32::from(width), u32::from(height), rgba))
}

/// How the X server lays out the pixels of a `ZPixmap` image.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PixelLayout {
  pub(crate) bits_per_pixel: u8,
  /// Every row starts on a multiple of this many bits.
  pub(crate) scanline_pad: u8,
  pub(crate) msb_first: bool,
  /// Red, green and blue masks of the visual.
  pub(crate) masks: [u32; 3],
}

/// A `ZPixmap` image as RGBA. The usual 32-bit little-endian BGRX layout is copied directly;
/// other true-colour layouts (16 and 24 bits, big-endian servers) go through the visual's masks.
pub(crate) fn to_rgba(
  data: &[u8],
  width: u32,
  height: u32,
  layout: &PixelLayout,
) -> Result<Vec<u8>, String> {
  let bits = usize::from(layout.bits_per_pixel);
  if !matches!(bits, 16 | 24 | 32) {
    return Err(format!("{bits}-bit X pixels are not supported"));
  }
  if layout.masks.contains(&0) {
    return Err("The X display's visual is not true colour".to_owned());
  }
  let pad = usize::from(layout.scanline_pad.max(8));
  let (width, height) = (width as usize, height as usize);
  let stride = (width * bits).div_ceil(pad) * pad / 8;
  let needed = stride * height;
  if data.len() < needed {
    return Err(format!(
      "The X screen image is {} bytes, {needed} expected",
      data.len()
    ));
  }
  let bytes = bits / 8;
  let mut rgba = Vec::with_capacity(width * height * 4);
  let common =
    bits == 32 && !layout.msb_first && layout.masks == [0x00ff_0000, 0x0000_ff00, 0x0000_00ff];
  let channels = layout.masks.map(Channel::new);
  for row in data[..needed].chunks_exact(stride) {
    for pixel in row[..width * bytes].chunks_exact(bytes) {
      if common {
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        continue;
      }
      let value = pixel.iter().enumerate().fold(0u32, |value, (index, byte)| {
        let shift = if layout.msb_first {
          bytes - 1 - index
        } else {
          index
        } * 8;
        value | (u32::from(*byte) << shift)
      });
      let [red, green, blue] = channels.map(|channel| channel.read(value));
      rgba.extend_from_slice(&[red, green, blue, 255]);
    }
  }
  Ok(rgba)
}

/// One colour channel of a pixel value, by its mask.
#[derive(Clone, Copy)]
struct Channel {
  shift: u32,
  max: u32,
}

impl Channel {
  fn new(mask: u32) -> Self {
    let shift = mask.trailing_zeros().min(31);
    Self {
      shift,
      max: mask >> shift,
    }
  }

  /// The channel scaled to 0..=255.
  fn read(self, value: u32) -> u8 {
    let level = u64::from((value >> self.shift) & self.max);
    let max = u64::from(self.max.max(1));
    ((level * 255 + max / 2) / max).min(255) as u8
  }
}

/// One RandR monitor in X screen pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Monitor {
  pub(crate) name: Option<String>,
  pub(crate) position: (i32, i32),
  pub(crate) size: (u32, u32),
  /// Chosen as the primary monitor; a layout may have none.
  pub(crate) primary: bool,
}

/// The monitors, from RandR 1.5. Without it (or with no monitor listed) the whole X screen is one
/// monitor, which is what the screen shows.
pub(crate) fn monitors() -> Result<Vec<Monitor>, String> {
  let (connection, number) = connect()?;
  let screen = screen(&connection, number)?;
  let whole = Monitor {
    name: None,
    position: (0, 0),
    size: (
      u32::from(screen.width_in_pixels),
      u32::from(screen.height_in_pixels),
    ),
    primary: true,
  };
  let listed = match randr_monitors(&connection, screen.root) {
    Ok(listed) => listed,
    Err(error) => {
      tracing::debug!(%error, "RandR monitors unavailable; the X screen is one monitor");
      Vec::new()
    },
  };
  Ok(if listed.is_empty() {
    vec![whole]
  } else {
    listed
  })
}

fn randr_monitors(connection: &RustConnection, root: u32) -> Result<Vec<Monitor>, String> {
  let version = connection
    .randr_query_version(RANDR_MONITORS.0, RANDR_MONITORS.1)
    .map_err(|error| format!("RandR is missing: {error}"))?
    .reply()
    .map_err(|error| format!("RandR did not answer: {error}"))?;
  if (version.major_version, version.minor_version) < RANDR_MONITORS {
    return Err(format!(
      "RandR {}.{} lists no monitors",
      version.major_version, version.minor_version
    ));
  }
  let reply = connection
    .randr_get_monitors(root, true)
    .map_err(|error| format!("Cannot ask RandR for the monitors: {error}"))?
    .reply()
    .map_err(|error| format!("RandR did not list the monitors: {error}"))?;
  Ok(
    reply
      .monitors
      .iter()
      .filter(|monitor| monitor.width > 0 && monitor.height > 0)
      .map(|monitor| Monitor {
        name: atom_name(connection, monitor.name),
        position: (i32::from(monitor.x), i32::from(monitor.y)),
        size: (u32::from(monitor.width), u32::from(monitor.height)),
        primary: monitor.primary,
      })
      .collect(),
  )
}

fn atom_name(connection: &RustConnection, atom: u32) -> Option<String> {
  let reply = connection.get_atom_name(atom).ok()?.reply().ok()?;
  String::from_utf8(reply.name)
    .ok()
    .filter(|name| !name.is_empty())
}

/// The pointer's position on the X screen.
pub(crate) fn pointer() -> Result<(i32, i32), String> {
  let (connection, number) = connect()?;
  let screen = screen(&connection, number)?;
  let reply = connection
    .query_pointer(screen.root)
    .map_err(|error| format!("Cannot ask for the pointer: {error}"))?
    .reply()
    .map_err(|error| format!("The X display did not place the pointer: {error}"))?;
  Ok((i32::from(reply.root_x), i32::from(reply.root_y)))
}

#[cfg(test)]
mod tests {
  use super::*;

  const BGRX: PixelLayout = PixelLayout {
    bits_per_pixel: 32,
    scanline_pad: 32,
    msb_first: false,
    masks: [0x00ff_0000, 0x0000_ff00, 0x0000_00ff],
  };

  #[test]
  fn only_an_x_display_without_wayland_is_an_x11_session() {
    assert!(session_from(Some("x11"), false, true));
    assert!(session_from(None, false, true));
    assert!(!session_from(Some("x11"), false, false));
    assert!(!session_from(Some("wayland"), false, true));
    assert!(!session_from(Some("x11"), true, true));
  }

  #[test]
  fn bgrx_pixels_become_rgba() {
    let data = [3, 2, 1, 0, 30, 20, 10, 99];
    assert_eq!(
      to_rgba(&data, 2, 1, &BGRX),
      Ok(vec![1, 2, 3, 255, 10, 20, 30, 255])
    );
  }

  #[test]
  fn row_padding_is_skipped() {
    // 24-bit pixels, rows padded to 32 bits: one 3-byte pixel then one byte of padding per row.
    let layout = PixelLayout {
      bits_per_pixel: 24,
      ..BGRX
    };
    let data = [3, 2, 1, 0xEE, 6, 5, 4, 0xEE];
    assert_eq!(
      to_rgba(&data, 1, 2, &layout),
      Ok(vec![1, 2, 3, 255, 4, 5, 6, 255])
    );
  }

  #[test]
  fn big_endian_and_16_bit_pixels_go_through_the_masks() {
    let big = PixelLayout {
      msb_first: true,
      ..BGRX
    };
    assert_eq!(to_rgba(&[0, 1, 2, 3], 1, 1, &big), Ok(vec![1, 2, 3, 255]));
    // RGB565: full red, half green (32 of 63), no blue.
    let rgb565 = PixelLayout {
      bits_per_pixel: 16,
      scanline_pad: 32,
      msb_first: false,
      masks: [0xf800, 0x07e0, 0x001f],
    };
    let value: u16 = 0xf800 | (32 << 5);
    let [low, high] = value.to_le_bytes();
    assert_eq!(
      to_rgba(&[low, high, 0, 0], 1, 1, &rgb565),
      Ok(vec![255, 130, 0, 255])
    );
  }

  #[test]
  fn unusable_images_are_refused() {
    assert!(to_rgba(&[0; 4], 2, 1, &BGRX).is_err());
    let paletted = PixelLayout {
      bits_per_pixel: 8,
      ..BGRX
    };
    assert!(to_rgba(&[0; 4], 1, 1, &paletted).is_err());
    let no_masks = PixelLayout {
      masks: [0, 0, 0],
      ..BGRX
    };
    assert!(to_rgba(&[0; 4], 1, 1, &no_masks).is_err());
  }

  /// The real X display: a screen image with real content.
  #[test]
  #[ignore = "reads the real X display (X11 desktop session or Xvfb)"]
  fn the_x_screen_is_captured() {
    let (width, height, rgba) = capture_screen().unwrap();
    assert!(width > 0 && height > 0);
    assert_eq!(rgba.len(), width as usize * height as usize * 4);
    let monitors = monitors().unwrap();
    assert!(!monitors.is_empty());
    assert!(pointer().is_ok());
  }
}
