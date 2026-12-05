use std::sync::Arc;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::HGDIOBJ;
use windows::Win32::Graphics::Gdi::{
  BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap, CreateCompatibleDC,
  CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DeleteDC, DeleteObject, FW_SEMIBOLD, GetDC, HBITMAP,
  HDC, HFONT, InvalidateRect, OUT_DEFAULT_PRECIS, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
  GetSystemMetrics, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SetCursor, ShowWindow,
};

use crate::overlay::core::window_detection::{clamp_to_monitor_area, snapshot_detectable_windows};
use crate::overlay::gdi::bitmap::ScreenshotBitmap;
use crate::overlay::gdi::drawing::{
  draw_cutout, draw_dim_layer, draw_selection_center_guides, draw_selection_label,
};
use crate::overlay::gdi::window::{
  class_name_for_thread, create_selection_window, disable_window_animations, exclude_from_capture,
  register_overlay_class, unregister_overlay_class,
};
pub use crate::overlay::selection::controller::{
  SelectionControllerState, SelectionKeyOutcome, SelectionMouseUpOutcome, VK_ALT, VK_BACK, VK_DOWN,
  VK_ESCAPE, VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
  handle_selection_keyup, reset_selection_to_idle, selection_hit_for_cursor,
  should_invalidate_selection_timer,
};
use crate::overlay::selection::controller::{
  begin_selection_gesture, finish_selection_gesture, selection_keydown, update_selection_pointer,
};
use crate::overlay::selection::cursor_for_hit;
use crate::overlay::selection::{HitResult, SelectionInteraction};
// Names the gesture tests reach through `super::*`.
#[cfg(test)]
use crate::overlay::selection::{OverlayState, Rect};

pub const SNAP_ANIM_TIMER_ID: usize = 1;

unsafe extern "system" {
  fn SetCapture(hwnd: HWND) -> HWND;
  fn ReleaseCapture() -> i32;
}

pub struct SelectionWindowResources {
  pub(crate) border_feedback: crate::overlay::selection_border::Feedback,
  border_chrome: crate::overlay::chrome::Renderer,
  pub(crate) handle_motion: crate::overlay::motion::Motion,
  pub(crate) indicator_motion: crate::overlay::motion::Motion,
  pub(crate) background: crate::overlay::background::Background,
  pub offscreen_dc: HDC,
  pub offscreen_bmp: HBITMAP,
  pub old_offscreen_bmp: HGDIOBJ,
  pub screenshot: Option<ScreenshotBitmap>,
  pub hfont: HFONT,
  chrome: crate::overlay::chrome::Renderer,
  pub rgba_data: Option<Arc<Vec<u8>>>,
  pub rgba_width: u32,
  pub rgba_height: u32,
  pub launch_started_at: Instant,
  pub first_paint_logged: bool,
  pub cursor_clipped: bool,
}

impl SelectionWindowResources {
  pub fn new(width: u32, height: u32, rgba: Arc<Vec<u8>>, launch_started_at: Instant) -> Self {
    Self {
      border_feedback: crate::overlay::selection_border::Feedback::new(),
      border_chrome: crate::overlay::chrome::Renderer::default(),
      handle_motion: crate::overlay::motion::Motion::new(),
      indicator_motion: crate::overlay::motion::Motion::new(),
      background: crate::overlay::background::Background::default(),
      offscreen_dc: HDC::default(),
      offscreen_bmp: HBITMAP::default(),
      old_offscreen_bmp: HGDIOBJ::default(),
      screenshot: None,
      hfont: HFONT::default(),
      chrome: crate::overlay::chrome::Renderer::default(),
      rgba_data: Some(rgba),
      rgba_width: width,
      rgba_height: height,
      launch_started_at,
      first_paint_logged: false,
      cursor_clipped: false,
    }
  }
}

pub struct SharedSelectionOverlayState {
  pub resources: SelectionWindowResources,
  pub controller: SelectionControllerState,
}

impl SharedSelectionOverlayState {
  pub fn new(
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
    vd_offset_x: i32,
    vd_offset_y: i32,
    launch_started_at: Instant,
  ) -> Self {
    Self {
      resources: SelectionWindowResources::new(width, height, rgba, launch_started_at),
      controller: SelectionControllerState::new(width, height, vd_offset_x, vd_offset_y),
    }
  }
}

pub struct SelectionDrawColors {
  pub border: COLORREF,
  pub preview: COLORREF,
}

impl SelectionDrawColors {
  pub const DEFAULT: Self = Self {
    border: COLORREF(0x002F2FD9),
    preview: COLORREF(0x005555FF),
  };
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_selection_overlay_thread<T>(
  thread_name: &str,
  window_title: &'static str,
  width: u32,
  height: u32,
  state: Box<T>,
  wnd_proc: unsafe extern "system" fn(
    windows::Win32::Foundation::HWND,
    u32,
    windows::Win32::Foundation::WPARAM,
    windows::Win32::Foundation::LPARAM,
  ) -> windows::Win32::Foundation::LRESULT,
  run_loop: fn(HWND),
  on_registration_error: fn(Box<T>),
  on_creation_error: fn(Box<T>),
) -> anyhow::Result<()>
where
  T: 'static,
{
  let state_addr = Box::into_raw(state) as usize;

  std::thread::Builder::new()
    .name(thread_name.to_string())
    .spawn(move || {
      let state_ptr = state_addr as *mut T;
      let class_name = class_name_for_thread();

      if let Err(e) = register_overlay_class(&class_name, Some(wnd_proc)) {
        tracing::error!(error = %e, "Failed to register overlay class");
        on_registration_error(unsafe { Box::from_raw(state_ptr) });
        return;
      }

      let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
      let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };

      match create_selection_window(
        &class_name,
        window_title,
        x,
        y,
        width as i32,
        height as i32,
        state_ptr as *mut std::ffi::c_void,
      ) {
        Ok(hwnd) => run_loop(hwnd),
        Err(e) => {
          tracing::error!(error = %e, "Failed to create selection window");
          on_creation_error(unsafe { Box::from_raw(state_ptr) });
        },
      }

      unregister_overlay_class(&class_name);
    })
    .map(|_| ())
    .map_err(|e| {
      // SAFETY: spawn failure means the closure never ran; creator still owns this allocation.
      on_creation_error(unsafe { Box::from_raw(state_addr as *mut T) });
      anyhow::anyhow!("Failed to spawn selection overlay thread: {}", e)
    })
}

pub fn initialize_selection_window(
  shared: &mut SharedSelectionOverlayState,
  hwnd: HWND,
  metrics_prefix: &str,
) -> anyhow::Result<()> {
  initialize_selection_window_with(shared, hwnd, metrics_prefix, |hwnd| {
    disable_window_animations(hwnd);
    exclude_from_capture(hwnd);
    // SAFETY: presentation runs on this live selection window's owner thread.
    unsafe {
      let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    crate::overlay::gdi::window::take_foreground(hwnd);
    crate::overlay::gdi::window::clip_cursor_to(hwnd)
  })
}

fn initialize_selection_window_with(
  shared: &mut SharedSelectionOverlayState,
  hwnd: HWND,
  metrics_prefix: &str,
  present: impl FnOnce(HWND) -> bool,
) -> anyhow::Result<()> {
  shared.controller.overlay_hwnd = Some(hwnd.0 as isize);
  shared.controller.window_snapshot = snapshot_detectable_windows(shared.controller.overlay_hwnd);

  let create_started = Instant::now();
  crate::commands::log_speed_snapshot(
    &format!("{metrics_prefix}.window_created"),
    shared.resources.launch_started_at.elapsed(),
  );

  let rgba_bytes = shared.resources.rgba_width as usize * shared.resources.rgba_height as usize * 4;
  let offscreen_bytes =
    shared.controller.width.max(0) as usize * shared.controller.height.max(0) as usize * 4;
  tracing::info!(
    operation = "selection_overlay_memory",
    metrics_prefix,
    stage = "create_begin",
    rgba_bytes,
    screenshot_width = shared.resources.rgba_width,
    screenshot_height = shared.resources.rgba_height,
    offscreen_bytes,
    offscreen_width = shared.controller.width,
    offscreen_height = shared.controller.height,
    "Selection overlay create begin"
  );

  if let Some(rgba) = shared.resources.rgba_data.take() {
    let bitmap_started = Instant::now();
    let bitmap = ScreenshotBitmap::from_rgba(
      &rgba,
      shared.resources.rgba_width,
      shared.resources.rgba_height,
    )
    .map_err(|e| anyhow::anyhow!("Failed to create ScreenshotBitmap: {e}"))?;
    shared.resources.screenshot = Some(bitmap);
    crate::commands::log_speed_snapshot(
      &format!("{metrics_prefix}.create_bitmap"),
      bitmap_started.elapsed(),
    );
  } else {
    anyhow::bail!("No RGBA data available");
  }

  let offscreen_started = Instant::now();
  let screen_dc = unsafe { GetDC(Some(hwnd)) };
  let offscreen_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
  let offscreen_bmp =
    unsafe { CreateCompatibleBitmap(screen_dc, shared.controller.width, shared.controller.height) };
  unsafe { ReleaseDC(Some(hwnd), screen_dc) };

  if offscreen_dc.is_invalid() || offscreen_bmp.is_invalid() {
    if !offscreen_dc.is_invalid() {
      let _ = unsafe { DeleteDC(offscreen_dc) };
    }
    if !offscreen_bmp.is_invalid() {
      let _ = unsafe { DeleteObject(offscreen_bmp.into()) };
    }
    anyhow::bail!("Failed to create offscreen DC/bitmap");
  }

  let old_offscreen_bmp = unsafe { SelectObject(offscreen_dc, offscreen_bmp.into()) };
  shared.resources.offscreen_dc = offscreen_dc;
  shared.resources.offscreen_bmp = offscreen_bmp;
  shared.resources.old_offscreen_bmp = old_offscreen_bmp;
  crate::commands::log_speed_snapshot(
    &format!("{metrics_prefix}.create_offscreen_surface"),
    offscreen_started.elapsed(),
  );

  let font_started = Instant::now();
  let font_name: Vec<u16> = "Segoe UI"
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();
  shared.resources.hfont = unsafe {
    CreateFontW(
      15,
      0,
      0,
      0,
      FW_SEMIBOLD.0 as i32,
      0,
      0,
      0,
      DEFAULT_CHARSET,
      OUT_DEFAULT_PRECIS,
      CLIP_DEFAULT_PRECIS,
      CLEARTYPE_QUALITY,
      DEFAULT_PITCH.0 as u32,
      windows::core::PCWSTR(font_name.as_ptr()),
    )
  };
  crate::commands::log_speed_snapshot(
    &format!("{metrics_prefix}.create_font"),
    font_started.elapsed(),
  );

  let show_started = Instant::now();
  shared.resources.cursor_clipped = present(hwnd);
  crate::commands::log_speed_snapshot(
    &format!("{metrics_prefix}.show_window"),
    show_started.elapsed(),
  );
  crate::commands::log_speed_snapshot(
    &format!("{metrics_prefix}.create_total"),
    create_started.elapsed(),
  );

  Ok(())
}

pub fn destroy_selection_window(shared: &mut SharedSelectionOverlayState) {
  // Window destruction removes any legacy HWND timer; the precise clock owns its handle.

  unsafe {
    if !shared.resources.offscreen_dc.is_invalid() {
      SelectObject(
        shared.resources.offscreen_dc,
        shared.resources.old_offscreen_bmp,
      );
      if !shared.resources.offscreen_bmp.is_invalid() {
        let _ = DeleteObject(shared.resources.offscreen_bmp.into());
      }
      let _ = DeleteDC(shared.resources.offscreen_dc);
    }
    if !shared.resources.hfont.is_invalid() {
      let _ = DeleteObject(shared.resources.hfont.into());
    }
  }

  if shared.resources.cursor_clipped {
    crate::overlay::gdi::window::release_cursor_clip();
    shared.resources.cursor_clipped = false;
  }
}

pub fn handle_selection_mouse_move(
  controller: &mut SelectionControllerState,
  hwnd: HWND,
  lparam: LPARAM,
) {
  let x = (lparam.0 & 0xFFFF) as i16 as f64;
  let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f64;

  let clamped = clamp_to_monitor_area(x, y, controller.vd_offset_x, controller.vd_offset_y);
  update_selection_pointer(controller, clamped);
  let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

pub fn handle_selection_lbutton_down(controller: &mut SelectionControllerState, hwnd: HWND) {
  begin_selection_gesture(controller);
  unsafe { SetCapture(hwnd) };
  let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

pub fn handle_selection_lbutton_up(
  controller: &mut SelectionControllerState,
  hwnd: HWND,
) -> SelectionMouseUpOutcome {
  unsafe { ReleaseCapture() };
  let outcome = finish_selection_gesture(controller);
  let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
  outcome
}

pub fn handle_selection_keydown(
  controller: &mut SelectionControllerState,
  hwnd: HWND,
  vk: u32,
) -> SelectionKeyOutcome {
  if vk == VK_BACK && !matches!(controller.interaction, SelectionInteraction::Idle { .. }) {
    unsafe {
      SetCursor(Some(cursor_for_hit(HitResult::Outside, true)));
    }
  }
  selection_keydown(controller, vk, || {
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
  })
}

pub fn draw_selection_scene(
  shared: &mut SharedSelectionOverlayState,
  label_font: HFONT,
  colors: SelectionDrawColors,
) {
  draw_selection_scene_with_indicator(shared, label_font, colors, true);
}

pub(crate) fn draw_selection_scene_with_indicator(
  shared: &mut SharedSelectionOverlayState,
  _label_font: HFONT,
  colors: SelectionDrawColors,
  show_indicator: bool,
) {
  shared
    .resources
    .border_feedback
    .update(&shared.controller, show_indicator, Instant::now());
  shared.resources.handle_motion.update(
    shared.controller.interaction.is_confirmed_idle(),
    0,
    None,
    Instant::now(),
  );
  let shot = match &shared.resources.screenshot {
    Some(s) => s,
    None => return,
  };

  if !shared.resources.background.restore(
    shot.dc,
    shared.resources.offscreen_dc,
    shared.controller.width,
    shared.controller.height,
  ) {
    if let Err(e) = unsafe {
      BitBlt(
        shared.resources.offscreen_dc,
        0,
        0,
        shared.controller.width,
        shared.controller.height,
        Some(shot.dc),
        0,
        0,
        SRCCOPY,
      )
    } {
      tracing::warn!(error = %e, "BitBlt failed in selection overlay (screenshot blit)");
    }

    // SAFETY: live offscreen DC belongs to this overlay thread.
    if let Err(error) = unsafe {
      draw_dim_layer(
        shared.resources.offscreen_dc,
        shared.controller.width,
        shared.controller.height,
        160,
      )
    } {
      tracing::warn!(%error, "Selection dim rendering failed");
    }
  }

  let selection_rect = shared.controller.interaction.get_current_rect(
    shared.controller.width as f64,
    shared.controller.height as f64,
  );
  shared.resources.indicator_motion.update(
    show_indicator && selection_rect.is_some(),
    0,
    None,
    Instant::now(),
  );

  if let Some((x1, y1, x2, y2)) = selection_rect {
    let sel_rect = RECT {
      left: x1 as i32,
      top: y1 as i32,
      right: x2 as i32,
      bottom: y2 as i32,
    };

    unsafe {
      if let Err(error) = draw_cutout(shared.resources.offscreen_dc, shot.dc, sel_rect) {
        tracing::warn!(%error, "Selection cutout failed");
      }
      draw_selection_center_guides(shared.resources.offscreen_dc, sel_rect, colors.border);
      let border_visual = shared.resources.border_feedback.visual;
      let accent = COLORREF(
        u32::from(border_visual.accent[0])
          | (u32::from(border_visual.accent[1]) << 8)
          | (u32::from(border_visual.accent[2]) << 16),
      );
      let chrome = crate::overlay::gdi::drawing::draw_selection_chrome_strength(
        shared.resources.offscreen_dc,
        sel_rect,
        accent,
        true,
        f32::from(border_visual.edge_strength) / 255.0,
      );
      if let Err(error) = chrome {
        tracing::warn!(%error, "Selection chrome failed");
      }
      if show_indicator
        && shared.controller.interaction.is_confirmed_idle()
        && let Err(error) = crate::overlay::selection_border::draw_hover(
          &mut shared.resources.border_chrome,
          shared.resources.offscreen_dc,
          sel_rect,
          border_visual,
        )
      {
        tracing::warn!(%error, "Selection handle hover rendering failed");
      }

      if show_indicator
        && let Err(error) = draw_selection_label(
          shared.resources.offscreen_dc,
          &mut shared.resources.chrome,
          sel_rect,
          shared.controller.width,
          shared.controller.height,
          (shared.controller.vd_offset_x, shared.controller.vd_offset_y),
          shared
            .resources
            .indicator_motion
            .toolbar_alpha(Instant::now()),
          shared
            .resources
            .indicator_motion
            .toolbar_offset(Instant::now()),
        )
      {
        tracing::warn!(%error, "Selection dimensions failed");
      }
    }
  }

  if matches!(
    shared.controller.interaction,
    SelectionInteraction::Idle { .. } | SelectionInteraction::PendingDecision { .. }
  ) && let Some(preview) = shared.controller.snap_anim.get_current_rect()
  {
    let preview_rect = RECT {
      left: preview.x as i32,
      top: preview.y as i32,
      right: (preview.x + preview.w) as i32,
      bottom: (preview.y + preview.h) as i32,
    };
    unsafe {
      // The snap target shows undimmed, exactly like a dragged selection.
      if let Err(error) = draw_cutout(shared.resources.offscreen_dc, shot.dc, preview_rect) {
        tracing::warn!(%error, "Snap preview cutout failed");
      }
      let rgb = shared.resources.border_feedback.visual.accent;
      let accent =
        COLORREF(u32::from(rgb[0]) | (u32::from(rgb[1]) << 8) | (u32::from(rgb[2]) << 16));
      if let Err(error) = crate::overlay::gdi::drawing::draw_selection_chrome(
        shared.resources.offscreen_dc,
        preview_rect,
        accent,
        true,
      ) {
        tracing::warn!(%error, "Snap preview chrome failed");
      }
    }
  }
}

#[cfg(test)]
mod interaction_tests;

#[cfg(test)]
mod tests {
  use super::*;

  fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect { x, y, w, h }
  }

  #[test]
  fn each_gesture_honours_the_overlay_minimum() {
    let recording = crate::overlay::selection::RECORDING_MIN_SELECTION_SIZE;
    let small = rect(100.0, 100.0, 20.0, 20.0);
    let confirmed = |minimum: f64, interaction: SelectionInteraction| {
      let mut controller = SelectionControllerState::new(800, 600, 0, 0);
      controller.minimum_size = minimum;
      controller.interaction = interaction;
      matches!(
        finish_selection_gesture(&mut controller),
        SelectionMouseUpOutcome::Confirm(_)
      )
    };
    let drawn = || SelectionInteraction::FreeDraw {
      start: (100.0, 100.0),
      current: (120.0, 120.0),
    };
    let snapped = || SelectionInteraction::PendingDecision {
      press_pos: (110.0, 110.0),
      snapped_window: Some(small),
    };
    assert!(confirmed(MIN_SELECTION_SIZE_FOR_TESTS, drawn()));
    assert!(!confirmed(recording, drawn()));
    assert!(confirmed(MIN_SELECTION_SIZE_FOR_TESTS, snapped()));
    assert!(!confirmed(recording, snapped()));
    // Enter on a held selection (Alt, then resized below the minimum) confirms nothing.
    let mut controller = SelectionControllerState::new(800, 600, 0, 0);
    controller.minimum_size = recording;
    controller.interaction = SelectionInteraction::Confirmed {
      rect: small,
      from_snap: false,
      moving: None,
      resizing: None,
    };
    assert!(matches!(
      handle_selection_keydown(&mut controller, HWND::default(), VK_RETURN),
      SelectionKeyOutcome::None
    ));
    controller.minimum_size = MIN_SELECTION_SIZE_FOR_TESTS;
    assert!(matches!(
      handle_selection_keydown(&mut controller, HWND::default(), VK_RETURN),
      SelectionKeyOutcome::Confirm(_)
    ));
  }

  const MIN_SELECTION_SIZE_FOR_TESTS: f64 = crate::overlay::selection::MIN_SELECTION_SIZE;
}
