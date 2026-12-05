//! Monitor layout on Linux from the Wayland compositor: each `wl_output`'s mode and scale, with
//! its position and size in the desktop's logical space from `xdg-output`. Without a Wayland
//! session (X11 is not ported) every query answers "unknown", the same answer Windows gives when
//! its own query fails, and the first failure logs why. Wayland gives applications no global
//! pointer position, so the cursor position stays unknown.

use super::MonitorInfo;
use wayland_client::{
  Connection, Dispatch, QueueHandle,
  globals::{GlobalListContents, registry_queue_init},
  protocol::{wl_output, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

fn report(error: impl std::fmt::Display) {
  static REPORTED: std::sync::Once = std::sync::Once::new();
  REPORTED.call_once(|| tracing::warn!(%error, "Monitor detection is not available"));
}

/// One output as the compositor describes it.
#[derive(Default)]
struct Output {
  name: Option<String>,
  description: Option<String>,
  /// The current mode, in physical pixels before rotation.
  mode: Option<(i32, i32)>,
  transform_swaps: bool,
  scale: i32,
  logical_position: Option<(i32, i32)>,
  logical_size: Option<(i32, i32)>,
}

#[derive(Default)]
struct Layout {
  outputs: Vec<Output>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Layout {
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

impl Dispatch<wl_output::WlOutput, usize> for Layout {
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
      wl_output::Event::Mode {
        flags,
        width,
        height,
        ..
      } => {
        if flags
          .into_result()
          .is_ok_and(|flags| flags.contains(wl_output::Mode::Current))
        {
          output.mode = Some((width, height));
        }
      },
      wl_output::Event::Geometry { transform, .. } => {
        output.transform_swaps = transform.into_result().is_ok_and(|transform| {
          matches!(
            transform,
            wl_output::Transform::_90
              | wl_output::Transform::_270
              | wl_output::Transform::Flipped90
              | wl_output::Transform::Flipped270
          )
        });
      },
      wl_output::Event::Scale { factor } => output.scale = factor,
      wl_output::Event::Name { name } => output.name = Some(name),
      wl_output::Event::Description { description } => output.description = Some(description),
      _ => {},
    }
  }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for Layout {
  fn event(
    _: &mut Self,
    _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
    _: zxdg_output_manager_v1::Event,
    _: &(),
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
  }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for Layout {
  fn event(
    state: &mut Self,
    _: &zxdg_output_v1::ZxdgOutputV1,
    event: zxdg_output_v1::Event,
    index: &usize,
    _: &Connection,
    _: &QueueHandle<Self>,
  ) {
    let Some(output) = state.outputs.get_mut(*index) else {
      return;
    };
    match event {
      zxdg_output_v1::Event::LogicalPosition { x, y } => output.logical_position = Some((x, y)),
      zxdg_output_v1::Event::LogicalSize { width, height } => {
        output.logical_size = Some((width, height))
      },
      _ => {},
    }
  }
}

/// The compositor's outputs, with two round trips: one for the outputs, one for their details.
fn query() -> Result<Vec<Output>, String> {
  let connection = Connection::connect_to_env().map_err(|e| format!("no Wayland session: {e}"))?;
  let (globals, mut queue) =
    registry_queue_init::<Layout>(&connection).map_err(|e| format!("Wayland registry: {e}"))?;
  let handle = queue.handle();
  let mut layout = Layout::default();
  let outputs: Vec<wl_output::WlOutput> = globals
    .contents()
    .clone_list()
    .into_iter()
    .filter(|global| global.interface == "wl_output")
    .enumerate()
    .map(|(index, global)| {
      layout.outputs.push(Output {
        scale: 1,
        ..Output::default()
      });
      globals
        .registry()
        .bind(global.name, global.version.min(4), &handle, index)
    })
    .collect();
  if let Ok(manager) =
    globals.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(&handle, 2..=3, ())
  {
    for (index, output) in outputs.iter().enumerate() {
      manager.get_xdg_output(output, &handle, index);
    }
  }
  queue
    .roundtrip(&mut layout)
    .map_err(|e| format!("Wayland outputs: {e}"))?;
  queue
    .roundtrip(&mut layout)
    .map_err(|e| format!("Wayland output details: {e}"))?;
  Ok(layout.outputs)
}

/// An output's own pixels and its place in the compositor's logical desktop space.
struct Measured {
  name: Option<String>,
  description: Option<String>,
  /// The current mode, upright.
  native: (u32, u32),
  logical_position: (i32, i32),
  logical_size: (i32, i32),
  /// Native pixels per logical pixel.
  scale: f64,
}

/// An output's size from its mode, and its logical position and size from `xdg-output`.
fn measure(output: Output) -> Option<Measured> {
  let (mode_width, mode_height) = output.mode?;
  let (width, height) = if output.transform_swaps {
    (mode_height, mode_width)
  } else {
    (mode_width, mode_height)
  };
  let scale = f64::from(output.scale.max(1));
  let logical_size = output.logical_size.unwrap_or((
    (f64::from(width) / scale).round() as i32,
    (f64::from(height) / scale).round() as i32,
  ));
  let scale = if logical_size.0 > 0 {
    f64::from(width) / f64::from(logical_size.0)
  } else {
    scale
  };
  Some(Measured {
    name: output.name,
    description: output.description,
    native: (u32::try_from(width).ok()?, u32::try_from(height).ok()?),
    logical_position: output.logical_position.unwrap_or((0, 0)),
    logical_size,
    scale,
  })
}

/// The scale of Flinch's desktop space: the highest output's, so no output loses detail, as grim,
/// KWin and GNOME lay out whole-desktop screenshots. Every output sits at its logical place times
/// this scale, so outputs at different scales meet without gaps.
fn desktop_scale(scales: impl IntoIterator<Item = f64>) -> f64 {
  scales
    .into_iter()
    .filter(|scale| scale.is_finite() && *scale > 0.0)
    .fold(None, |highest: Option<f64>, scale| {
      Some(highest.map_or(scale, |highest| highest.max(scale)))
    })
    .unwrap_or(1.0)
}

/// Whether an output is drawn at its own pixels in the desktop space.
fn at_desktop_scale(output: &Measured, scale: f64) -> bool {
  (output.scale - scale).abs() <= scale * 1e-6
}

/// An output as a monitor in the desktop space (`desktop_scale`). Edges are rounded rather than
/// sizes, so neighbours meet exactly; an output at the desktop scale keeps its own size.
fn monitor(output: &Measured, index: usize, scale: f64) -> Option<MonitorInfo> {
  let (logical_x, logical_y) = output.logical_position;
  let (logical_width, logical_height) = output.logical_size;
  let edge = |value: i32| (f64::from(value) * scale).round() as i32;
  let (x, y) = (edge(logical_x), edge(logical_y));
  let (width, height) = if at_desktop_scale(output, scale) {
    output.native
  } else {
    (
      u32::try_from(edge(logical_x + logical_width) - x).ok()?,
      u32::try_from(edge(logical_y + logical_height) - y).ok()?,
    )
  };
  Some(MonitorInfo {
    id: format!("{x},{y},{width}x{height}"),
    name: output
      .description
      .clone()
      .or_else(|| output.name.clone())
      .unwrap_or_else(|| format!("Display {}", index + 1)),
    x,
    y,
    width,
    height,
    is_primary: (logical_x, logical_y) == (0, 0),
    dpi_scale: scale,
    logical_x,
    logical_y,
    logical_width: u32::try_from(logical_width).ok()?,
    logical_height: u32::try_from(logical_height).ok()?,
  })
}

/// Every output with its connector name, as a monitor in the desktop space, and its own size.
fn layout(outputs: Vec<Output>) -> Vec<(Option<String>, MonitorInfo, (u32, u32))> {
  let measured: Vec<(usize, Measured)> = outputs
    .into_iter()
    .enumerate()
    .filter_map(|(index, output)| measure(output).map(|measured| (index, measured)))
    .collect();
  let scale = desktop_scale(measured.iter().map(|(_, output)| output.scale));
  measured
    .iter()
    .filter_map(|(index, output)| {
      monitor(output, *index, scale).map(|monitor| (output.name.clone(), monitor, output.native))
    })
    .collect()
}

pub fn list_monitors() -> Vec<MonitorInfo> {
  match query() {
    Ok(outputs) => layout(outputs)
      .into_iter()
      .map(|(_, monitor, _)| monitor)
      .collect(),
    Err(error) => {
      report(error);
      Vec::new()
    },
  }
}

/// Each output's connector name (`wl_output`'s, such as `DP-1`) with the monitor it is, for
/// placing per-output screenshots on the desktop.
pub(crate) fn named_monitors() -> Result<Vec<(Option<String>, MonitorInfo)>, String> {
  Ok(
    layout(query()?)
      .into_iter()
      .map(|(name, monitor, _)| (name, monitor))
      .collect(),
  )
}

/// A recording reads one output's own pixels: `capture`'s area moves from the desktop space onto
/// the native pixels of the monitor holding its top-left corner, and the monitors come back at
/// their native sizes (each keeps its desktop origin). Outputs at the desktop scale are unchanged.
pub(crate) fn native_recording_area(
  capture: &mut crate::video::capture::CaptureConfig,
) -> Vec<MonitorInfo> {
  match query() {
    Ok(outputs) => {
      let (area, monitors) = native_area(
        &layout(outputs),
        (capture.x, capture.y, capture.width, capture.height),
      );
      (capture.x, capture.y, capture.width, capture.height) = area;
      monitors
    },
    Err(error) => {
      report(error);
      Vec::new()
    },
  }
}

/// An area `(x, y, width, height)` and the monitors, as `native_recording_area` gives them.
type Area = (i32, i32, u32, u32);

fn native_area(
  layout: &[(Option<String>, MonitorInfo, (u32, u32))],
  (x, y, width, height): Area,
) -> (Area, Vec<MonitorInfo>) {
  let mut area = (x, y, width, height);
  if let Some((_, monitor, (native_width, native_height))) = layout
    .iter()
    .find(|(_, monitor, _)| monitor.contains_point(x, y))
    && (monitor.width, monitor.height) != (*native_width, *native_height)
  {
    let along = |offset: i64, desktop: u32, native: u32, round: fn(f64) -> f64| {
      let scaled = round(offset as f64 * f64::from(native) / f64::from(desktop.max(1)));
      (scaled.max(0.0) as i64).min(i64::from(native))
    };
    let left = along(
      i64::from(x - monitor.x),
      monitor.width,
      *native_width,
      f64::floor,
    );
    let top = along(
      i64::from(y - monitor.y),
      monitor.height,
      *native_height,
      f64::floor,
    );
    let right = along(
      i64::from(x - monitor.x) + i64::from(width),
      monitor.width,
      *native_width,
      f64::ceil,
    );
    let bottom = along(
      i64::from(y - monitor.y) + i64::from(height),
      monitor.height,
      *native_height,
      f64::ceil,
    );
    area = (
      monitor.x + left as i32,
      monitor.y + top as i32,
      (right - left) as u32,
      (bottom - top) as u32,
    );
  }
  let monitors = layout
    .iter()
    .map(|(_, monitor, (width, height))| MonitorInfo {
      width: *width,
      height: *height,
      ..monitor.clone()
    })
    .collect();
  (area, monitors)
}

pub fn get_cursor_position() -> Option<(i32, i32)> {
  None
}

pub fn monitor_at_point_impl(x: i32, y: i32) -> Option<MonitorInfo> {
  list_monitors()
    .into_iter()
    .find(|monitor| monitor.contains_point(x, y))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_output_becomes_a_monitor_in_physical_and_logical_pixels() {
    let scaled = alone(
      Output {
        mode: Some((2880, 1800)),
        scale: 2,
        logical_position: Some((1920, 0)),
        logical_size: Some((1440, 900)),
        name: Some("eDP-1".into()),
        ..Output::default()
      },
      0,
    );
    let scaled = scaled.as_ref();
    assert_eq!(
      scaled.map(|m| (m.x, m.y, m.width, m.height, m.dpi_scale)),
      Some((3840, 0, 2880, 1800, 2.0))
    );
    assert_eq!(scaled.map(|m| m.id.as_str()), Some("3840,0,2880x1800"));
    assert_eq!(scaled.map(|m| m.is_primary), Some(false));
    let rotated = alone(
      Output {
        mode: Some((1920, 1080)),
        transform_swaps: true,
        scale: 1,
        ..Output::default()
      },
      1,
    );
    assert_eq!(
      rotated.map(|m| (m.width, m.height, m.logical_width, m.is_primary, m.name)),
      Some((1080, 1920, 1080, true, "Display 2".to_owned()))
    );
    assert!(alone(Output::default(), 0).is_none());
  }

  /// One output on its own, at its own scale.
  fn alone(output: Output, index: usize) -> Option<MonitorInfo> {
    let measured = measure(output)?;
    monitor(&measured, index, desktop_scale([measured.scale]))
  }

  fn output(mode: (i32, i32), scale: i32, position: (i32, i32), size: (i32, i32)) -> Output {
    Output {
      mode: Some(mode),
      scale,
      logical_position: Some(position),
      logical_size: Some(size),
      ..Output::default()
    }
  }

  #[test]
  fn outputs_at_different_scales_meet_at_the_highest_one() {
    // A 1920x1080 monitor at 100% left of a 2880x1800 laptop at 200%.
    let monitors = layout(vec![
      output((1920, 1080), 1, (0, 0), (1920, 1080)),
      output((2880, 1800), 2, (1920, 0), (1440, 900)),
    ]);
    let rects: Vec<_> = monitors
      .iter()
      .map(|(_, m, native)| (m.x, m.y, m.width, m.height, m.dpi_scale, *native))
      .collect();
    assert_eq!(
      rects,
      [
        (0, 0, 3840, 2160, 2.0, (1920, 1080)),
        (3840, 0, 2880, 1800, 2.0, (2880, 1800)),
      ]
    );
    // At 100% and 150%, edges round so neighbours touch, and the 150% output keeps its pixels.
    let monitors = layout(vec![
      output((1280, 720), 1, (0, 0), (1280, 720)),
      output((1921, 1081), 1, (1280, 0), (1281, 721)),
    ]);
    let first = &monitors[0].1;
    let second = &monitors[1].1;
    assert!((second.dpi_scale - 1921.0 / 1281.0).abs() < 1e-9);
    assert_eq!(first.x + first.width as i32, second.x);
    assert_eq!((second.width, second.height), (1921, 1081));
  }

  #[test]
  fn a_recording_area_moves_onto_its_outputs_own_pixels() {
    let layout = layout(vec![
      output((1920, 1080), 1, (0, 0), (1920, 1080)),
      output((2880, 1800), 2, (1920, 0), (1440, 900)),
    ]);
    let (area, monitors) = native_area(&layout, (201, 100, 401, 300));
    // Desktop pixels 201..602 on the 100% output are its pixels 100..301.
    assert_eq!(area, (100, 50, 201, 150));
    assert_eq!(
      monitors
        .iter()
        .map(|m| (m.x, m.width, m.height))
        .collect::<Vec<_>>(),
      [(0, 1920, 1080), (3840, 2880, 1800)]
    );
    // On the output at the desktop scale nothing moves.
    let (area, _) = native_area(&layout, (4000, 10, 400, 200));
    assert_eq!(area, (4000, 10, 400, 200));
  }
}
