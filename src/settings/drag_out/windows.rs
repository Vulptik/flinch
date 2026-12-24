//! The Shell's own drag of a file, as Explorer starts it: its data object for the file, which every
//! drop target reads, and its pointer and picture.

use super::Picture;
use flinch_settings::slint::{self, ComponentHandle, winit_030::WinitWindowAccessor};
use flinch_settings::ui::RecentCapturesWindow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HWND, POINT, SIZE};
use windows::Win32::Graphics::Gdi::{
  BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HBITMAP,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IDataObject};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, IDropSource, OleInitialize, OleUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::{
  GetAsyncKeyState, VIRTUAL_KEY, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
  BHID_DataObject, CLSID_DragDropHelper, IDragSourceHelper, IShellItem,
  SHCreateItemFromParsingName, SHDRAGIMAGE, SHDoDragDrop,
};
use windows::Win32::UI::WindowsAndMessaging::{
  GetSystemMetrics, KillTimer, SM_SWAPBUTTON, SetTimer, USER_TIMER_MINIMUM,
};
use windows::core::HSTRING;

struct Pending {
  window: slint::Weak<RecentCapturesWindow>,
  hwnd: HWND,
  path: PathBuf,
  picture: Option<Picture>,
}

thread_local! { static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) }; }

/// The drag runs its own message loop until the drop, so it starts from a timer: inside the window's
/// own pointer event, winit would hold back every other event, redraws included, until it ended.
pub(super) fn start(
  window: &RecentCapturesWindow,
  path: &Path,
  picture: Option<Picture>,
) -> Result<(), String> {
  let hwnd = native_window(window).ok_or("History has no native window")?;
  PENDING.with(|pending| {
    *pending.borrow_mut() = Some(Pending {
      window: window.as_weak(),
      hwnd,
      path: path.to_owned(),
      picture,
    });
  });
  // SAFETY: a thread timer without a window; its callback runs on this thread and ends it.
  if unsafe { SetTimer(None, 0, USER_TIMER_MINIMUM, Some(run)) } == 0 {
    PENDING.with(|pending| pending.borrow_mut().take());
    return Err(windows::core::Error::from_thread().to_string());
  }
  Ok(())
}

unsafe extern "system" fn run(_: HWND, _: u32, timer: usize, _: u32) {
  // SAFETY: ends the thread timer this callback was called for.
  if let Err(error) = unsafe { KillTimer(None, timer) } {
    tracing::debug!(%error, "Cannot end the drag's start timer");
  }
  let Some(pending) = PENDING.with(|pending| pending.borrow_mut().take()) else {
    return;
  };
  if let Some(window) = pending.window.upgrade() {
    super::release_pointer(&window);
  }
  let result = if button_held() {
    drag(&pending).map_err(|error| error.to_string())
  } else {
    Ok(())
  };
  super::super::recent_window::drag_ended(result);
}

/// The primary button, which Windows can swap; let go before the drag began, nothing is dropped.
fn button_held() -> bool {
  // SAFETY: both only read input state.
  unsafe {
    let button: VIRTUAL_KEY = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
      VK_RBUTTON
    } else {
      VK_LBUTTON
    };
    GetAsyncKeyState(i32::from(button.0)) < 0
  }
}

struct Ole;
impl Ole {
  fn new() -> windows::core::Result<Self> {
    // SAFETY: balanced by `drop` on this thread; repeated initialization is counted.
    unsafe { OleInitialize(None) }?;
    Ok(Self)
  }
}
impl Drop for Ole {
  fn drop(&mut self) {
    // SAFETY: balances the successful OleInitialize of `new`, on the same thread.
    unsafe { OleUninitialize() };
  }
}

fn drag(pending: &Pending) -> windows::core::Result<()> {
  let _ole = Ole::new()?;
  let data = data_object(&pending.path)?;
  if let Some(picture) = &pending.picture
    && let Err(error) = show_picture(&data, picture)
  {
    tracing::debug!(%error, "Dragging without a picture");
  }
  // SAFETY: the window and data object live on this thread through the drag; without a drop source
  // of our own the Shell uses its own, which ends the drag on release or Esc.
  let effect = unsafe {
    SHDoDragDrop(
      Some(pending.hwnd),
      &data,
      None::<&IDropSource>,
      DROPEFFECT_COPY,
    )
  }?;
  tracing::debug!(effect = effect.0, "Capture drag ended");
  Ok(())
}

/// The Shell's data object for a file, with every format Explorer offers for it.
fn data_object(path: &Path) -> windows::core::Result<IDataObject> {
  // The Shell only parses backslashes; a folder in the settings may be written with either.
  let path = HSTRING::from(path.to_string_lossy().replace('/', "\\"));
  // SAFETY: the path outlives the call; both calls return owned interfaces.
  unsafe {
    let item: IShellItem = SHCreateItemFromParsingName(&path, None)?;
    item.BindToHandler(None, &BHID_DataObject)
  }
}

/// Gives the drag the capture's own picture, held near its lower middle.
fn show_picture(data: &IDataObject, picture: &Picture) -> windows::core::Result<()> {
  let bitmap = bitmap(picture)?;
  let image = SHDRAGIMAGE {
    sizeDragImage: SIZE {
      cx: picture.width as i32,
      cy: picture.height as i32,
    },
    ptOffset: POINT {
      x: picture.width as i32 / 2,
      y: picture.height as i32 * 4 / 5,
    },
    hbmpDragImage: bitmap,
    // No color is transparent: the bitmap has alpha.
    crColorKey: windows::Win32::Foundation::COLORREF(u32::MAX),
  };
  // SAFETY: the helper copies the structure and owns the bitmap once it succeeds.
  let given = unsafe {
    CoCreateInstance::<_, IDragSourceHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER)
      .and_then(|helper| helper.InitializeFromBitmap(&image, data))
  };
  if given.is_err() {
    // SAFETY: a refused bitmap is still ours.
    let _ = unsafe { DeleteObject(bitmap.into()) };
  }
  given
}

fn bitmap(picture: &Picture) -> windows::core::Result<HBITMAP> {
  let info = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
      biWidth: picture.width as i32,
      biHeight: -(picture.height as i32),
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..Default::default()
    },
    ..Default::default()
  };
  let pixels = picture.premultiplied_bgra();
  let mut bits = std::ptr::null_mut();
  // SAFETY: a new top-down 32-bit bitmap whose memory holds exactly `pixels.len()` bytes.
  unsafe {
    let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
    std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());
    Ok(bitmap)
  }
}

fn native_window(window: &RecentCapturesWindow) -> Option<HWND> {
  use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
  let handle = window
    .window()
    .with_winit_window(|window| window.window_handle().map(|handle| handle.as_raw()));
  match handle {
    Some(Ok(RawWindowHandle::Win32(handle))) => {
      Some(HWND(handle.hwnd.get() as *mut std::ffi::c_void))
    },
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
  use windows::Win32::System::Ole::{CF_HDROP, ReleaseStgMedium};
  use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

  /// The data a drop target gets, without dragging anything: the file itself, and the picture.
  #[test]
  fn a_drag_offers_the_file_and_takes_a_picture() {
    std::thread::spawn(|| {
      let _ole = Ole::new().unwrap();
      let folder = tempfile::tempdir().unwrap();
      let file = folder.path().join("Capture é 1.png");
      std::fs::write(&file, b"png").unwrap();
      let typed = PathBuf::from(file.to_string_lossy().replace('\\', "/"));
      let data = data_object(&typed).unwrap();
      let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
      };
      let mut name = [0u16; 1024];
      // SAFETY: the medium is released once its single file name has been copied out.
      let length = unsafe {
        let mut medium = data.GetData(&format).unwrap();
        let drop = HDROP(medium.u.hGlobal.0);
        assert_eq!(DragQueryFileW(drop, u32::MAX, None), 1);
        let length = DragQueryFileW(drop, 0, Some(&mut name));
        ReleaseStgMedium(&mut medium);
        length
      };
      let dropped = PathBuf::from(String::from_utf16_lossy(&name[..length as usize]));
      assert_eq!(dropped.file_name(), file.file_name());
      assert_eq!(std::fs::read(dropped).unwrap(), b"png");
      let picture = Picture {
        rgba: [10, 20, 30, 255].repeat(12),
        width: 4,
        height: 3,
      };
      show_picture(&data, &picture).unwrap();
      assert!(data_object(&folder.path().join("missing.png")).is_err());
    })
    .join()
    .unwrap();
  }
}
