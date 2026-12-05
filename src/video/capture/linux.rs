//! Window helpers on Linux. Wayland gives applications no way to ask which window has focus or
//! where another window sits, and the X11 route is not ported yet, so both report "unknown".

pub fn get_foreground_window_handle() -> Option<isize> {
  None
}

pub fn get_window_rect(_window: isize) -> Option<(i32, i32, u32, u32)> {
  None
}
