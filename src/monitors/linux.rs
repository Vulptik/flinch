//! Monitor layout on Linux from the Wayland compositor: each `wl_output`'s mode and scale, with
//! its position and size in the desktop's logical space from `xdg-output`. An X11 session reads
//! RandR's monitors instead (`crate::x11`), all at scale 1 since X11 lays monitors out in pixels.
//! When neither answers, every query answers "unknown", the same answer Windows gives when its own
//! query fails, and the first failure logs why. Wayland gives applications no global pointer
//! position, so the cursor position is only known on X11. The desktop space built from the outputs
//! is `super::desktop`'s.

use super::desktop::Measured;
use wayland_client::{
  Connection, Dispatch, QueueHandle,
  globals::{GlobalListContents, registry_queue_init},
  protocol::{wl_output, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

pub(super) fn report(error: impl std::fmt::Display) {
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
  let logical_position = output.logical_position.unwrap_or((0, 0));
  Some(Measured {
    name: output.name,
    description: output.description,
    native: (u32::try_from(width).ok()?, u32::try_from(height).ok()?),
    logical_position,
    logical_size,
    scale,
    primary: logical_position == (0, 0),
  })
}

/// Every output that has a mode, with its index among all outputs.
fn measure_all(outputs: Vec<Output>) -> Vec<(usize, Measured)> {
  outputs
    .into_iter()
    .enumerate()
    .filter_map(|(index, output)| measure(output).map(|measured| (index, measured)))
    .collect()
}

/// The compositor's outputs, or the X11 monitors, measured for the desktop space (`super::desktop`).
pub(super) fn measured() -> Result<Vec<(usize, Measured)>, String> {
  if crate::x11::session() {
    return crate::x11::monitors().map(measure_x11);
  }
  query().map(measure_all)
}

/// X11 monitors in screen pixels: their logical space is their pixels. Without a chosen primary
/// monitor, the one at the origin stands in, else the first.
fn measure_x11(monitors: Vec<crate::x11::Monitor>) -> Vec<(usize, Measured)> {
  let primary = monitors
    .iter()
    .position(|monitor| monitor.primary)
    .or_else(|| {
      monitors
        .iter()
        .position(|monitor| monitor.position == (0, 0))
    })
    .unwrap_or(0);
  monitors
    .into_iter()
    .enumerate()
    .filter_map(|(index, monitor)| {
      let size = (
        i32::try_from(monitor.size.0).ok()?,
        i32::try_from(monitor.size.1).ok()?,
      );
      Some((
        index,
        Measured {
          name: monitor.name,
          description: None,
          native: monitor.size,
          logical_position: monitor.position,
          logical_size: size,
          scale: 1.0,
          primary: index == primary,
        },
      ))
    })
    .collect()
}

/// The pointer, on X11; Wayland does not say where it is.
pub fn get_cursor_position() -> Option<(i32, i32)> {
  if !crate::x11::session() {
    return None;
  }
  match crate::x11::pointer() {
    Ok(position) => Some(position),
    Err(error) => {
      tracing::debug!(%error, "Cursor position unavailable");
      None
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::monitors::MonitorInfo;
  use crate::monitors::desktop::{Layout, arrange, desktop_scale, monitor, native_area};

  fn layout(outputs: Vec<Output>) -> Layout {
    arrange(&measure_all(outputs))
  }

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
  fn x11_monitors_keep_their_pixels_and_places() {
    let monitors = arrange(&measure_x11(vec![
      crate::x11::Monitor {
        name: Some("eDP-1".into()),
        position: (0, 0),
        size: (1366, 768),
        primary: false,
      },
      crate::x11::Monitor {
        name: Some("HDMI-1".into()),
        position: (1366, 0),
        size: (1920, 1080),
        primary: false,
      },
    ]));
    let rects: Vec<_> = monitors
      .iter()
      .map(|(name, m, native)| {
        (
          name.as_deref(),
          m.x,
          m.y,
          m.width,
          m.height,
          m.dpi_scale,
          m.is_primary,
          *native,
        )
      })
      .collect();
    assert_eq!(
      rects,
      [
        (Some("eDP-1"), 0, 0, 1366, 768, 1.0, true, (1366, 768)),
        (
          Some("HDMI-1"),
          1366,
          0,
          1920,
          1080,
          1.0,
          false,
          (1920, 1080)
        ),
      ]
    );
    assert_eq!(monitors[1].1.name, "HDMI-1");
  }

  /// Regression: the monitor at the origin always counted as primary, so notifications showed on
  /// the left monitor when the user's primary was the right one.
  #[test]
  fn the_primary_x11_monitor_is_the_chosen_one_wherever_it_sits() {
    let primary = |monitors: [((i32, i32), bool); 2]| -> Vec<bool> {
      let monitors = monitors.map(|(position, primary)| crate::x11::Monitor {
        name: None,
        position,
        size: (1280, 720),
        primary,
      });
      arrange(&measure_x11(monitors.into()))
        .iter()
        .map(|(_, monitor, _)| monitor.is_primary)
        .collect()
    };
    let (left, right) = ((0, 0), (1280, 0));
    assert_eq!(primary([(left, false), (right, true)]), [false, true]);
    assert_eq!(primary([(left, true), (right, false)]), [true, false]);
    // None chosen: the one at the origin, whatever its place in the list, else the first.
    assert_eq!(primary([(right, false), (left, false)]), [false, true]);
    assert_eq!(
      primary([((0, 200), false), ((1280, 100), false)]),
      [true, false]
    );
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
