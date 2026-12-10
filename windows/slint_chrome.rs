/// Attempts at compositor attributes before a window keeps its plain frame until it is next focused.
const COMPOSITOR_ATTEMPTS: u32 = 5;
/// An animating window redraws every frame, so attempts are spaced out.
const COMPOSITOR_RETRY_GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// How far one window's native frame has come. A window without an entry is new.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Frame {
  Ready,
  /// The compositor refused its attributes; the window works with a plain frame meanwhile.
  Plain {
    attempts: u32,
    last: std::time::Instant,
  },
}

/// Whether a redraw at `now` should configure the frame.
fn frame_due(frame: Option<Frame>, now: std::time::Instant) -> bool {
  match frame {
    None => true,
    Some(Frame::Ready) => false,
    Some(Frame::Plain { attempts, last }) => {
      attempts < COMPOSITOR_ATTEMPTS && now.saturating_duration_since(last) >= COMPOSITOR_RETRY_GAP
    },
  }
}

/// The frame state after one more refused attempt.
fn frame_refused(frame: Option<Frame>, now: std::time::Instant) -> Frame {
  let attempts = match frame {
    Some(Frame::Plain { attempts, .. }) => attempts.saturating_add(1),
    _ => 1,
  };
  Frame::Plain {
    attempts,
    last: now,
  }
}

pub struct ChromeHandler {
  frames: std::collections::HashMap<slint::winit_030::winit::window::WindowId, Frame>,
  failure: std::rc::Rc<std::cell::RefCell<Option<String>>>,
}

impl ChromeHandler {
  pub fn new(failure: std::rc::Rc<std::cell::RefCell<Option<String>>>) -> Self {
    Self {
      frames: std::collections::HashMap::new(),
      failure,
    }
  }
}

impl slint::winit_030::CustomApplicationHandler for ChromeHandler {
  fn window_event(
    &mut self,
    event_loop: &slint::winit_030::winit::event_loop::ActiveEventLoop,
    window_id: slint::winit_030::winit::window::WindowId,
    winit_window: Option<&slint::winit_030::winit::window::Window>,
    _slint_window: Option<&slint::Window>,
    event: &slint::winit_030::winit::event::WindowEvent,
  ) -> slint::winit_030::EventResult {
    use slint::winit_030::{EventResult, winit::event::WindowEvent};
    if matches!(
      event,
      WindowEvent::ScaleFactorChanged { .. } | WindowEvent::Destroyed
    ) {
      self.frames.remove(&window_id);
    }
    // Coming back to a window that kept its plain frame gives the compositor a fresh chance.
    if matches!(event, WindowEvent::Focused(true))
      && matches!(self.frames.get(&window_id), Some(Frame::Plain { .. }))
    {
      self.frames.remove(&window_id);
    }
    let now = std::time::Instant::now();
    let frame = self.frames.get(&window_id).copied();
    if matches!(event, WindowEvent::RedrawRequested)
      && frame_due(frame, now)
      && let Some(window) = winit_window
      && !window.is_decorated()
    {
      // Slint's startup sizing has now created the native window. Apply frame
      // attributes once before paint, and again after DPI changes. No sleeps,
      // polling loops or cross-thread HWND access are involved.
      match configure_chrome(window) {
        Ok(None) => {
          self.frames.insert(window_id, Frame::Ready);
        },
        // Rounded corners, border and shadow are cosmetic, and the compositor can be briefly
        // unavailable (a graphics driver reset), so this never closes the app.
        Ok(Some(error)) => {
          let refused = frame_refused(frame, now);
          tracing::warn!(%error, state = ?refused, "Compositor refused window frame attributes");
          self.frames.insert(window_id, refused);
        },
        Err(error) => {
          *self.failure.borrow_mut() = Some(error.to_string());
          event_loop.exit();
        },
      }
    }
    EventResult::Propagate
  }
}

/// Sets the window's native frame. `Some` carries a compositor error the window can live with.
#[cfg(windows)]
fn configure_chrome(
  window: &slint::winit_030::winit::window::Window,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
  use raw_window_handle::{HasWindowHandle, RawWindowHandle};
  let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
    return Err("Slint did not create a Windows HWND".into());
  };
  configure_hwnd(windows::Win32::Foundation::HWND(
    handle.hwnd.get() as *mut std::ffi::c_void
  ))
}

#[cfg(windows)]
fn configure_hwnd(
  hwnd: windows::Win32::Foundation::HWND,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
  use windows::Win32::{
    Foundation::{SetLastError, WIN32_ERROR},
    UI::WindowsAndMessaging::{
      GWL_STYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
      SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
    },
  };
  // SAFETY: The component is alive and its HWND is only accessed on the Slint
  // owning thread. Styles preserve existing bits.
  unsafe {
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
    if style == 0 {
      return Err(windows::core::Error::from_thread().into());
    }
    SetLastError(WIN32_ERROR(0));
    if SetWindowLongPtrW(hwnd, GWL_STYLE, style | 0x00C40000) == 0 {
      return Err(windows::core::Error::from_thread().into());
    }
    SetWindowPos(
      hwnd,
      None,
      0,
      0,
      0,
      0,
      SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
    )?;
  }
  Ok(
    apply_compositor_attributes(hwnd)
      .err()
      .map(|error| error.to_string()),
  )
}

#[cfg(windows)]
fn apply_compositor_attributes(
  hwnd: windows::Win32::Foundation::HWND,
) -> windows::core::Result<()> {
  use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
  };
  // SAFETY: The HWND is only accessed on its owning thread. Attribute pointers refer to
  // initialized stack values for the duration of each synchronous call.
  unsafe {
    let enabled = 2i32;
    DwmSetWindowAttribute(hwnd, DWMWA_NCRENDERING_POLICY, &enabled as *const _ as _, 4)?;
    let rounded = 2i32;
    if let Err(error) = DwmSetWindowAttribute(
      hwnd,
      DWMWA_WINDOW_CORNER_PREFERENCE,
      &rounded as *const _ as _,
      4,
    ) {
      // These two attributes were introduced in Windows 11. Windows 10
      // intentionally retains square corners; the caller handles other failures.
      if error.code() != windows::core::HRESULT(0x80070057u32 as i32) {
        return Err(error);
      }
      eprintln!(
        "Windows compositor does not support rounded window corners; using square corners."
      );
    }
    let no_border = 0xFFFFFFFEu32;
    if let Err(error) =
      DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &no_border as *const _ as _, 4)
    {
      if error.code() != windows::core::HRESULT(0x80070057u32 as i32) {
        return Err(error);
      }
      eprintln!("Windows compositor does not support window border-color control.");
    }
    let margins = windows::Win32::UI::Controls::MARGINS {
      cxLeftWidth: 1,
      cxRightWidth: 1,
      cyTopHeight: 1,
      cyBottomHeight: 1,
    };
    DwmExtendFrameIntoClientArea(hwnd, &margins)?;
  }
  Ok(())
}

#[cfg(all(test, windows))]
mod quiet_tests {
  use super::*;
  use windows::{Win32::UI::WindowsAndMessaging::*, core::w};
  #[test]
  fn native_chrome_preserves_window_styles_and_never_shows_its_hidden_owner() {
    // SAFETY: thread-owned hidden STATIC fixture, without activation or an event loop.
    let hwnd = unsafe {
      CreateWindowExW(
        WS_EX_NOACTIVATE,
        w!("STATIC"),
        w!(""),
        WS_POPUP,
        0,
        0,
        320,
        240,
        None,
        None,
        None,
        None,
      )
    }
    .unwrap();
    let result = configure_hwnd(hwnd);
    // SAFETY: query and destroy only the fixture's owned hidden HWND.
    unsafe {
      let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
      assert_eq!(style & 0x00C40000, 0x00C40000);
      assert_ne!(style & WS_POPUP.0 as isize, 0);
      assert_ne!(
        GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_NOACTIVATE.0 as isize,
        0
      );
      assert!(!IsWindowVisible(hwnd).as_bool());
      DestroyWindow(hwnd).unwrap();
    }
    assert_eq!(result.unwrap(), None);
    assert!(
      configure_hwnd(hwnd).is_err(),
      "destroyed windows must not be accepted"
    );
  }
}

/// Linux compositors expose no frame attributes for borderless windows; the window keeps the
/// look its Slint content draws.
#[cfg(not(windows))]
pub fn configure_chrome(
  _: &slint::winit_030::winit::window::Window,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
  Ok(None)
}

#[cfg(test)]
mod frame_tests {
  use super::*;

  #[test]
  fn a_refused_frame_retries_spaced_out_and_then_stops() {
    let mut now = std::time::Instant::now();
    let mut frame = None;
    for attempt in 1..=COMPOSITOR_ATTEMPTS {
      assert!(frame_due(frame, now), "attempt {attempt} is due");
      frame = Some(frame_refused(frame, now));
      assert!(!frame_due(frame, now), "the next frame must not retry");
      now += COMPOSITOR_RETRY_GAP;
    }
    assert!(!frame_due(frame, now), "attempts are limited");
  }

  #[test]
  fn a_ready_frame_is_left_alone() {
    let now = std::time::Instant::now();
    assert!(!frame_due(Some(Frame::Ready), now + COMPOSITOR_RETRY_GAP));
  }
}
