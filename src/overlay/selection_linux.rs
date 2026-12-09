//! The Linux and macOS area-selection overlay: a fullscreen Slint window over the frozen capture
//! that drives the shared selection controller, the same one the Windows overlay uses, and, for
//! screenshots, the shared screenshot editor (`overlay::screenshot::editor_linux`). Input reaches
//! the editor first and the selection after it, in the Windows overlay's order. The window only
//! draws what the controller and editor decide (`crates/settings/ui/selection-overlay.slint`).
//!
//! The magnifier and the Color Picker share the Windows lens model (`overlay::magnifier`), and the
//! too-small and Alt-to-edit hints the Windows hint models (`selection_hint`, `edit_hint`).
//!
//! Each output gets its own fullscreen window showing its part of the frozen frame (`layout`);
//! all of them share one controller, so a selection can cross outputs. When the outputs cannot be
//! matched to the frame, one window covers it all, as before. Selections snap to windows on macOS,
//! which lists them (`screenshot::platform::snap_windows`), as on Windows. Not ported yet: snapping
//! on Linux (Wayland exposes no window list) and, on macOS, Pin to Screen.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use flinch_settings::slint::{
  self, ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
  platform::Key,
};
use flinch_settings::ui::{EditorHandle, SelectionOverlay, TextOffset, ToolbarButton, WidthRow};
use tokio::sync::oneshot;

use crate::overlay::SelectionOptions;
use crate::overlay::constants::PANEL_RADIUS;
use crate::overlay::core::window_snapshot::clamp_to_monitor_area;
use crate::overlay::edit_hint::EditHint;
use crate::overlay::magnifier::{Magnifier, monitor_and_scale_in, overlay_monitor};
use crate::overlay::palette;
use crate::overlay::screenshot::editor_linux::{
  ACTIONS, Chrome, FONT_SIZES, GROUP_STARTS, HandleKind, LinuxEditor, Preview, TextField, Tip,
};
use crate::overlay::selection::controller::{
  SelectionControllerState, SelectionKeyOutcome, SelectionMouseUpOutcome, VK_BACK, VK_DOWN,
  VK_ESCAPE, VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
  begin_selection_gesture, finish_selection_gesture, handle_selection_keyup,
  reset_selection_to_idle, selection_hit_for_cursor, selection_keydown,
  should_invalidate_selection_timer, update_selection_pointer,
};
use crate::overlay::selection::cursor_shape::{CursorShape, cursor_shape_for_hit};
use crate::overlay::selection::label::{
  PanelRect, format_selection_coordinates, format_selection_label, selection_label_rect,
};
use crate::overlay::selection::label_rect::selection_label_bounds;
use crate::overlay::selection::pick::{PickKey, pick_key, picked_pixel};
use crate::overlay::selection::{
  MIN_SELECTION_SIZE, OverlayState, Rect, Selection, SelectionInteraction,
};
use crate::overlay::selection_hint::SelectionHint;
use crate::overlay::selection_options::edit_hint_for;
use crate::screenshot::ScreenshotData;
use crate::screenshot::annotations::{
  AnnotatedSelection, RECT, TEXT_BACKGROUND_PADDING, TEXT_OUTLINE_OFFSETS, TextAppearance,
};

/// The dim over the frozen screen, as the Windows overlay draws it.
const DIM_ALPHA: u8 = 160;
const BORDER_WIDTH: f32 = 2.0;
/// Repaint pace while the snap preview animates and while the editor's preview catches up.
const FRAME: std::time::Duration = std::time::Duration::from_millis(16);
/// Toolbar geometry in logical pixels, as the Windows toolbar lays it out (without its grip).
const CELL: f32 = 38.0;
const CELL_GAP: f32 = 4.0;
const GROUP_GAP: f32 = 8.0;
const PANEL_PAD: f32 = 6.0;
/// The grip the toolbar is dragged by, before its first button, as on Windows.
const GRIP: f32 = 32.0;
const TOOLBAR_HEIGHT: f32 = CELL + PANEL_PAD * 2.0;
/// Space between the crop (or its dimensions panel) and the toolbar, and around popovers.
const TOOLBAR_GAP: f32 = 10.0;
const EDGE: f32 = 8.0;
const VK_DELETE: u32 = 0x2E;
const VK_F1: u32 = 0x70;
const VK_F3: u32 = 0x72;
const VK_M: u32 = 0x4D;

type Reply = oneshot::Sender<Result<Option<AnnotatedSelection>>>;

/// Shows the overlay on the UI thread and waits for the pick; `None` when the user cancels. With
/// `editor_language`, a held selection (Alt, or `options.hold_on_release`) opens the editor.
pub(crate) async fn show_selection_overlay(
  app: &crate::app::context::AppHandle,
  screenshot: ScreenshotData,
  options: SelectionOptions,
  editor_language: Option<String>,
) -> Result<Option<AnnotatedSelection>> {
  let (reply, picked) = oneshot::channel();
  app
    .run_on_main_thread(move || {
      open(
        screenshot,
        options,
        editor_language,
        MIN_SELECTION_SIZE,
        reply,
      )
    })
    .map_err(|error| anyhow!("Cannot open the selection overlay: {error}"))?;
  picked
    .await
    .map_err(|_| anyhow!("The selection overlay closed without an answer"))?
}

/// The overlay as a recording's area picker: no editor, and the smallest area a recording takes.
pub(crate) async fn show_recording_selection(
  screenshot: ScreenshotData,
  options: SelectionOptions,
) -> Result<Option<Selection>> {
  let (reply, picked) = oneshot::channel();
  flinch_settings::slint::invoke_from_event_loop(move || {
    open(
      screenshot,
      options,
      None,
      crate::overlay::selection::RECORDING_MIN_SELECTION_SIZE,
      reply,
    )
  })
  .map_err(|error| anyhow!("Cannot open the selection overlay: {error}"))?;
  Ok(
    picked
      .await
      .map_err(|_| anyhow!("The selection overlay closed without an answer"))??
      .map(|picked| picked.selection),
  )
}

/// One overlay window, fullscreen on one output and showing that output's part of the frame.
struct Screen {
  window: SelectionOverlay,
  /// The output's place in the frame, in frame pixels.
  bounds: RECT,
  /// The output the window goes on; `None` for a single window left to the compositor.
  output: Option<String>,
}

struct Overlay {
  /// Empty once the overlay has finished.
  screens: Vec<Screen>,
  controller: SelectionControllerState,
  reply: Option<Reply>,
  timer: slint::Timer,
  editor: Option<LinuxEditor>,
  lang: String,
  frame: Arc<Vec<u8>>,
  frame_size: (u32, u32),
  /// The editor's preview and chrome need repainting on the next frame.
  editor_dirty: bool,
  /// What the shown preview was painted from, so an idle frame does not paint it again: the
  /// drawings' revision, the crop, and the text drawing left out while its field is open.
  painted: Option<(u64, [i32; 4], Option<u64>)>,
  /// The text field the window shows, by the editor's serial; `None` while none is open.
  field: Option<u64>,
  magnifier: Magnifier,
  /// Each output's place in the frame and display scale, read once: listing outputs opens a
  /// Wayland connection.
  monitors: Vec<(RECT, f32)>,
  /// The Color Picker: the undimmed frame and its lens, where a press, Enter or Space picks.
  pick: bool,
  /// Why a finished gesture did nothing, and the Alt-to-edit reminder, as on Windows.
  hint: SelectionHint,
  edit_hint: EditHint,
  /// The window is on screen, so the edit hint may show without delaying it.
  shown: bool,
  /// The desktop animates, read once: the toolbar tooltips fade only then.
  animate: bool,
  /// The name tooltip, error details and badged button the windows show now.
  tips: (Option<Tip>, Option<Tip>, Option<i32>),
}

fn open(
  screenshot: ScreenshotData,
  options: SelectionOptions,
  editor_language: Option<String>,
  minimum_size: f64,
  reply: Reply,
) {
  let started = std::time::Instant::now();
  let mut controller = SelectionControllerState::new(
    screenshot.width,
    screenshot.height,
    screenshot.vd_offset_x,
    screenshot.vd_offset_y,
  );
  let outputs = outputs(&controller);
  let screens = frame_image(&screenshot).and_then(|frame| {
    layout(&outputs, controller.width, controller.height)
      .into_iter()
      .map(|(output, bounds)| {
        Ok(Screen {
          window: build(&frame, options)?,
          bounds,
          output,
        })
      })
      .collect::<Result<Vec<_>>>()
  });
  let screens = match screens {
    Ok(screens) => screens,
    Err(error) => {
      if reply.send(Err(error)).is_err() {
        tracing::warn!("Selection overlay caller left before the overlay failed");
      }
      return;
    },
  };
  controller.minimum_size = minimum_size;
  controller.hold_on_release = options.hold_on_release;
  controller.edit_hint = edit_hint_for(&options, editor_language.is_some());
  // Selections snap to the windows on screen, listed as the overlay opens over the frozen frame.
  #[cfg(target_os = "macos")]
  {
    controller.window_snapshot = crate::screenshot::platform::snap_windows();
  }
  let edit_hint = EditHint::new(controller.edit_hint);
  let windows: Vec<SelectionOverlay> = screens
    .iter()
    .map(|screen| screen.window.clone_strong())
    .collect();
  let placements: Vec<Option<String>> =
    screens.iter().map(|screen| screen.output.clone()).collect();
  let overlay = Rc::new(RefCell::new(Overlay {
    screens,
    controller,
    reply: Some(reply),
    timer: slint::Timer::default(),
    editor: editor_language
      .as_ref()
      .map(|_| LinuxEditor::over(screenshot.rgba.clone(), screenshot.width, screenshot.height)),
    lang: editor_language.unwrap_or_default(),
    frame: screenshot.rgba.clone(),
    frame_size: (screenshot.width, screenshot.height),
    editor_dirty: false,
    painted: None,
    field: None,
    magnifier: if options.pick {
      Magnifier::picker()
    } else {
      Magnifier::new(options.magnifier)
    },
    pick: options.pick,
    monitors: outputs
      .iter()
      .map(|(_, bounds, scale)| (*bounds, *scale))
      .collect(),
    hint: SelectionHint::new(options.too_small),
    edit_hint,
    shown: false,
    animate: crate::overlay::motion::desktop_animates(),
    tips: (None, None, None),
  }));
  for (index, window) in windows.iter().enumerate() {
    connect(window, &overlay, index);
  }
  sync(&mut overlay.borrow_mut());
  for (window, output) in windows.iter().zip(&placements) {
    if let Err(error) = window.show() {
      finish(
        &overlay,
        Err(anyhow!("Cannot show the selection overlay: {error}")),
      );
      return;
    }
    make_fullscreen(window, output.clone());
  }
  crate::commands::log_speed_snapshot("screenshot.overlay.show_window", started.elapsed());
  {
    let mut shown = overlay.borrow_mut();
    measure_hints(&mut shown);
    shown.shown = true;
    sync(&mut shown);
  }
  let ticking = Rc::downgrade(&overlay);
  overlay
    .borrow()
    .timer
    .start(slint::TimerMode::Repeated, FRAME, move || {
      if let Some(overlay) = ticking.upgrade()
        && let Ok(mut overlay) = overlay.try_borrow_mut()
      {
        if should_invalidate_selection_timer(&overlay.controller)
          || overlay.magnifier.animating()
          || overlay.hint.active()
          || overlay.edit_hint.active()
        {
          sync(&mut overlay);
        }
        let Overlay {
          editor, controller, ..
        } = &mut *overlay;
        if editor
          .as_mut()
          .is_some_and(|editor| editor.redaction_ready(controller))
        {
          overlay.editor_dirty = true;
          sync(&mut overlay);
        }
        if std::mem::take(&mut overlay.editor_dirty) {
          paint_editor(&mut overlay);
        }
        publish_tips(&mut overlay);
      }
    });
}

/// The frozen frame as one image every window shows.
fn frame_image(screenshot: &ScreenshotData) -> Result<slint::Image> {
  let expected = screenshot.width as usize * screenshot.height as usize * 4;
  if screenshot.rgba.len() != expected {
    return Err(anyhow!(
      "The capture is {} bytes, not {expected} for {}x{}",
      screenshot.rgba.len(),
      screenshot.width,
      screenshot.height
    ));
  }
  let frame = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
    &screenshot.rgba,
    screenshot.width,
    screenshot.height,
  );
  Ok(slint::Image::from_rgba8(frame))
}

/// Each named output's place in the frame and display scale; none when the outputs cannot be read.
fn outputs(controller: &SelectionControllerState) -> Vec<(Option<String>, RECT, f32)> {
  match crate::monitors::named_monitors() {
    Ok(monitors) => monitors
      .iter()
      .map(|(name, monitor)| {
        let (bounds, scale) = overlay_monitor(controller, monitor);
        (name.clone(), bounds, scale)
      })
      .collect(),
    Err(error) => {
      tracing::debug!(%error, "No outputs to place the overlay on");
      Vec::new()
    },
  }
}

/// A window per output when named outputs tile the frame exactly; otherwise one window the
/// compositor places, whose output the frame is taken to show.
fn layout(
  outputs: &[(Option<String>, RECT, f32)],
  width: i32,
  height: i32,
) -> Vec<(Option<String>, RECT)> {
  let whole = RECT {
    left: 0,
    top: 0,
    right: width,
    bottom: height,
  };
  let named = outputs.len() > 1 && outputs.iter().all(|(name, ..)| name.is_some());
  let covered = RECT {
    left: outputs.iter().map(|(_, r, _)| r.left).min().unwrap_or(0),
    top: outputs.iter().map(|(_, r, _)| r.top).min().unwrap_or(0),
    right: outputs.iter().map(|(_, r, _)| r.right).max().unwrap_or(0),
    bottom: outputs.iter().map(|(_, r, _)| r.bottom).max().unwrap_or(0),
  };
  if named && covered == whole {
    outputs
      .iter()
      .map(|(name, bounds, _)| (name.clone(), *bounds))
      .collect()
  } else {
    vec![(None, whole)]
  }
}

/// Makes a shown window fullscreen, on `output` when given, as soon as the window exists (Slint
/// creates it on its event loop's next turn), before its first frame. On Linux it asks winit
/// directly: Slint's own fullscreen flag follows the compositor's first configure, and compositors
/// that fullscreen a window only once it maps (Sway) would have Slint withdraw the request. On
/// macOS the window covers its display without leaving the current Space (`cover_display`).
fn make_fullscreen(window: &SelectionOverlay, output: Option<String>) {
  use flinch_settings::slint::winit_030::WinitWindowAccessor;

  let window = window.as_weak();
  let placing = slint::spawn_local(async move {
    let Some(window) = window.upgrade() else {
      return;
    };
    let winit = match window.window().winit_window().await {
      Ok(winit) => winit,
      Err(error) => {
        tracing::warn!(%error, ?output, "The selection overlay has no window to place");
        return;
      },
    };
    #[cfg(target_os = "linux")]
    {
      use flinch_settings::slint::winit_030::winit::window::Fullscreen;
      let monitor = output.as_deref().and_then(|output| {
        let monitor = winit
          .available_monitors()
          .find(|monitor| monitor.name().as_deref() == Some(output));
        if monitor.is_none() {
          tracing::warn!(output, "Cannot find the selection overlay's output");
        }
        monitor
      });
      winit.set_fullscreen(Some(Fullscreen::Borderless(monitor)));
    }
    #[cfg(target_os = "macos")]
    match display_points(output.as_deref()) {
      Some(display) => {
        if let Err(error) = crate::app::platform::cover_display(&winit, display) {
          tracing::warn!(error = %format!("{error:#}"), "Cannot place the selection overlay");
        }
      },
      None => tracing::warn!(?output, "Cannot find the selection overlay's display"),
    }
  });
  if let Err(error) = placing {
    tracing::warn!(%error, "Cannot make the selection overlay fullscreen");
  }
}

/// The rectangle in points of the display `output` names (its display ID), or of the main display
/// for the single window that shows the whole frame.
#[cfg(target_os = "macos")]
fn display_points(output: Option<&str>) -> Option<(f64, f64, f64, f64)> {
  let monitors = crate::monitors::named_monitors().ok()?;
  let (_, monitor) = monitors.iter().find(|(name, monitor)| match output {
    Some(output) => name.as_deref() == Some(output),
    None => monitor.is_primary,
  })?;
  Some((
    f64::from(monitor.logical_x),
    f64::from(monitor.logical_y),
    f64::from(monitor.logical_width),
    f64::from(monitor.logical_height),
  ))
}

fn build(frame: &slint::Image, options: SelectionOptions) -> Result<SelectionOverlay> {
  let window =
    SelectionOverlay::new().map_err(|error| anyhow!("Cannot create the overlay: {error}"))?;
  window.set_frame(frame.clone());
  // The picker shows the frozen screen as it is, so colors are judged against true pixels.
  let dim = if options.pick { 0 } else { DIM_ALPHA };
  window.set_dim(slint::Color::from_argb_u8(dim, 0, 0, 0));
  window.set_accent(color(palette::ACCENT));
  window.set_surface(color(palette::SURFACE));
  window.set_outline(color(palette::OUTLINE));
  window.set_text_color(color(palette::TEXT));
  window.set_secondary_color(color(palette::SECONDARY_TEXT));
  window.set_tile(color(palette::TILE));
  window.set_hover(color(palette::HOVER));
  window.set_active(color(palette::ACTIVE));
  window.set_selected_icon(color(palette::SELECTED_ICON));
  window.set_muted(color(palette::MUTED));
  window.set_disabled_color(color(palette::DISABLED));
  window.set_separator(color(palette::SEPARATOR));
  window.set_panel_radius(PANEL_RADIUS);
  window.set_border_width(BORDER_WIDTH);
  window.set_colors(ModelRc::new(VecModel::from(
    crate::overlay::screenshot::editor_linux::COLORS
      .iter()
      .map(|rgb| color(*rgb))
      .collect::<Vec<_>>(),
  )));
  Ok(window)
}

fn color(rgb: [u8; 3]) -> slint::Color {
  slint::Color::from_rgb_u8(rgb[0], rgb[1], rgb[2])
}

/// The editor takes input only on a confirmed, settled crop.
fn editing(overlay: &Overlay) -> bool {
  overlay.editor.is_some() && overlay.controller.interaction.is_confirmed_idle()
}

fn connect(window: &SelectionOverlay, overlay: &Rc<RefCell<Overlay>>, screen: usize) {
  let moved = overlay.clone();
  window.on_pointer_moved(move |x, y| {
    let mut overlay = moved.borrow_mut();
    let position = frame_point(&overlay, screen, x, y);
    let Some(position) = position else {
      return;
    };
    if overlay.pick {
      // Only the lens follows the pointer: no area while picking a color.
      overlay.controller.cursor_pos = position;
      sync(&mut overlay);
      return;
    }
    if editing(&overlay) {
      // As on Windows, a settled crop's pointer belongs to the editor alone.
      overlay.controller.cursor_pos = position;
      let Overlay {
        editor, controller, ..
      } = &mut *overlay;
      if let Some(editor) = editor {
        editor.pointer_move(controller);
      }
    } else {
      update_selection_pointer(&mut overlay.controller, position);
    }
    overlay.editor_dirty |= overlay.editor.is_some();
    sync(&mut overlay);
  });
  let pressed = overlay.clone();
  window.on_pointer_pressed(move |x, y| {
    let mut overlay = pressed.borrow_mut();
    let Some(position) = frame_point(&overlay, screen, x, y) else {
      return;
    };
    if overlay.pick {
      let selection = picked_pixel(
        position,
        overlay.controller.width,
        overlay.controller.height,
      );
      drop(overlay);
      let picked = picked(&pressed.borrow(), selection);
      finish(&pressed, Ok(Some(picked)));
      return;
    }
    press(&mut overlay, position);
    overlay.editor_dirty |= overlay.editor.is_some();
    sync(&mut overlay);
  });
  let released = overlay.clone();
  window.on_pointer_released(move |x, y| {
    let outcome = {
      let mut overlay = released.borrow_mut();
      let Some(position) = frame_point(&overlay, screen, x, y) else {
        return;
      };
      if overlay.pick {
        return;
      }
      release(&mut overlay, position)
    };
    match outcome {
      Some(selection) => {
        let picked = picked(&released.borrow(), selection);
        finish(&released, Ok(Some(picked)));
      },
      None => {
        let mut overlay = released.borrow_mut();
        show_too_small_hint(&mut overlay);
        overlay.editor_dirty |= overlay.editor.is_some();
        sync(&mut overlay);
        // As on Windows, the open field takes the keys back once a drag on it ends.
        if overlay.field.is_some()
          && let Some(screen) = overlay.screens.get(screen)
        {
          screen.window.invoke_focus_text();
        }
      },
    }
  });
  let secondary = overlay.clone();
  window.on_secondary_pressed(move |x, y| {
    if secondary.borrow().pick {
      finish(&secondary, Ok(None));
      return;
    }
    let mut overlay = secondary.borrow_mut();
    let Some(position) = frame_point(&overlay, screen, x, y) else {
      return;
    };
    secondary_click(&mut overlay, position);
    overlay.editor_dirty |= overlay.editor.is_some();
    sync(&mut overlay);
  });
  let side = overlay.clone();
  window.on_side_button(move |forward| {
    let mut overlay = side.borrow_mut();
    let Overlay {
      editor, controller, ..
    } = &mut *overlay;
    if let Some(editor) = editor {
      editor.side_button(controller, forward);
      overlay.editor_dirty = true;
      sync(&mut overlay);
    }
  });
  let pressed_key = overlay.clone();
  window.on_key_pressed(move |text, ctrl, alt, repeat| {
    let Some(vk) = virtual_key(&text, ctrl) else {
      return false;
    };
    if pressed_key.borrow().pick {
      pick_pressed(&pressed_key, vk);
      return true;
    }
    if vk == VK_F3 {
      pin_pressed(&pressed_key, ctrl, alt);
      return true;
    }
    let outcome = key(&mut pressed_key.borrow_mut(), vk, ctrl, alt, repeat);
    match outcome {
      SelectionKeyOutcome::Confirm(selection) => {
        let picked = picked(&pressed_key.borrow(), selection);
        finish(&pressed_key, Ok(Some(picked)));
      },
      SelectionKeyOutcome::CancelOverlay => finish(&pressed_key, Ok(None)),
      SelectionKeyOutcome::None => {
        let mut overlay = pressed_key.borrow_mut();
        overlay.editor_dirty |= overlay.editor.is_some();
        sync(&mut overlay);
      },
    }
    true
  });
  let released_key = overlay.clone();
  window.on_key_released(move |text| {
    let mut overlay = released_key.borrow_mut();
    let Some(vk) = virtual_key(&text, false) else {
      return false;
    };
    handle_selection_keyup(&mut overlay.controller, vk);
    if matches!(vk, VK_SHIFT | VK_MENU) {
      let Overlay {
        editor, controller, ..
      } = &mut *overlay;
      if let Some(editor) = editor {
        editor.modifiers_changed(controller);
        overlay.editor_dirty = true;
      }
    }
    true
  });
  let action = overlay.clone();
  window.on_toolbar_action(move |index| {
    let mut overlay = action.borrow_mut();
    let shift = overlay.controller.modifiers.shift;
    let Overlay {
      editor, controller, ..
    } = &mut *overlay;
    if let Some(editor) = editor {
      editor.toolbar_action(controller, index, shift);
      overlay.editor_dirty = true;
    }
    sync(&mut overlay);
  });
  let grabbed = overlay.clone();
  window.on_toolbar_grab(move || {
    edit(&grabbed, |editor, _| editor.grab_toolbar());
  });
  let dragged = overlay.clone();
  window.on_toolbar_drag(move |dx, dy| {
    let mut overlay = dragged.borrow_mut();
    let Some(screen) = overlay.screens.get(screen) else {
      return;
    };
    let (sx, sy) = frame_pixels_per_logical(screen);
    let window = &screen.window;
    let position = (
      ((window.get_toolbar_x() + dx) * sx).round() as i32,
      ((window.get_toolbar_y() + dy) * sy).round() as i32,
    );
    if let Some(editor) = &mut overlay.editor {
      editor.place_toolbar(position);
    }
    sync(&mut overlay);
  });
  let hovered = overlay.clone();
  window.on_toolbar_hover(move |index, inside| {
    let mut overlay = hovered.borrow_mut();
    let Overlay {
      editor, controller, ..
    } = &mut *overlay;
    if let Some(editor) = editor {
      editor.toolbar_hover(index, inside);
      // Reaching Redact All Text starts detection, so the click usually finds it done.
      if inside && index == 11 {
        editor.redact_hovered(controller);
      }
    }
    publish_tips(&mut overlay);
  });
  let chosen_color = overlay.clone();
  window.on_color_chosen(move |index| {
    edit(&chosen_color, |editor, controller| {
      if let Ok(index) = usize::try_from(index) {
        editor.choose_color(controller, index);
      }
    });
  });
  let chosen_width = overlay.clone();
  window.on_width_chosen(move |index| {
    edit(&chosen_width, |editor, controller| {
      if let Ok(index) = usize::try_from(index) {
        editor.choose_width(controller, index);
      }
    });
  });
  let chosen_size = overlay.clone();
  window.on_font_size_chosen(move |index| {
    edit(&chosen_size, |editor, controller| {
      if let Ok(index) = usize::try_from(index) {
        editor.choose_font_size(controller, index);
      }
    });
  });
  let style = overlay.clone();
  window.on_text_style_opened(move || {
    edit(&style, |editor, controller| {
      editor.open_text_style(controller)
    });
  });
  let appearance = overlay.clone();
  window.on_appearance_chosen(move |index| {
    edit(&appearance, |editor, controller| {
      if let Ok(index) = usize::try_from(index) {
        editor.choose_text_appearance(controller, index);
      }
    });
  });
  let typed = overlay.clone();
  window.on_text_edited(move |content| {
    edit(&typed, |editor, controller| {
      editor.text_edited(controller, content.to_string());
    });
  });
  let done = overlay.clone();
  window.on_text_done(move |commit| {
    edit(&done, |editor, _| editor.complete_text(commit));
  });
  let wheel = overlay.clone();
  window.on_wheel(move |delta| {
    let mut overlay = wheel.borrow_mut();
    // Slint reports a wheel notch as 60 logical pixels; the lens counts 120 per notch.
    let taken = overlay.magnifier.wheel((delta * 2.0).round() as i32);
    if taken {
      sync(&mut overlay);
    }
    taken
  });
}

/// Runs `change` on the editor, then repaints.
fn edit(
  overlay: &Rc<RefCell<Overlay>>,
  change: impl FnOnce(&mut LinuxEditor, &SelectionControllerState),
) {
  let mut overlay = overlay.borrow_mut();
  let Overlay {
    editor, controller, ..
  } = &mut *overlay;
  if let Some(editor) = editor {
    change(editor, controller);
    overlay.editor_dirty = true;
  }
  sync(&mut overlay);
}

/// The Color Picker's keys, as on Windows. Linux cannot move the pointer itself, so a nudge moves
/// the marked pixel, and the next pointer movement takes over again.
fn pick_pressed(overlay: &Rc<RefCell<Overlay>>, vk: u32) {
  if vk == VK_SHIFT {
    overlay.borrow_mut().controller.modifiers.shift = true;
    return;
  }
  let shift = overlay.borrow().controller.modifiers.shift;
  match pick_key(vk, shift) {
    Some(PickKey::Pick) => {
      let selection = {
        let overlay = overlay.borrow();
        let controller = &overlay.controller;
        picked_pixel(controller.cursor_pos, controller.width, controller.height)
      };
      let picked = picked(&overlay.borrow(), selection);
      finish(overlay, Ok(Some(picked)));
    },
    Some(PickKey::Cancel) => finish(overlay, Ok(None)),
    Some(PickKey::Nudge(dx, dy)) => {
      let mut overlay = overlay.borrow_mut();
      let controller = &mut overlay.controller;
      let max_x = f64::from((controller.width - 1).max(0));
      let max_y = f64::from((controller.height - 1).max(0));
      controller.cursor_pos = (
        (controller.cursor_pos.0 + f64::from(dx)).clamp(0.0, max_x),
        (controller.cursor_pos.1 + f64::from(dy)).clamp(0.0, max_y),
      );
      sync(&mut overlay);
    },
    None => {},
  }
}

/// A left press: the editor first, then the selection, as the Windows overlay routes it.
fn press(overlay: &mut Overlay, position: (f64, f64)) {
  if overlay.hint.active() {
    overlay.hint.dismiss(std::time::Instant::now(), true);
  }
  let Overlay {
    editor, controller, ..
  } = overlay;
  if let Some(editor) = editor.as_mut() {
    editor.sync_crop(controller);
  }
  if editor.is_some() && controller.interaction.is_confirmed_idle() {
    controller.cursor_pos = position;
  } else {
    update_selection_pointer(controller, position);
  }
  if editor
    .as_mut()
    .is_some_and(|editor| editor.pointer_down(controller))
  {
    return;
  }
  let was_editing = editor.is_some() && is_confirmed(controller);
  begin_selection_gesture(controller);
  if !is_confirmed(controller)
    && let Some(editor) = editor.as_mut()
  {
    if was_editing {
      // Selecting again from the editor keeps the drawings and lands back in it.
      controller.hold_on_release = true;
      editor.reselect();
    } else {
      editor.clear();
    }
  }
}

/// A right click, as the Windows overlay routes it: the editor cancels the drawing being made or
/// deletes the one under the pointer; otherwise a confirmed crop and its drawings are dropped and
/// picking starts again.
fn secondary_click(overlay: &mut Overlay, position: (f64, f64)) {
  let Overlay {
    editor, controller, ..
  } = overlay;
  let Some(editor) = editor.as_mut() else {
    return;
  };
  if controller.interaction.is_confirmed_idle() {
    controller.cursor_pos = position;
    if editor.secondary_click(controller) {
      return;
    }
  }
  if is_confirmed(controller) {
    editor.clear();
    reset_selection_to_idle(controller);
    update_selection_pointer(controller, position);
  }
}

/// A left release: the editor's gesture ends, or the selection may confirm.
fn release(overlay: &mut Overlay, position: (f64, f64)) -> Option<Selection> {
  let Overlay {
    editor, controller, ..
  } = overlay;
  if editor.is_some() && controller.interaction.is_confirmed_idle() {
    controller.cursor_pos = position;
  } else {
    update_selection_pointer(controller, position);
  }
  if editor
    .as_mut()
    .is_some_and(|editor| editor.pointer_up(controller))
  {
    return None;
  }
  match finish_selection_gesture(controller) {
    SelectionMouseUpOutcome::Confirm(selection) => Some(selection),
    SelectionMouseUpOutcome::None => None,
  }
}

/// A key: the editor first, then Backspace clears the drawings, then the selection.
fn key(overlay: &mut Overlay, vk: u32, ctrl: bool, alt: bool, repeat: bool) -> SelectionKeyOutcome {
  let Overlay {
    editor, controller, ..
  } = overlay;
  if let Some(editor) = editor.as_mut() {
    editor.sync_crop(controller);
    if editor.keydown(controller, vk, ctrl, alt) {
      return SelectionKeyOutcome::None;
    }
  }
  // `M` alone toggles the lens once per press, as on Windows; the editor took its keys first.
  if vk == VK_M && !ctrl {
    if !repeat {
      overlay.magnifier.toggle();
    }
    return SelectionKeyOutcome::None;
  }
  if vk == VK_BACK
    && let Some(editor) = editor.as_mut()
  {
    editor.clear();
  }
  let outcome = selection_keydown(controller, vk, || {});
  if matches!(outcome, SelectionKeyOutcome::None)
    && matches!(vk, VK_SHIFT | VK_MENU)
    && let Some(editor) = editor.as_mut()
  {
    editor.modifiers_changed(controller);
  }
  outcome
}

fn is_confirmed(controller: &SelectionControllerState) -> bool {
  matches!(
    controller.interaction,
    SelectionInteraction::Confirmed { .. }
  )
}

/// F3 in the editor pins the confirmed selection, drawings included, instead of saving it, as on
/// Windows: the editor sees the key first, then the selection confirms as Enter would.
fn pin_pressed(overlay: &Rc<RefCell<Overlay>>, ctrl: bool, alt: bool) {
  let outcome = {
    let mut overlay = overlay.borrow_mut();
    let Overlay {
      editor, controller, ..
    } = &mut *overlay;
    match editor.as_mut() {
      Some(editor) => {
        editor.sync_crop(controller);
        if editor.keydown(controller, VK_F3, ctrl, alt) {
          SelectionKeyOutcome::None
        } else {
          selection_keydown(controller, VK_RETURN, || {})
        }
      },
      None => SelectionKeyOutcome::None,
    }
  };
  if let SelectionKeyOutcome::Confirm(selection) = outcome {
    let picked = AnnotatedSelection {
      pin: true,
      ..picked(&overlay.borrow(), selection)
    };
    finish(overlay, Ok(Some(picked)));
  } else {
    let mut overlay = overlay.borrow_mut();
    overlay.editor_dirty |= overlay.editor.is_some();
    sync(&mut overlay);
  }
}

/// The confirmed selection with the editor's drawings.
fn picked(overlay: &Overlay, mut selection: Selection) -> AnnotatedSelection {
  let controller = &overlay.controller;
  selection.source_app = crate::overlay::core::window_snapshot::source_app_at_selection_center(
    &controller.window_snapshot,
    &selection,
    controller.vd_offset_x,
    controller.vd_offset_y,
  );
  AnnotatedSelection {
    selection,
    annotations: overlay
      .editor
      .as_ref()
      .map(LinuxEditor::annotations)
      .unwrap_or_default(),
    pin: false,
  }
}

/// A window position as a frame position, clamped to the frame. The window draws on a stage
/// spanning the whole frame, so only its scale is needed.
fn frame_point(overlay: &Overlay, screen: usize, x: f32, y: f32) -> Option<(f64, f64)> {
  let scale = overlay.screens.get(screen).map(frame_pixels_per_logical)?;
  Some(clamp_to_monitor_area(
    f64::from(x * scale.0),
    f64::from(y * scale.1),
    overlay.controller.vd_offset_x,
    overlay.controller.vd_offset_y,
  ))
}

/// Frame pixels per logical window pixel on each axis. The window fills the output it shows, so
/// this is the display scale unless the two disagree.
fn frame_pixels_per_logical(screen: &Screen) -> (f32, f32) {
  let scale = screen.window.window().scale_factor();
  let size = screen.window.window().size();
  let width = screen.bounds.right - screen.bounds.left;
  let height = screen.bounds.bottom - screen.bounds.top;
  if size.width == 0 || size.height == 0 || width <= 0 || height <= 0 {
    return (scale, scale);
  }
  (
    width as f32 * scale / size.width as f32,
    height as f32 * scale / size.height as f32,
  )
}

/// Frame pixels per logical pixel on the output under `point`: the hint pills are sized in that
/// output's logical pixels, so they keep one size at any display scale, as Windows sizes them at
/// the monitor's scaling.
fn hint_zoom(overlay: &Overlay, point: (i32, i32)) -> f32 {
  overlay
    .screens
    .iter()
    .find(|screen| {
      let bounds = screen.bounds;
      point.0 >= bounds.left
        && point.0 < bounds.right
        && point.1 >= bounds.top
        && point.1 < bounds.bottom
    })
    .map(|screen| frame_pixels_per_logical(screen).0)
    .filter(|zoom| zoom.is_finite() && *zoom > 0.0)
    .unwrap_or(1.0)
}

/// The output showing frame `point`, with its display scale; the whole frame across a gap.
fn monitor_at(overlay: &Overlay, point: (i32, i32)) -> (RECT, f32) {
  monitor_and_scale_in(overlay.monitors.iter().copied(), &overlay.controller, point)
}

/// Advances what the controller, lens and hints show, then publishes it to every window, as the
/// Windows overlay paints it: the area being drawn, moved or resized with its dimensions panel,
/// otherwise the snap preview, and on a settled crop the editor's toolbar.
fn sync(overlay: &mut Overlay) {
  // As the Windows overlay does on every paint: a crop adjustment becomes an undo step, and an
  // undone or redone crop moves back at once.
  let Overlay {
    editor, controller, ..
  } = &mut *overlay;
  if let Some(editor) = editor {
    editor.sync_crop(controller);
  }
  if overlay.screens.is_empty() {
    return;
  }
  update_lens(overlay);
  update_hints(overlay);
  for screen in 0..overlay.screens.len() {
    publish(overlay, screen);
  }
  sync_field(overlay);
}

/// Publishes the overlay's state to one window, in that window's logical pixels.
fn publish(overlay: &Overlay, index: usize) {
  let Some(screen) = overlay.screens.get(index) else {
    return;
  };
  let window = &screen.window;
  let controller = &overlay.controller;
  let (sx, sy) = frame_pixels_per_logical(screen);
  // This window's part of the stage, in fractions of the window.
  let bounds = screen.bounds;
  let (columns, rows) = (
    (bounds.right - bounds.left).max(1) as f32,
    (bounds.bottom - bounds.top).max(1) as f32,
  );
  window.set_stage_left(bounds.left as f32 / columns);
  window.set_stage_top(bounds.top as f32 / rows);
  window.set_stage_columns(controller.width as f32 / columns);
  window.set_stage_rows(controller.height as f32 / rows);
  let width = f64::from(controller.width);
  let height = f64::from(controller.height);
  let selection = controller.interaction.get_current_rect(width, height);
  let preview = matches!(
    controller.interaction,
    SelectionInteraction::Idle { .. } | SelectionInteraction::PendingDecision { .. }
  )
  .then(|| controller.snap_anim.get_current_rect())
  .flatten()
  .map(|rect| rect.to_x1y1x2y2());
  let area = selection
    .or(preview)
    .map(|(x1, y1, x2, y2)| (x1 as i32, y1 as i32, x2 as i32, y2 as i32));
  window.set_has_area(area.is_some());
  if let Some((left, top, right, bottom)) = area {
    window.set_clip_x(left);
    window.set_clip_y(top);
    window.set_clip_width(right - left);
    window.set_clip_height(bottom - top);
    window.set_area_x(left as f32 / sx);
    window.set_area_y(top as f32 / sy);
    window.set_area_width((right - left) as f32 / sx);
    window.set_area_height((bottom - top) as f32 / sy);
  }
  let label = selection.map(|(x1, y1, x2, y2)| (x1 as i32, y1 as i32, x2 as i32, y2 as i32));
  window.set_has_label(label.is_some());
  let mut label_panel = None;
  if let Some((left, top, right, bottom)) = label {
    window.set_dimensions(SharedString::from(format_selection_label(
      0,
      0,
      right - left,
      bottom - top,
    )));
    window.set_coordinates(SharedString::from(format_selection_coordinates(
      left + controller.vd_offset_x,
      top + controller.vd_offset_y,
    )));
    let text_width = window
      .get_dimensions_width()
      .max(window.get_coordinates_width())
      .ceil() as i32;
    let logical = |value: i32, scale: f32| (value as f32 / scale).round() as i32;
    let panel = selection_label_rect(
      PanelRect {
        left: logical(left, sx),
        top: logical(top, sy),
        right: logical(right, sx),
        bottom: logical(bottom, sy),
      },
      text_width,
      logical(controller.width, sx),
      logical(controller.height, sy),
    );
    window.set_label_x(panel.left as f32);
    window.set_label_y(panel.top as f32);
    window.set_label_width((panel.right - panel.left) as f32);
    window.set_label_height((panel.bottom - panel.top) as f32);
    label_panel = Some(panel);
  }
  let idle = matches!(controller.overlay_state, OverlayState::Idle);
  let crop_cursor = match cursor_shape_for_hit(selection_hit_for_cursor(controller), idle) {
    CursorShape::Crosshair => 0,
    CursorShape::Move => 1,
    CursorShape::ResizeNwse => 2,
    CursorShape::ResizeNesw => 3,
    CursorShape::ResizeNs => 4,
    CursorShape::ResizeWe => 5,
  };
  let editing = editing(overlay);
  let editor_cursor = overlay
    .editor
    .as_ref()
    .filter(|_| editing)
    .and_then(|editor| editor.cursor(controller));
  window.set_cursor_shape(editor_cursor.unwrap_or(crop_cursor));
  window.set_editing(editing);
  if let (true, Some(editor), Some((left, top, right, bottom))) = (editing, &overlay.editor, area) {
    // The toolbar stays on the output under the crop's center.
    let (output, _) = monitor_at(overlay, ((left + right) / 2, (top + bottom) / 2));
    sync_toolbar(
      window,
      editor,
      &overlay.lang,
      [
        left as f32 / sx,
        top as f32 / sy,
        right as f32 / sx,
        bottom as f32 / sy,
      ],
      [
        output.left as f32 / sx,
        output.top as f32 / sy,
        output.right as f32 / sx,
        output.bottom as f32 / sy,
      ],
      label_panel,
      (sx, sy),
    );
  }
  overlay.magnifier.publish(
    window,
    &overlay.frame,
    controller.width,
    controller.height,
    sx,
  );
  overlay.hint.publish(window, sx);
  overlay.edit_hint.publish(window, sx);
}

/// Sizes both hint pills from their text, as a window measures it.
fn measure_hints(overlay: &mut Overlay) {
  let Some(screen) = overlay.screens.first() else {
    return;
  };
  let window = &screen.window;
  let (scale, _) = frame_pixels_per_logical(screen);
  let width =
    |text: &str| crate::overlay::selection_hint::linux::measure_width(window, text, scale);
  let hint = (!overlay.hint.text().is_empty()).then(|| width(overlay.hint.text()));
  let edit_hint = (!overlay.edit_hint.text().is_empty()).then(|| width(overlay.edit_hint.text()));
  if let Some(width) = hint {
    overlay.hint.set_width(width);
  }
  if let Some(width) = edit_hint {
    overlay.edit_hint.set_width(width);
  }
}

/// Tells the user why a finished gesture did nothing.
fn show_too_small_hint(overlay: &mut Overlay) {
  if !std::mem::take(&mut overlay.controller.rejected_too_small) {
    return;
  }
  let controller = &overlay.controller;
  let pointer = (
    controller.cursor_pos.0.floor() as i32,
    controller.cursor_pos.1.floor() as i32,
  );
  let (monitor, _) = monitor_at(overlay, pointer);
  let lens = overlay.magnifier.lens().map(|lens| lens.rect);
  let zoom = hint_zoom(overlay, pointer);
  overlay.hint.set_zoom(zoom);
  if let Err(error) = overlay
    .hint
    .show(pointer, monitor, lens, std::time::Instant::now(), true)
  {
    tracing::error!(%error, "Selection size message failed");
    overlay.hint.turn_off();
  }
}

/// Advances both hints: the too-small message near the pointer, and the edit hint on the
/// pointer's output clear of the lens and dimensions, once the windows are on screen.
fn update_hints(overlay: &mut Overlay) {
  let now = std::time::Instant::now();
  overlay.hint.update(now, true, overlay.controller.height);
  let controller = &overlay.controller;
  let pointer = (
    controller.cursor_pos.0.floor() as i32,
    controller.cursor_pos.1.floor() as i32,
  );
  let label = crate::overlay::magnifier::selection_rect(controller)
    .map(|rect| selection_label_bounds(rect, controller.width, controller.height));
  let visible = overlay.shown && controller.visible_edit_hint().is_some();
  let output = monitor_at(overlay, pointer).0;
  let lens = overlay.magnifier.lens().map(|lens| lens.rect);
  let zoom = hint_zoom(overlay, pointer);
  overlay.edit_hint.set_zoom(zoom);
  let updated = overlay
    .edit_hint
    .update(visible, pointer, |_| output, &[lens, label], now, true);
  if let Err(error) = updated {
    tracing::error!(%error, "Edit hint failed");
    overlay.edit_hint.turn_off();
  }
}

/// Places the lens for this moment, on the output under its focus.
fn update_lens(overlay: &mut Overlay) {
  let Overlay {
    controller,
    magnifier,
    monitors,
    ..
  } = overlay;
  magnifier.update(
    controller,
    |focus| monitor_and_scale_in(monitors.iter().copied(), controller, focus),
    None,
    std::time::Instant::now(),
    true,
  );
}

/// Advances the toolbar's name tooltip and error details, and shows them when they changed.
fn publish_tips(overlay: &mut Overlay) {
  let now = std::time::Instant::now();
  let animate = overlay.animate;
  let Overlay {
    editor,
    controller,
    lang,
    ..
  } = &mut *overlay;
  let tips = match editor {
    Some(editor) => {
      editor.tick_tips(controller, now, animate);
      (
        editor.tooltip(lang, now),
        editor.error_details(lang, now),
        editor.error_button(),
      )
    },
    None => (None, None, None),
  };
  if tips == overlay.tips {
    return;
  }
  let index = |tip: &Option<Tip>| {
    tip
      .as_ref()
      .and_then(|tip| ACTIONS.iter().position(|action| *action == tip.button))
      .map_or(0, |index| index as i32)
  };
  for screen in &overlay.screens {
    let window = &screen.window;
    window.set_has_tip(tips.0.is_some());
    window.set_tip_index(index(&tips.0));
    window.set_tip_alpha(tips.0.as_ref().map_or(0.0, |tip| tip.alpha));
    window.set_tip_text(SharedString::from(
      tips.0.as_ref().map_or("", |tip| tip.text.as_str()),
    ));
    window.set_has_details(tips.1.is_some());
    window.set_details_index(index(&tips.1));
    window.set_details_alpha(tips.1.as_ref().map_or(0.0, |tip| tip.alpha));
    window.set_details_text(SharedString::from(
      tips.1.as_ref().map_or("", |tip| tip.text.as_str()),
    ));
    window.set_error_action(tips.2.unwrap_or(-1));
  }
  overlay.tips = tips;
}

/// Lays the toolbar out beside the crop, away from its dimensions panel, and publishes the
/// buttons and the open popover.
fn sync_toolbar(
  window: &SelectionOverlay,
  editor: &LinuxEditor,
  lang: &str,
  [left, top, right, bottom]: [f32; 4],
  [min_x, min_y, max_x, max_y]: [f32; 4],
  label: Option<PanelRect>,
  scale: (f32, f32),
) {
  let mut x = GRIP + PANEL_PAD;
  let mut buttons = Vec::with_capacity(ACTIONS.len());
  let mut separators = Vec::new();
  for (position, button) in editor.toolbar().into_iter().enumerate() {
    if position > 0 {
      x += CELL_GAP;
      if GROUP_STARTS.contains(&position) {
        separators.push(x + GROUP_GAP / 2.0 - 0.5);
        x += GROUP_GAP;
      }
    }
    buttons.push(ToolbarButton {
      action: button.action,
      x,
      selected: button.selected,
      disabled: button.disabled,
      open: button.open,
    });
    x += CELL;
  }
  let toolbar_width = x + PANEL_PAD;
  // Below the crop (and below a dimensions panel there), else above, else inside its bottom edge.
  let below_from = label
    .filter(|panel| panel.top as f32 >= bottom)
    .map_or(bottom, |panel| panel.bottom as f32);
  let above_from = label
    .filter(|panel| panel.bottom as f32 <= top)
    .map_or(top, |panel| panel.top as f32);
  let below = below_from + TOOLBAR_GAP;
  let above = above_from - TOOLBAR_GAP - TOOLBAR_HEIGHT;
  let (low, high) = (min_y + EDGE, max_y - EDGE);
  let toolbar_below = below + TOOLBAR_HEIGHT <= high;
  let toolbar_y = if toolbar_below {
    below
  } else if above >= low {
    above
  } else {
    (bottom - TOOLBAR_GAP - TOOLBAR_HEIGHT).clamp(low, (high - TOOLBAR_HEIGHT).max(low))
  };
  let (first, last) = (min_x + EDGE, max_x - EDGE);
  let toolbar_x =
    ((left + right - toolbar_width) / 2.0).clamp(first, (last - toolbar_width).max(first));
  // A dragged toolbar stays where it was put, kept on the output.
  let (toolbar_x, toolbar_y) = match editor.toolbar_position() {
    Some((x, y)) => (
      (x as f32 / scale.0).clamp(min_x, (max_x - toolbar_width).max(min_x)),
      (y as f32 / scale.1).clamp(min_y, (max_y - TOOLBAR_HEIGHT).max(min_y)),
    ),
    None => (toolbar_x, toolbar_y),
  };
  window.set_toolbar_x(toolbar_x);
  window.set_toolbar_y(toolbar_y);
  window.set_toolbar_width(toolbar_width);
  window.set_separators(ModelRc::new(VecModel::from(separators)));
  let (popover_width, popover_height) = editor.popover_size();
  let (popover_width, popover_height) = (popover_width as f32, popover_height as f32);
  window.set_popover_width(popover_width);
  window.set_popover_height(popover_height);
  // A popover opens away from the crop when it fits there.
  let fits_below = toolbar_y + TOOLBAR_HEIGHT + TOOLBAR_GAP + popover_height <= high;
  let fits_above = toolbar_y - TOOLBAR_GAP - popover_height >= low;
  let popover_up = if toolbar_y >= bottom {
    !fits_below && fits_above
  } else {
    fits_above || !fits_below
  };
  window.set_popover_up(popover_up);
  let open = buttons
    .iter()
    .find(|button| button.open)
    .map(|button| button.x);
  window.set_buttons(ModelRc::new(VecModel::from(buttons)));
  window.set_swatch(color(editor.color()));
  window.set_width_label(SharedString::from(editor.width_label()));
  window.set_blur_mode(editor.blur_mode());
  window.set_redacting(editor.redacting());
  window.set_bounds_left(min_x);
  window.set_bounds_top(min_y);
  window.set_bounds_right(max_x);
  window.set_bounds_bottom(max_y);
  window.set_color_index(editor.color_index() as i32);
  window.set_color_open(editor.toolbar().iter().any(|b| b.action == 7 && b.open));
  window.set_width_open(editor.toolbar().iter().any(|b| b.action == 11 && b.open));
  if let Some(button_x) = open {
    window.set_popover_x(
      (toolbar_x + button_x + CELL / 2.0 - popover_width / 2.0)
        .clamp(first, (last - popover_width).max(first)),
    );
    window.set_popover_y(if popover_up {
      toolbar_y - TOOLBAR_GAP - popover_height
    } else {
      toolbar_y + TOOLBAR_HEIGHT + TOOLBAR_GAP
    });
  }
  // Size samples show the painted capture-pixel thickness.
  let rows: Vec<WidthRow> = editor
    .width_rows(lang)
    .into_iter()
    .map(|(painted, label, chosen)| WidthRow {
      thickness: (painted as f32 / scale.1).max(1.0),
      label: SharedString::from(label),
      chosen,
    })
    .collect();
  window.set_width_rows(ModelRc::new(VecModel::from(rows)));
  let strings = crate::i18n::annotations(lang);
  window.set_font_mode(editor.font_mode());
  window.set_text_style_open(editor.text_style_open());
  window.set_text_size(editor.text_size());
  window.set_text_style_label(SharedString::from(strings.text_style));
  window.set_appearance_index(match editor.text_appearance() {
    TextAppearance::Plain => 0,
    TextAppearance::Outline => 1,
    TextAppearance::Background => 2,
  });
  if window.get_font_sizes().row_count() == 0 {
    window.set_font_sizes(ModelRc::new(VecModel::from(FONT_SIZES.to_vec())));
  }
  if window.get_appearances().row_count() == 0 {
    window.set_appearances(ModelRc::new(VecModel::from(
      strings
        .text_appearances
        .iter()
        .map(|label| SharedString::from(*label))
        .collect::<Vec<_>>(),
    )));
  }
}

/// Shows the editor's open text field, or hides it. A newly opened field gets its content and the
/// keys; a closed one gives the keys back to the overlay. Every window shows the field; the keys
/// reach the one the desktop has focused.
fn sync_field(overlay: &mut Overlay) {
  let editor = overlay
    .editor
    .as_ref()
    .filter(|editor| editor.text_editing());
  let Some((editor, field)) = editor.and_then(|editor| Some((editor, editor.text_field()?))) else {
    let closed = overlay.field.take().is_some();
    for screen in &overlay.screens {
      screen.window.set_field_open(false);
      if closed {
        screen.window.invoke_focus_keys();
      }
    }
    return;
  };
  let opened = overlay.field != Some(editor.text_serial());
  for screen in &overlay.screens {
    publish_field(
      &screen.window,
      editor,
      &field,
      opened,
      frame_pixels_per_logical(screen),
    );
  }
  overlay.field = Some(editor.text_serial());
}

fn publish_field(
  window: &SelectionOverlay,
  editor: &LinuxEditor,
  field: &TextField,
  opened: bool,
  (sx, sy): (f32, f32),
) {
  let TextField {
    rect,
    size,
    color: ink,
    contrast,
    appearance,
    extent,
  } = field.clone();
  window.set_field_x(rect.left as f32 / sx);
  window.set_field_y(rect.top as f32 / sy);
  window.set_field_width((rect.right - rect.left) as f32 / sx);
  window.set_field_height((rect.bottom - rect.top) as f32 / sy);
  window.set_field_font_size(size as f32 / sy);
  window.set_field_color(color(ink));
  window.set_field_contrast(color(contrast));
  window.set_field_appearance(match appearance {
    TextAppearance::Plain => 0,
    TextAppearance::Outline => 1,
    TextAppearance::Background => 2,
  });
  window.set_field_extent_width(extent.0 as f32 / sx);
  window.set_field_extent_height(extent.1 as f32 / sy);
  window.set_field_pad(TEXT_BACKGROUND_PADDING / sy);
  if window.get_field_outline().row_count() == 0 {
    window.set_field_outline(ModelRc::new(VecModel::from(
      TEXT_OUTLINE_OFFSETS
        .iter()
        .map(|(x, y)| TextOffset {
          x: x / sx,
          y: y / sy,
        })
        .collect::<Vec<_>>(),
    )));
  }
  window.set_field_open(true);
  if opened {
    window.set_field_content(SharedString::from(
      editor.text_content().unwrap_or_default(),
    ));
    window.invoke_begin_text();
  }
}

/// Repaints the crop with its drawings and the selection chrome, at most once per frame.
fn paint_editor(overlay: &mut Overlay) {
  if overlay.screens.is_empty() {
    return;
  }
  let Some(editor) = overlay.editor.as_ref() else {
    return;
  };
  let controller = &overlay.controller;
  let crop = controller
    .interaction
    .get_current_rect(f64::from(controller.width), f64::from(controller.height))
    .map(|(x1, y1, x2, y2)| Rect {
      x: x1,
      y: y1,
      w: x2 - x1,
      h: y2 - y1,
    });
  let Some(crop) = crop else {
    overlay.painted = None;
    for screen in &overlay.screens {
      screen.window.set_has_preview(false);
      publish_chrome(
        &screen.window,
        &Chrome::default(),
        frame_pixels_per_logical(screen),
      );
    }
    return;
  };
  let key = (
    editor.revision(),
    [
      crop.x.round() as i32,
      crop.y.round() as i32,
      crop.w.round() as i32,
      crop.h.round() as i32,
    ],
    editor.editing_id(),
  );
  // A gesture changes its preview without a new revision, so it always repaints.
  if editor.gesture_active() || overlay.painted != Some(key) {
    let started = std::time::Instant::now();
    let preview = match editor.preview(&overlay.frame, overlay.frame_size, crop) {
      Ok(Some(Preview {
        rgba,
        width,
        height,
      })) => Some(slint::Image::from_rgba8(
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, width, height),
      )),
      Ok(None) => None,
      Err(error) => {
        tracing::error!(%error, "Failed to paint the screenshot editor preview");
        None
      },
    };
    for screen in &overlay.screens {
      if let Some(preview) = &preview {
        screen.window.set_preview(preview.clone());
      }
      screen.window.set_has_preview(preview.is_some());
    }
    tracing::debug!(
      elapsed_us = started.elapsed().as_micros() as u64,
      "screenshot.editor.preview"
    );
    overlay.painted = Some(key);
  }
  let chrome = if editing(overlay) || editor.gesture_active() {
    editor.chrome()
  } else {
    Chrome::default()
  };
  for screen in &overlay.screens {
    publish_chrome(&screen.window, &chrome, frame_pixels_per_logical(screen));
  }
}

fn publish_chrome(window: &SelectionOverlay, chrome: &Chrome, (sx, sy): (f32, f32)) {
  let mut commands = String::new();
  for outline in &chrome.outlines {
    for (index, (x, y)) in outline.iter().enumerate() {
      let verb = if index == 0 { 'M' } else { 'L' };
      commands.push_str(&format!(
        "{verb} {:.2} {:.2} ",
        *x as f32 / sx,
        *y as f32 / sy
      ));
    }
    commands.push_str("Z ");
  }
  window.set_outline_commands(SharedString::from(commands));
  let handles: Vec<EditorHandle> = chrome
    .handles
    .iter()
    .map(|(x, y, kind)| EditorHandle {
      x: *x as f32 / sx,
      y: *y as f32 / sy,
      kind: match kind {
        HandleKind::Edit => 0,
        HandleKind::Accent => 1,
        HandleKind::Rotation => 2,
      },
    })
    .collect();
  if window.get_handles().row_count() != 0 || !handles.is_empty() {
    window.set_handles(ModelRc::new(VecModel::from(handles)));
  }
}

/// Closes the overlay once and answers the caller. The window's callbacks own this overlay and the
/// overlay owns the window; taking the window breaks that cycle. It is dropped on the next turn of
/// the event loop, never inside one of its own callbacks.
fn finish(overlay: &Rc<RefCell<Overlay>>, result: Result<Option<AnnotatedSelection>>) {
  let (screens, reply) = {
    let mut overlay = overlay.borrow_mut();
    overlay.timer.stop();
    (std::mem::take(&mut overlay.screens), overlay.reply.take())
  };
  for screen in &screens {
    if let Err(error) = screen.window.hide() {
      tracing::warn!(%error, "Cannot hide the selection overlay");
    }
  }
  #[cfg(target_os = "macos")]
  if !screens.is_empty() {
    crate::app::platform::return_focus();
  }
  if !screens.is_empty() {
    slint::Timer::single_shot(std::time::Duration::ZERO, move || drop(screens));
  }
  if let Some(reply) = reply
    && reply.send(result).is_err()
  {
    tracing::warn!("Selection overlay caller left before the pick arrived");
  }
}

/// Slint key text to the Windows virtual-key codes the shared controller and editor read. With
/// Ctrl held, some platforms deliver a letter as its control character (Ctrl+Z as U+001A).
fn virtual_key(text: &SharedString, ctrl: bool) -> Option<u32> {
  let mut chars = text.chars();
  let key = chars.next()?;
  if chars.next().is_some() {
    return None;
  }
  let special = [
    (Key::Escape, VK_ESCAPE),
    (Key::Return, VK_RETURN),
    (Key::Backspace, VK_BACK),
    (Key::Delete, VK_DELETE),
    (Key::Shift, VK_SHIFT),
    (Key::ShiftR, VK_SHIFT),
    (Key::Alt, VK_MENU),
    (Key::AltGr, VK_MENU),
    (Key::LeftArrow, VK_LEFT),
    (Key::UpArrow, VK_UP),
    (Key::RightArrow, VK_RIGHT),
    (Key::DownArrow, VK_DOWN),
    (Key::Space, VK_SPACE),
    (Key::F1, VK_F1),
    (Key::F3, VK_F3),
  ]
  .into_iter()
  .find(|(candidate, _)| char::from(*candidate) == key)
  .map(|(_, vk)| vk);
  if special.is_some() {
    return special;
  }
  if key.is_ascii_alphabetic() {
    return Some(u32::from(key.to_ascii_uppercase()));
  }
  if ctrl && ('\u{1}'..='\u{1a}').contains(&key) {
    return Some(u32::from(key) - 1 + u32::from('A'));
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn slint_keys_map_to_the_controller_key_codes() {
    let text = |key: Key| SharedString::from(char::from(key).to_string());
    assert_eq!(virtual_key(&text(Key::Escape), false), Some(VK_ESCAPE));
    assert_eq!(virtual_key(&text(Key::Return), true), Some(VK_RETURN));
    assert_eq!(virtual_key(&text(Key::ShiftR), false), Some(VK_SHIFT));
    assert_eq!(virtual_key(&text(Key::Alt), false), Some(VK_MENU));
    assert_eq!(virtual_key(&text(Key::DownArrow), false), Some(VK_DOWN));
    assert_eq!(virtual_key(&text(Key::Delete), false), Some(VK_DELETE));
    assert_eq!(virtual_key(&SharedString::from("a"), false), Some(0x41));
    assert_eq!(virtual_key(&SharedString::from("Z"), true), Some(0x5A));
    assert_eq!(virtual_key(&SharedString::from("\u{1a}"), true), Some(0x5A));
    assert_eq!(virtual_key(&SharedString::from("\u{1a}"), false), None);
    assert_eq!(virtual_key(&SharedString::from("1"), false), None);
    assert_eq!(virtual_key(&SharedString::from(""), false), None);
    assert_eq!(virtual_key(&SharedString::from("ab"), false), None);
  }

  #[test]
  fn outputs_that_tile_the_frame_get_a_window_each() {
    let rect = |left, top, right, bottom| RECT {
      left,
      top,
      right,
      bottom,
    };
    let named = |name: &str, bounds| (Some(name.to_owned()), bounds, 1.0);
    let two = [
      named("HEADLESS-1", rect(0, 0, 1280, 720)),
      named("HEADLESS-2", rect(1280, 100, 2080, 700)),
    ];
    assert_eq!(
      layout(&two, 2080, 720),
      vec![
        (Some("HEADLESS-1".to_owned()), rect(0, 0, 1280, 720)),
        (Some("HEADLESS-2".to_owned()), rect(1280, 100, 2080, 700)),
      ]
    );
    // A frame the outputs do not tile, one output, or an unnamed one: one window over it all.
    let whole = vec![(None, rect(0, 0, 1360, 768))];
    assert_eq!(layout(&two, 1360, 768), whole);
    assert_eq!(layout(&two[..1], 1360, 768), whole);
    let unnamed = [two[0].clone(), (None, rect(1280, 100, 2080, 700), 1.0)];
    assert_eq!(layout(&unnamed, 1360, 768), whole);
    assert_eq!(layout(&[], 1360, 768), whole);
  }
}
