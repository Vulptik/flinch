#![windows_subsystem = "windows"]

use flinch_installer::{LANGUAGES, Phase, Screen, State, motion};
use slint::ComponentHandle;
use std::sync::{
  Arc, Mutex,
  atomic::{AtomicBool, AtomicUsize, Ordering},
};

slint::include_modules!();

#[path = "../../../windows/slint_chrome.rs"]
mod chrome;

unsafe extern "C" {
  fn flinch_burn_run(
    callback: unsafe extern "C" fn(*mut std::ffi::c_void, i32, i32, i32),
    context: *mut std::ffi::c_void,
  ) -> i32;
  fn flinch_burn_command(operation: i32) -> i32;
  fn flinch_burn_set_parent(window: *mut std::ffi::c_void) -> i32;
  fn flinch_burn_set_options(scope: i32, folder: *const u16, start_menu: i32, desktop: i32) -> i32;
  fn flinch_burn_set_language(code: *const u16) -> i32;
  fn flinch_burn_log_path(output: *mut u16, capacity: i32) -> i32;
}

struct Shared {
  state: Mutex<State>,
  pending: AtomicBool,
  ui: slint::Weak<InstallerWindow>,
  catalogs: serde_json::Value,
  language: AtomicUsize,
  /// The display language detected at startup; its card is tagged on the Language screen.
  system_language: usize,
  /// A card was picked, so the greeting stops cycling.
  language_picked: AtomicBool,
  /// The language whose copy the window shows; models are rebuilt only when it changes.
  applied_language: AtomicUsize,
  /// `FLINCH_INSTALLER_LANGUAGE` chose the language; nothing saved replaces it.
  language_forced: bool,
  /// The app's language record was written after this run's install or update.
  language_recorded: AtomicBool,
}

/// Release notes for this version, opened by See What's New.
const RELEASE_NOTES: &str = concat!(
  "https://github.com/Vulptik/flinch/releases/tag/v",
  env!("CARGO_PKG_VERSION")
);
const COPIED_FOR: std::time::Duration = std::time::Duration::from_millis(1400);
/// The stage dot pulses at about 15 frames a second, only while Installing shows.
const PULSE_FRAME: std::time::Duration = std::time::Duration::from_millis(66);
const TIP_COUNT: i32 = 4;
const TIP_DWELL: std::time::Duration = std::time::Duration::from_secs(5);
const TIP_FADE_MS: f32 = 380.0;
const GREETING_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1900);
const GREETING_SLIDE_MS: f32 = 450.0;
const FRAME: std::time::Duration = std::time::Duration::from_millis(16);

impl Shared {
  fn copy(&self) -> &serde_json::Value {
    &self.catalogs[LANGUAGES[self.language.load(Ordering::Acquire)]]
  }
}

fn word(copy: &serde_json::Value, key: &str) -> slint::SharedString {
  copy[key]
    .as_str()
    .unwrap_or("Missing installer translation")
    .into()
}

fn model<T: Clone + 'static>(items: Vec<T>) -> slint::ModelRc<T> {
  slint::ModelRc::new(slint::VecModel::from(items))
}

macro_rules! copy_text {
  ($setup:expr, $copy:expr, $($setter:ident => $key:literal),* $(,)?) => {
    $( $setup.$setter(word($copy, $key)); )*
  };
}

fn tip_counter(copy: &serde_json::Value, index: i32) -> slint::SharedString {
  word(copy, "tip_of")
    .replace("{i}", &(index + 1).to_string())
    .replace("{n}", &TIP_COUNT.to_string())
    .into()
}

fn apply_copy(ui: &InstallerWindow, setup: &Setup, shared: &Shared) {
  let language = shared.language.load(Ordering::Acquire);
  if shared.applied_language.swap(language, Ordering::AcqRel) == language {
    return;
  }
  let copy = shared.copy();
  ui.set_window_title(word(copy, "setup"));
  ui.set_minimize_label(word(copy, "minimize"));
  ui.set_window_close_label(word(copy, "close"));
  setup.set_version(env!("CARGO_PKG_VERSION").into());
  copy_text!(setup, copy,
    set_close => "close",
    set_cancel => "cancel",
    set_back => "back",
    set_language => "language",
    set_continue_label => "continue",
    set_scope_heading => "scope_heading",
    set_just_me => "just_me",
    set_everyone => "everyone",
    set_user_scope_hint => "user_scope_hint",
    set_machine_scope_hint => "machine_scope_hint",
    set_no_admin => "no_admin",
    set_admin => "admin",
    set_folder => "folder",
    set_change => "change",
    set_browse => "browse",
    set_install => "install",
    set_all_set => "all_set",
    set_almost_done => "almost_done",
    set_start_menu_label => "start_menu",
    set_desktop_label => "desktop",
    set_tray_line => "tray_line",
    set_restart_line => "restart_line",
    set_start_now => "start_now",
    set_finish => "finish",
    set_retry => "retry",
    set_restart_later => "restart_later",
    set_restart_now => "restart_now",
    set_waiting_admin => "waiting_admin",
    set_waiting_admin_detail => "waiting_admin_detail",
    set_update_heading => "update_heading",
    set_update => "update",
    set_preservation => "preservation",
    set_see_new => "see_new",
    set_maintenance_heading => "maintenance_heading",
    set_repair => "repair",
    set_uninstall => "uninstall",
    set_uninstall_heading => "uninstall_heading",
    set_uninstall_detail => "uninstall_detail",
    set_remove_data_label => "del_settings",
    set_captures_kept => "captures_kept",
    set_details => "details",
    set_copy_details => "copy_details",
    set_copied_label => "copied",
    set_open_log => "open_log",
    set_previous_tip => "previous_tip",
    set_next_tip => "next_tip",
    set_canceling => "canceling",
    set_detecting_heading => "detecting",
    set_cancelling_heading => "cancelling",
    set_cancelled_heading => "cancelled",
  );
  // Small section labels are set in capitals.
  setup.set_shortcuts_caps(word(copy, "shortcuts").to_uppercase().into());
  setup.set_try_now_caps(word(copy, "try_now").to_uppercase().into());
  setup.set_after_restart_caps(word(copy, "after_restart").to_uppercase().into());
  setup.set_language_names(model(
    LANGUAGES
      .map(|locale| word(copy, &format!("language_{locale}")))
      .to_vec(),
  ));
  let each = |key: &str| {
    model(
      LANGUAGES
        .map(|locale| word(&shared.catalogs[locale], key))
        .to_vec(),
    )
  };
  setup.set_greetings(each("greeting"));
  setup.set_choose_texts(each("choose_language"));
  setup.set_system_language_texts(each("windows_language"));
  setup.set_system_language_index(shared.system_language as i32);
  let tip = |name: &str, kind: i32, keys: Vec<slint::SharedString>, label: &str| Tip {
    name: word(copy, name),
    kind,
    keys: model(keys),
    label: if label.is_empty() {
      "".into()
    } else {
      word(copy, label)
    },
  };
  setup.set_tips(model(vec![
    tip(
      "n_shot",
      0,
      vec![word(copy, "key_ctrl"), word(copy, "key_print_screen")],
      "",
    ),
    tip("n_video", 1, Vec::new(), "tray"),
    tip("n_gif", 2, Vec::new(), "settings_hotkeys"),
    tip("n_ocr", 1, Vec::new(), "tray"),
  ]));
  setup.set_tip_counter(tip_counter(copy, setup.get_tip_index()));
}

/// Maintenance runs speak the language this installation's setup saved, unless one was forced
/// or a card was picked.
fn adopt_saved_language(ui: &InstallerWindow, state: &State, shared: &Shared) {
  let Some(index) = state.saved_language else {
    return;
  };
  if shared.language_forced
    || shared.language_picked.load(Ordering::Acquire)
    || shared.language.swap(index, Ordering::AcqRel) == index
  {
    return;
  }
  let setup = ui.global::<Setup>();
  setup.set_language_index(index as i32);
  setup.set_greet_from(index as i32);
  setup.set_greet_to(index as i32);
  setup.set_greet_t(1.0);
}

fn present(ui: &InstallerWindow, state: &State, shared: &Shared) {
  let setup = ui.global::<Setup>();
  // Cancel and Close follow the engine; everything shown follows the paced view.
  setup.set_busy(state.busy());
  let state = &paced(ui, state);
  adopt_saved_language(ui, state, shared);
  let copy = shared.copy();
  apply_copy(ui, &setup, shared);
  let busy = state.busy();
  setup.set_progress(state.progress.clamp(0, 100));
  setup.set_restart(state.restart);
  setup.set_awaiting_permission(state.awaiting_permission);
  setup.set_launch_enabled(!state.restart);
  if state.restart {
    setup.set_launch_app(false);
  }
  if state.existing_scope != 0 {
    setup.set_install_scope(if state.existing_scope == 1 { 1 } else { 0 });
    setup.set_scope_locked(true);
  }
  setup.set_scope_text(word(
    copy,
    if setup.get_install_scope() == 1 {
      "everyone"
    } else {
      "just_me"
    },
  ));
  let progress = state.progress();
  // Repair and uninstall name only the check; their file work has no install stages.
  let maintenance = matches!(state.operation, 4 | 8) && progress.label != "checking";
  setup.set_progress_label(if maintenance {
    "".into()
  } else {
    word(copy, progress.label)
  });
  setup.set_progress_note(
    progress
      .note
      .map_or_else(Default::default, |key| word(copy, key)),
  );
  let stages: Vec<slint::SharedString> = progress.chips.iter().map(|key| word(copy, key)).collect();
  // Pacing shows the screen again every frame; rebuild the chips only when their text changes.
  if !slint::Model::iter(&setup.get_stages()).eq(stages.iter().cloned()) {
    setup.set_stages(model(stages));
  }
  setup.set_stage_index(progress.current as i32);
  let optional = state.optional_step && !busy;
  let shortcuts_failed = optional && state.status < 0;
  setup.set_primary_retry(shortcuts_failed);
  let restart_failed = optional && state.restart_error;
  setup.set_restart_failed(restart_failed);
  setup.set_done_error(if state.launch_error.is_some() {
    word(copy, "launch_failed")
  } else if restart_failed {
    word(copy, "restart_failed")
  } else if shortcuts_failed {
    word(copy, "shortcuts_failed")
  } else {
    "".into()
  });
  setup.set_progress_heading(word(
    copy,
    if state.operation == 4 {
      "uninstalling"
    } else {
      "repairing"
    },
  ));
  setup.set_result_heading(word(
    copy,
    match state.operation {
      4 => "uninstalled",
      8 => "repaired",
      6 if state.updating() => "updated",
      _ => "installed",
    },
  ));
  setup.set_result_launch(state.offers_launch());
  // A pending restart comes first; an uninstall then says what happened to Flinch's data.
  let mut detail = Vec::new();
  if state.restart {
    detail.push(word(copy, "restart"));
  }
  if state.operation == 4 && state.still_installed {
    detail.push(word(copy, "still_installed"));
  } else if state.operation == 4 {
    match state.data_removed {
      Some(true) => detail.push(word(copy, "data_removed")),
      Some(false) => detail.push(word(copy, "data_remove_failed")),
      None if !state.restart => detail.push(word(copy, "preservation")),
      None => {},
    }
  }
  let detail: Vec<&str> = detail.iter().map(slint::SharedString::as_str).collect();
  setup.set_detail(detail.join("\n").into());
  setup.set_failed_heading(word(
    copy,
    match state.operation {
      4 => "uninstall_failed",
      8 => "repair_failed",
      _ => "failed",
    },
  ));
  setup.set_retry_available(state.retryable());
  let (reason, fix) = flinch_installer::failure_lines(state.status);
  setup.set_failed_reason(word(copy, reason));
  setup.set_failed_fix(fix.map_or_else(Default::default, |key| word(copy, key)));
  setup.set_error_code(format!("0x{:08X}", state.status as u32).into());
  setup.set_log_lines(model(
    state
      .log_tail
      .iter()
      .map(|line| line.as_str().into())
      .collect(),
  ));
  setup.set_installed_version(state.installed_version.as_str().into());
  if let Some(screen) = state.screen() {
    ui.invoke_request_screen(screen as i32);
    drive_pulse(ui, screen);
  }
  sync_clip(ui);
}

thread_local! {
  static PULSE: slint::Timer = slint::Timer::default();
  static PACING: std::cell::RefCell<flinch_installer::pacing::Pacing> =
    std::cell::RefCell::default();
  /// Shows the paced view again each frame while it trails the engine.
  static PACE: slint::Timer = slint::Timer::default();
  /// The installer state the pacing frames show; set once the engine connects.
  static PACED: std::cell::RefCell<std::sync::Weak<Shared>> = std::cell::RefCell::default();
  /// The pacing clock's origin.
  static EPOCH: std::time::Instant = std::time::Instant::now();
}

/// The state the window shows: the engine's, holding each installing stage on screen for its
/// minimum. While the view trails the engine, a frame timer shows it again until it catches up.
fn paced(ui: &InstallerWindow, real: &State) -> State {
  let now = EPOCH.with(|epoch| u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX));
  let smooth = !ui.global::<Setup>().get_reduced_motion();
  let (shown, pending) = PACING.with(|pacing| {
    let mut pacing = pacing.borrow_mut();
    let shown = pacing.view(real, now, smooth);
    (shown, pacing.pending())
  });
  PACE.with(|timer| {
    if !pending {
      timer.stop();
    } else if !timer.running() {
      timer.start(slint::TimerMode::Repeated, FRAME, pace_frame);
    }
  });
  shown
}

fn pace_frame() {
  let shared = PACED.with(|shared| shared.borrow().upgrade());
  let Some((shared, ui)) = shared.and_then(|shared| shared.ui.upgrade().map(|ui| (shared, ui)))
  else {
    PACE.with(slint::Timer::stop);
    return;
  };
  // Present a copy: presenting never holds the state lock.
  let state = match shared.state.lock() {
    Ok(state) => state.clone(),
    Err(error) => {
      eprintln!("Installer pacing state unavailable: {error}");
      PACE.with(slint::Timer::stop);
      return;
    },
  };
  present(&ui, &state, &shared);
}

/// Runs the stage dot's pulse while Installing shows with motion on, and stops it otherwise.
fn drive_pulse(ui: &InstallerWindow, screen: Screen) {
  let wanted = screen == Screen::Installing && !ui.global::<Setup>().get_reduced_motion();
  PULSE.with(|timer| {
    if !wanted {
      timer.stop();
      return;
    }
    if timer.running() {
      return;
    }
    let start = std::time::Instant::now();
    let weak = ui.as_weak();
    timer.start(slint::TimerMode::Repeated, PULSE_FRAME, move || {
      let Some(ui) = weak.upgrade() else {
        PULSE.with(slint::Timer::stop);
        return;
      };
      let setup = ui.global::<Setup>();
      if setup.get_screen() != Screen::Installing as i32 {
        PULSE.with(slint::Timer::stop);
        return;
      }
      setup.set_pulse(start.elapsed().as_secs_f32().fract());
    });
  });
}

fn connect_options(ui: &InstallerWindow, shared: &Arc<Shared>) -> Result<(), String> {
  use flinch_installer::options::native;
  let choices = native::load()?;
  let setup = ui.global::<Setup>();
  setup.set_install_scope(if choices.machine { 1 } else { 0 });
  // Windows Installer records the folder with a trailing separator; show it as setup offers it.
  let directory = choices.directory.trim_end_matches('\\');
  let directory = if directory.ends_with(':') {
    choices.directory.as_str()
  } else {
    directory
  };
  setup.set_install_directory(directory.into());
  setup.set_start_menu(choices.start_menu);
  setup.set_desktop_shortcut(choices.desktop);
  setup.set_scope_locked(choices.locked);
  // No recorded installation folder means no Flinch is installed, whatever older setup entry
  // detection finds: such a run is a fresh install.
  match shared.state.lock() {
    Ok(mut state) => state.nothing_installed = !choices.locked,
    Err(error) => return Err(format!("Record the installed Flinch: {error}")),
  }
  let weak = ui.as_weak();
  let copy_scope = shared.clone();
  setup.on_scope_changed(move || {
    if let Some(ui) = weak.upgrade() {
      let setup = ui.global::<Setup>();
      if !setup.get_scope_locked() {
        match native::default_directory(setup.get_install_scope() == 1) {
          Ok(path) => {
            setup.set_install_directory(path.into());
            setup.set_options_error("".into());
          },
          Err(error) => {
            eprintln!("{error}");
            setup.set_options_error(word(copy_scope.copy(), "folder_error"));
          },
        }
      }
    }
  });
  let weak = ui.as_weak();
  let copy_browse = shared.clone();
  setup.on_browse_folder(move || {
    if let Some(ui) = weak.upgrade() {
      let setup = ui.global::<Setup>();
      let result = native_window(&ui)
        .and_then(|parent| native::browse(parent, &word(copy_browse.copy(), "folder")));
      match result {
        Ok(Some(path)) => {
          setup.set_install_directory(path.into());
          setup.set_options_error("".into());
        },
        Ok(None) => {},
        Err(error) => {
          eprintln!("{error}");
          setup.set_options_error(word(copy_browse.copy(), "folder_error"));
        },
      }
    }
  });
  Ok(())
}

fn connect_language(ui: &InstallerWindow, shared: &Arc<Shared>) {
  let setup = ui.global::<Setup>();
  let language = shared.language.load(Ordering::Acquire) as i32;
  setup.set_language_index(language);
  setup.set_greet_from(language);
  setup.set_greet_to(language);
  setup.set_greet_t(1.0);
  let shared = shared.clone();
  setup.on_language_picked(move |index| {
    let Ok(index) = usize::try_from(index) else {
      return;
    };
    if index >= LANGUAGES.len() {
      eprintln!("Invalid installer language index {index}");
      return;
    }
    let Some(ui) = shared.ui.upgrade() else {
      return;
    };
    let setup = ui.global::<Setup>();
    let old_error = setup.get_options_error();
    let error_key = shared.copy().as_object().and_then(|copy| {
      copy
        .iter()
        .find(|(_, value)| value.as_str() == Some(old_error.as_str()))
        .map(|(key, _)| key.clone())
    });
    shared.language.store(index, Ordering::Release);
    shared.language_picked.store(true, Ordering::Release);
    setup.set_language_index(index as i32);
    setup.set_greet_from(index as i32);
    setup.set_greet_to(index as i32);
    setup.set_greet_t(1.0);
    if let Some(key) = error_key {
      setup.set_options_error(word(shared.copy(), &key));
    }
    let snapshot = shared.state.lock().map(|state| state.clone());
    match snapshot {
      Ok(state) => present(&ui, &state, &shared),
      Err(error) => eprintln!("Installer language state unavailable: {error}"),
    }
  });
}

/// The Burn log of this run, recorded by the bridge when the engine started.
fn engine_log_path() -> Option<std::path::PathBuf> {
  use std::os::windows::ffi::OsStringExt;
  let mut buffer = vec![0u16; 2048];
  // SAFETY: the bridge writes at most `capacity` units, terminated, under its own lock.
  let length = unsafe { flinch_burn_log_path(buffer.as_mut_ptr(), buffer.len() as i32) };
  let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
  Some(std::ffi::OsString::from_wide(&buffer[..length]).into())
}

/// Opens a file or web page with its default handler, outside this window.
fn open_external(ui: &InstallerWindow, target: &std::ffi::OsStr) -> Result<(), String> {
  use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{HSTRING, PCWSTR, w},
  };
  let parent = native_window(ui).ok();
  let target = HSTRING::from(target);
  // SAFETY: terminated strings that outlive the call; the shell starts its own handler.
  let result = unsafe {
    ShellExecuteW(
      parent,
      w!("open"),
      &target,
      PCWSTR::null(),
      PCWSTR::null(),
      SW_SHOWNORMAL,
    )
  };
  if result.0 as isize > 32 {
    Ok(())
  } else {
    Err(format!("Open {target}: {}", result.0 as isize))
  }
}

/// Puts plain text on the clipboard.
fn copy_text(ui: &InstallerWindow, text: &str) -> Result<(), String> {
  use windows::Win32::{
    Foundation::{GlobalFree, HANDLE},
    System::{
      DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
      Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
  };
  const UNICODE_TEXT: u32 = 13;
  let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
  let window = native_window(ui)?;
  // SAFETY: the clipboard is opened for this live window and closed on every path; the global
  // block is sized for the terminated text and owned by the clipboard once SetClipboardData
  // succeeds, otherwise freed here.
  unsafe {
    OpenClipboard(Some(window)).map_err(|error| format!("Open the clipboard: {error}"))?;
    let result = (|| -> Result<(), String> {
      EmptyClipboard().map_err(|error| format!("Empty the clipboard: {error}"))?;
      let memory = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)
        .map_err(|error| format!("Allocate clipboard text: {error}"))?;
      let target = GlobalLock(memory).cast::<u16>();
      if target.is_null() {
        let _ = GlobalFree(Some(memory));
        return Err("Lock clipboard text".into());
      }
      std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
      // FALSE with no error only means the block is now unlocked.
      let _ = GlobalUnlock(memory);
      if let Err(error) = SetClipboardData(UNICODE_TEXT, Some(HANDLE(memory.0))) {
        let _ = GlobalFree(Some(memory));
        return Err(format!("Set clipboard text: {error}"));
      }
      Ok(())
    })();
    if let Err(error) = CloseClipboard() {
      eprintln!("Close the clipboard: {error}");
    }
    result
  }
}

/// The failure screen's actions and the update's release notes.
fn connect_failure_hooks(ui: &InstallerWindow, shared: &Arc<Shared>) {
  let setup = ui.global::<Setup>();
  let retry = shared.clone();
  setup.on_retry_requested(move || perform(&retry, 0, Request::Retry));
  let weak = ui.as_weak();
  setup.on_open_log_requested(move || {
    let Some(ui) = weak.upgrade() else {
      return;
    };
    let result = engine_log_path()
      .ok_or_else(|| "The setup log is not available".to_owned())
      .and_then(|path| open_external(&ui, path.as_os_str()));
    if let Err(error) = result {
      eprintln!("{error}");
    }
  });
  let weak = ui.as_weak();
  let copied = std::rc::Rc::new(slint::Timer::default());
  setup.on_copy_details_requested(move || {
    let Some(ui) = weak.upgrade() else {
      return;
    };
    let setup = ui.global::<Setup>();
    let mut text = setup.get_error_code().to_string();
    for line in slint::Model::iter(&setup.get_log_lines()) {
      text.push_str("\r\n");
      text.push_str(&line);
    }
    if let Err(error) = copy_text(&ui, &text) {
      eprintln!("{error}");
      return;
    }
    setup.set_copied(true);
    let view = weak.clone();
    copied.start(slint::TimerMode::SingleShot, COPIED_FOR, move || {
      if let Some(ui) = view.upgrade() {
        ui.global::<Setup>().set_copied(false);
      }
    });
  });
  let weak = ui.as_weak();
  setup.on_see_new_requested(move || {
    if let Some(ui) = weak.upgrade()
      && let Err(error) = open_external(&ui, std::ffi::OsStr::new(RELEASE_NOTES))
    {
      eprintln!("{error}");
    }
  });
}

fn set_tip(ui: &InstallerWindow, shared: &Shared, index: i32) {
  let setup = ui.global::<Setup>();
  let index = index.rem_euclid(TIP_COUNT);
  setup.set_tip_index(index);
  setup.set_tip_counter(tip_counter(shared.copy(), index));
  sync_clip(ui);
}

/// The tip clips, by tip: Screenshot, Video, GIF and Copy Text.
const TIP_CLIPS: [&[u8]; TIP_COUNT as usize] = [
  include_bytes!("../assets/tips/screenshot.webp"),
  include_bytes!("../assets/tips/video.webp"),
  include_bytes!("../assets/tips/gif.webp"),
  include_bytes!("../assets/tips/copy-text.webp"),
];

/// A playing clip, decoded one frame at a time: only its current frame is in memory.
struct Clip {
  decoder: image_webp::WebPDecoder<std::io::Cursor<&'static [u8]>>,
  frame: Vec<u8>,
}

impl Clip {
  fn open(bytes: &'static [u8]) -> Result<Self, String> {
    let decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes))
      .map_err(|error| format!("Open tip clip: {error}"))?;
    let size = decoder
      .output_buffer_size()
      .ok_or("Tip clip frames are too large")?;
    Ok(Self {
      decoder,
      frame: vec![0; size],
    })
  }

  /// The next frame, from the start again after the last, with how long it shows. A still
  /// WebP has no delay.
  fn next(&mut self) -> Result<(slint::Image, Option<std::time::Duration>), String> {
    let delay = if self.decoder.is_animated() {
      let delay = match self.decoder.read_frame(&mut self.frame) {
        Err(image_webp::DecodingError::NoMoreFrames) => {
          self.decoder.reset_animation();
          self.decoder.read_frame(&mut self.frame)
        },
        result => result,
      }
      .map_err(|error| format!("Decode tip clip frame: {error}"))?;
      // Browsers treat delays under 20 ms as 100 ms; never spin faster than a frame.
      Some(std::time::Duration::from_millis(u64::from(if delay < 20 {
        100
      } else {
        delay
      })))
    } else {
      self
        .decoder
        .read_image(&mut self.frame)
        .map_err(|error| format!("Decode tip clip: {error}"))?;
      None
    };
    let (width, height) = self.decoder.dimensions();
    let image = if self.decoder.has_alpha() {
      slint::Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(
        &self.frame,
        width,
        height,
      ))
    } else {
      slint::Image::from_rgb8(slint::SharedPixelBuffer::clone_from_slice(
        &self.frame,
        width,
        height,
      ))
    };
    Ok((image, delay))
  }
}

/// Which tip's clip is showing; `generation` retires frames scheduled for an earlier one.
#[derive(Default)]
struct Player {
  tip: Option<i32>,
  generation: u64,
  clip: Option<Clip>,
}

thread_local! {
  static PLAYER: std::cell::RefCell<Player> = std::cell::RefCell::new(Player::default());
}

/// Plays the current tip's clip while a tip card shows (Installing and Done), and drops it as
/// soon as the tip changes or the card is gone. A clip that cannot be decoded leaves its still.
fn sync_clip(ui: &InstallerWindow) {
  let setup = ui.global::<Setup>();
  let screen = setup.get_screen();
  let tip = setup.get_tip_index();
  let showing = screen == Screen::Installing as i32 || screen == Screen::Done as i32;
  let wanted = usize::try_from(tip)
    .ok()
    .filter(|index| showing && *index < TIP_CLIPS.len());
  let started = PLAYER.with(|player| {
    let mut player = player.borrow_mut();
    let target = wanted.map(|_| tip);
    if player.tip == target {
      return None;
    }
    player.tip = target;
    player.generation += 1;
    player.clip = None;
    let opened = wanted.and_then(|index| match Clip::open(TIP_CLIPS[index]) {
      Ok(clip) => Some(clip),
      Err(error) => {
        eprintln!("{error}; showing the still instead");
        None
      },
    });
    let generation = player.generation;
    player.clip = opened;
    Some(player.clip.is_some().then_some(generation))
  });
  let Some(started) = started else {
    return;
  };
  setup.set_tip_frame_index(-1);
  setup.set_tip_frame(slint::Image::default());
  if let Some(generation) = started {
    advance_clip(ui.as_weak(), generation);
  }
}

/// Shows the clip's next frame and schedules the one after at the clip's own delay. With
/// client-area animation off, the first frame stays.
fn advance_clip(weak: slint::Weak<InstallerWindow>, generation: u64) {
  let Some(ui) = weak.upgrade() else {
    return;
  };
  let setup = ui.global::<Setup>();
  let frame = PLAYER.with(|player| {
    let mut player = player.borrow_mut();
    if player.generation != generation {
      return None;
    }
    let tip = player.tip?;
    let clip = player.clip.as_mut()?;
    Some(clip.next().map(|frame| (tip, frame)))
  });
  match frame {
    None => {},
    Some(Ok((tip, (image, delay)))) => {
      setup.set_tip_frame(image);
      setup.set_tip_frame_index(tip);
      if let Some(delay) = delay
        && !setup.get_reduced_motion()
      {
        slint::Timer::single_shot(delay, move || advance_clip(weak, generation));
      }
    },
    Some(Err(error)) => {
      eprintln!("{error}; showing the still instead");
      PLAYER.with(|player| player.borrow_mut().clip = None);
      setup.set_tip_frame_index(-1);
      setup.set_tip_frame(slint::Image::default());
    },
  }
}

/// Tips advance every five seconds on Installing and Done; hovering the card holds the current
/// one, and the arrows browse and restart the dwell. Each new tip fades in from 35 %.
fn connect_tips(ui: &InstallerWindow, shared: &Arc<Shared>, motion: bool) {
  let dwell = std::rc::Rc::new(slint::Timer::default());
  let fade = std::rc::Rc::new(slint::Timer::default());
  let advance = {
    let weak = ui.as_weak();
    let shared = shared.clone();
    let fade = fade.clone();
    std::rc::Rc::new(move |delta: i32| {
      let Some(ui) = weak.upgrade() else {
        return;
      };
      let setup = ui.global::<Setup>();
      set_tip(&ui, &shared, setup.get_tip_index() + delta);
      if !motion {
        return;
      }
      setup.set_tip_fade(0.35);
      let start = std::time::Instant::now();
      let view = weak.clone();
      let stop = std::rc::Rc::downgrade(&fade);
      fade.start(slint::TimerMode::Repeated, FRAME, move || {
        let t = (start.elapsed().as_secs_f32() * 1000.0 / TIP_FADE_MS).min(1.0);
        if let Some(ui) = view.upgrade() {
          ui.global::<Setup>()
            .set_tip_fade(0.35 + 0.65 * motion::curve(t, 0.0, 0.0, 0.58, 1.0));
        }
        if t >= 1.0
          && let Some(timer) = stop.upgrade()
        {
          timer.stop();
        }
      });
    })
  };
  let weak = ui.as_weak();
  let tick = advance.clone();
  dwell.start(slint::TimerMode::Repeated, TIP_DWELL, move || {
    let Some(ui) = weak.upgrade() else {
      return;
    };
    let screen = ui.global::<Setup>().get_screen();
    let showing = screen == Screen::Installing as i32 || screen == Screen::Done as i32;
    if showing && !ui.get_tip_hover() {
      tick(1);
    }
  });
  // The callback owns the dwell timer, so it lives as long as the window.
  ui.global::<Setup>().on_tip_step(move |delta| {
    advance(delta);
    dwell.restart();
  });
}

/// Until a language is picked, the greeting cycles through every language.
/// It stops for good once a card is picked, or once setup is past the screens that can return
/// to Language.
fn connect_greeting(
  ui: &InstallerWindow,
  shared: &Arc<Shared>,
  motion: bool,
) -> Option<std::rc::Rc<slint::Timer>> {
  if !motion {
    return None;
  }
  let cycle = std::rc::Rc::new(slint::Timer::default());
  let slide = std::rc::Rc::new(slint::Timer::default());
  let weak = ui.as_weak();
  let shared = shared.clone();
  let own = std::rc::Rc::downgrade(&cycle);
  cycle.start(slint::TimerMode::Repeated, GREETING_INTERVAL, move || {
    let Some(ui) = weak.upgrade() else {
      return;
    };
    let setup = ui.global::<Setup>();
    let screen = setup.get_screen();
    let reachable = [Screen::Detecting, Screen::Language, Screen::Setup]
      .iter()
      .any(|candidate| *candidate as i32 == screen);
    if shared.language_picked.load(Ordering::Acquire) || !reachable {
      if let Some(timer) = own.upgrade() {
        timer.stop();
      }
      return;
    }
    if screen != Screen::Language as i32 {
      return;
    }
    let from = setup.get_greet_to();
    setup.set_greet_from(from);
    setup.set_greet_to((from + 1).rem_euclid(LANGUAGES.len() as i32));
    setup.set_greet_t(0.0);
    let start = std::time::Instant::now();
    let view = weak.clone();
    let stop = std::rc::Rc::downgrade(&slide);
    slide.start(slint::TimerMode::Repeated, FRAME, move || {
      let t = (start.elapsed().as_secs_f32() * 1000.0 / GREETING_SLIDE_MS).min(1.0);
      if let Some(ui) = view.upgrade() {
        ui.global::<Setup>()
          .set_greet_t(motion::curve(t, 0.25, 0.1, 0.25, 1.0));
      }
      if t >= 1.0
        && let Some(timer) = stop.upgrade()
      {
        timer.stop();
      }
    });
  });
  Some(cycle)
}

fn set_transition(setup: &Setup, t: f32, shared_elements: bool) {
  setup.set_morph_t(t);
  setup.set_morph_e(motion::transition_ease(t));
  let content = ((t - 0.4) / 0.55).clamp(0.0, 1.0);
  setup.set_morph_in(if shared_elements {
    motion::curve(content, 0.2, 0.8, 0.2, 1.0)
  } else {
    content
  });
}

/// Screen changes: shared elements travel and reshape for 250 ms while the rest cross-fades.
/// Reduced motion is a 160 ms plain fade. Before the window shows, or during the entrance,
/// the screen switches at once.
fn connect_transitions(ui: &InstallerWindow, motion_enabled: bool) {
  let timer = std::rc::Rc::new(slint::Timer::default());
  let weak = ui.as_weak();
  let driver = timer.clone();
  ui.on_request_screen(move |screen| {
    let Some(ui) = weak.upgrade() else {
      return;
    };
    let setup = ui.global::<Setup>();
    let current = setup.get_screen();
    if screen == current {
      return;
    }
    ui.invoke_reset_focus();
    if !ui.get_placement_ready() || ui.get_intro_active() {
      driver.stop();
      setup.set_previous_screen(screen);
      setup.set_screen(screen);
      setup.set_morph_active(false);
      set_transition(&setup, 1.0, motion_enabled);
      return;
    }
    setup.set_previous_screen(current);
    setup.set_screen(screen);
    setup.set_morph_shared(motion_enabled);
    setup.set_reduced_motion(!motion_enabled);
    set_transition(&setup, 0.0, motion_enabled);
    setup.set_morph_active(true);
    let duration = if motion_enabled {
      motion::TRANSITION_MS
    } else {
      motion::REDUCED_TRANSITION_MS
    } as f32;
    let start = std::time::Instant::now();
    let view = weak.clone();
    let stop = std::rc::Rc::downgrade(&driver);
    driver.start(slint::TimerMode::Repeated, FRAME, move || {
      let t = (start.elapsed().as_secs_f32() * 1000.0 / duration).min(1.0);
      if let Some(ui) = view.upgrade() {
        let setup = ui.global::<Setup>();
        set_transition(&setup, t, motion_enabled);
        if t >= 1.0 {
          setup.set_morph_active(false);
        }
      }
      if t >= 1.0
        && let Some(timer) = stop.upgrade()
      {
        timer.stop();
      }
    });
  });
}

fn submit_options(ui: &InstallerWindow, shortcuts: (bool, bool)) -> Result<(), String> {
  let setup = ui.global::<Setup>();
  let folder = setup.get_install_directory();
  flinch_installer::options::validate_directory(&folder)?;
  let wide: Vec<u16> = folder.encode_utf16().chain(Some(0)).collect();
  // SAFETY: all choices are validated; the terminated folder lives through the synchronous copy.
  let status = unsafe {
    flinch_burn_set_options(
      if setup.get_install_scope() == 1 { 1 } else { 2 },
      wide.as_ptr(),
      i32::from(shortcuts.0),
      i32::from(shortcuts.1),
    )
  };
  if status < 0 {
    return Err(format!(
      "Configure installer options: 0x{:08X}",
      status as u32
    ));
  }
  Ok(())
}

unsafe extern "C" fn notify(context: *mut std::ffi::c_void, kind: i32, value: i32, detail: i32) {
  // SAFETY: the engine worker retains this Arc until flinch_burn_run has returned,
  // after the SDK has disconnected every native callback.
  let shared = unsafe { &*(context as *const Arc<Shared>) };
  match shared.state.lock() {
    Ok(mut state) => {
      if let Err(error) = state.apply_event(kind, value, detail) {
        eprintln!("Installer event rejected: {error}");
        state.phase = Phase::Failed;
        state.status = -1;
      }
    },
    Err(error) => {
      eprintln!("Installer state lock failed: {error}");
      return;
    },
  }
  if shared.pending.swap(true, Ordering::AcqRel) {
    return;
  }
  let state = shared.clone();
  if let Err(error) = shared.ui.upgrade_in_event_loop(move |ui| {
    state.pending.store(false, Ordering::Release);
    let mut exit_command = None;
    // Release the presentation lock before native activation, window and engine calls.
    let snapshot = state.state.lock().map(|mut snapshot| {
      let activate = snapshot.take_activation_request();
      (snapshot.clone(), activate)
    });
    match snapshot {
      Ok((snapshot, activate)) => {
        present(&ui, &snapshot, &state);
        after_result(&ui, &state, &snapshot);
        if snapshot.phase == Phase::Closed {
          if let Err(error) = slint::quit_event_loop() {
            eprintln!("Installer UI shutdown failed: {error}");
          }
        } else if snapshot.phase == Phase::Cancelled && snapshot.close_after_cancel {
          exit_command = Some(0);
        } else if snapshot.display {
          let result = (|| -> Result<(), String> {
            match ui.invoke_acquire_instance() {
              1 => {},
              0 => {
                exit_command = Some(0);
                return Ok(());
              },
              _ => return Err("Cannot activate the existing installer instance".into()),
            }
            // The first show takes focus like any app the user just launched.
            let first_show = !ui.get_placement_ready();
            if first_show {
              flinch_installer::placement::center(ui.window())?;
              apply_window_branding(native_window(&ui)?)?;
              ui.set_placement_ready(true);
            }
            ui.show()
              .map_err(|error| format!("Open installer window: {error}"))?;
            let parent = native_window(&ui)?;
            // SAFETY: the visible Slint HWND remains alive until Burn has disconnected.
            let status = unsafe { flinch_burn_set_parent(parent.0) };
            if status < 0 {
              return Err(format!(
                "Register installer parent window: 0x{:08X}",
                status as u32
              ));
            }
            ui.invoke_start_intro();
            if (activate || first_show)
              && let Err(error) = activate_installer(&ui)
            {
              eprintln!("Activate installer window failed: {error}");
            }
            Ok(())
          })();
          if let Err(error) = result {
            eprintln!("Installer window could not open: {error}");
            exit_command = Some(9);
          }
        }
        if let Err(error) = finish_installer(&ui, &state) {
          eprintln!("Finish installer failed: {error}");
        }
      },
      Err(error) => eprintln!("Installer presentation lock failed: {error}"),
    }
    if let Some(command) = exit_command {
      // SAFETY: cancel outside the presentation lock; the bridge validates engine lifetime.
      let status = unsafe { flinch_burn_command(command) };
      if status < 0 {
        eprintln!(
          "Installer display failure cancellation failed: 0x{:08X}",
          status as u32
        );
      }
    }
  }) {
    shared.pending.store(false, Ordering::Release);
    eprintln!("Installer event-loop delivery failed: {error}");
    // SAFETY: the bridge checks engine lifetime and serializes command submission.
    let status = unsafe { flinch_burn_command(9) };
    if status < 0 {
      eprintln!("Installer cancellation failed: 0x{:08X}", status as u32);
    }
  }
}

/// Starts the installed Flinch. The interactive UI stays unelevated when Burn elevates its MSI
/// engine, so the executable starts directly, without a shell or elevation verb.
fn launch_flinch(ui: &InstallerWindow) -> Result<(), String> {
  let folder = ui.global::<Setup>().get_install_directory();
  let executable = std::path::Path::new(folder.as_str()).join("flinch.exe");
  flinch_installer::options::validate_directory(&folder)?;
  std::process::Command::new(&executable)
    .current_dir(folder.as_str())
    .spawn()
    .map(|_| ())
    .map_err(|error| format!("Start {}: {error}", executable.display()))
}

fn finish_installer(ui: &InstallerWindow, shared: &Shared) -> Result<(), String> {
  let action = shared
    .state
    .lock()
    .map_err(|error| format!("Read installer finish state: {error}"))?
    .take_finish_action();
  let Some(launch) = action else {
    return Ok(());
  };
  if launch && let Err(reason) = launch_flinch(ui) {
    let mut state = shared
      .state
      .lock()
      .map_err(|error| format!("Record installer launch failure: {error}"))?;
    state.launch_failed(reason.clone());
    present(ui, &state, shared);
    return Err(reason);
  }
  let restart = shared
    .state
    .lock()
    .map_err(|error| format!("Read installer restart state: {error}"))?
    .restart_requested;
  if restart && let Err(reason) = restart_windows() {
    let mut state = shared
      .state
      .lock()
      .map_err(|error| format!("Record installer restart failure: {error}"))?;
    state.restart_failed();
    present(ui, &state, shared);
    return Err(reason);
  }
  // SAFETY: no transaction remains active; the bridge retains the engine.
  let status = unsafe { flinch_burn_command(0) };
  if status < 0 {
    return Err(format!("Close finished installer: 0x{:08X}", status as u32));
  }
  Ok(())
}

/// Restarts Windows for Restart Now, from this unelevated window: a planned restart for an
/// application installation, which apps can still delay to save their work. Burn's own restart
/// would only run after this window closed, so a failure could not be shown here.
fn restart_windows() -> Result<(), String> {
  use windows::{
    Win32::{
      Foundation::{CloseHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID},
      Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
      },
      System::{
        Shutdown::{
          InitiateShutdownW, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_APPLICATION,
          SHTDN_REASON_MINOR_INSTALLATION, SHUTDOWN_RESTART,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
      },
    },
    core::PCWSTR,
  };
  // SAFETY: this process's own token, closed on every path; the privilege block is local.
  unsafe {
    let mut token = HANDLE::default();
    OpenProcessToken(
      GetCurrentProcess(),
      TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
      &mut token,
    )
    .map_err(|error| format!("Open the setup token: {error}"))?;
    let enabled = (|| -> Result<(), String> {
      let mut luid = LUID::default();
      LookupPrivilegeValueW(PCWSTR::null(), SE_SHUTDOWN_NAME, &mut luid)
        .map_err(|error| format!("Find the restart privilege: {error}"))?;
      let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
          Luid: luid,
          Attributes: SE_PRIVILEGE_ENABLED,
        }],
      };
      AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None)
        .map_err(|error| format!("Enable the restart privilege: {error}"))?;
      if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
        return Err("This account may not restart the computer".into());
      }
      Ok(())
    })();
    if let Err(error) = CloseHandle(token) {
      eprintln!("Close the setup token: {error}");
    }
    enabled?;
    let status = InitiateShutdownW(
      PCWSTR::null(),
      PCWSTR::null(),
      0,
      SHUTDOWN_RESTART,
      SHTDN_REASON_MAJOR_APPLICATION | SHTDN_REASON_MINOR_INSTALLATION | SHTDN_REASON_FLAG_PLANNED,
    );
    if status != 0 {
      return Err(format!("Restart the computer: {status}"));
    }
  }
  Ok(())
}

/// Applies a change to the presentation state and shows it.
fn update_state(ui: &InstallerWindow, shared: &Shared, change: impl FnOnce(&mut State)) {
  match shared.state.lock() {
    Ok(mut state) => {
      change(&mut state);
      present(ui, &state, shared);
    },
    Err(error) => eprintln!("Installer state unavailable: {error}"),
  }
}

/// Work that follows an engine result, on the UI thread: the failure details, the app's language
/// record after an install or update, and Remove All Flinch Data after an uninstall.
fn after_result(ui: &InstallerWindow, shared: &Shared, snapshot: &State) {
  if snapshot.phase == Phase::Failed && !snapshot.optional_step && snapshot.log_tail.is_empty() {
    match engine_log_path().map(|path| flinch_installer::read_log_tail(&path)) {
      Some(Ok(lines)) if !lines.is_empty() => update_state(ui, shared, |state| {
        if state.phase == Phase::Failed && state.log_tail.is_empty() {
          state.log_tail = lines;
        }
      }),
      Some(Err(error)) => eprintln!("Read the setup log: {error}"),
      _ => {},
    }
  }
  if snapshot.phase == Phase::Complete
    && snapshot.operation == 6
    && snapshot.status >= 0
    && !shared.language_recorded.swap(true, Ordering::AcqRel)
  {
    let record = flinch_installer::language_record(
      shared.language.load(Ordering::Acquire),
      shared.system_language,
    );
    if let Err(error) = flinch_installer::data::native::record_language(record) {
      eprintln!("{error}");
    }
  }
  // Burn reports success when another Flinch setup of the same version keeps the app installed
  // ("Will not uninstall package, found dependents"). The app still reads setup's language record
  // until it saves settings of its own, so that record and all data stay. A pending restart may
  // still hold a locked file that goes on reboot: that is a removal. Otherwise setup's language
  // record goes with every interactive uninstall.
  if snapshot.phase == Phase::Complete
    && snapshot.operation == 4
    && snapshot.status >= 0
    && !shared.language_recorded.swap(true, Ordering::AcqRel)
  {
    let folder = ui.global::<Setup>().get_install_directory();
    if !snapshot.restart
      && !folder.is_empty()
      && std::path::Path::new(folder.as_str())
        .join("flinch.exe")
        .is_file()
    {
      update_state(ui, shared, |state| state.still_installed = true);
      return;
    }
    if let Err(error) = flinch_installer::data::native::record_language(None) {
      eprintln!("{error}");
    }
  }
  if snapshot.data_removal_due() {
    let removed = remove_flinch_data();
    update_state(ui, shared, |state| state.data_removed = Some(removed));
  }
}

/// Remove All Flinch Data, after a successful uninstall. Failures are reported, never fatal.
fn remove_flinch_data() -> bool {
  use flinch_installer::data;
  let mut failures = Vec::new();
  match data::native::settings_folder() {
    Ok(folder) => {
      // Without readable settings no capture folder is known; removal still only deletes
      // the app's own file names, never other files or folders.
      let captures = std::fs::read(folder.join("config.json"))
        .map(|bytes| data::capture_folders(&bytes))
        .unwrap_or_default();
      failures.extend(data::remove(&folder, &captures).failures);
      failures.extend(data::remove_temp(&std::env::temp_dir(), &captures).failures);
    },
    Err(error) => failures.push(error),
  }
  failures.extend(data::native::remove_values());
  for failure in &failures {
    eprintln!("Remove Flinch data: {failure}");
  }
  failures.is_empty()
}

/// What started an operation: a screen's button, Restart Now, or Retry on the failure screen.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
  Action,
  RestartNow,
  Retry,
}

/// Runs one UI action: options are submitted before an install, repair, uninstall or shortcut
/// change, then the state reserves the command and the bridge receives it.
fn perform(shared: &Arc<Shared>, operation: i32, request: Request) {
  let Some(ui) = shared.ui.upgrade() else {
    return;
  };
  let setup = ui.global::<Setup>();
  let operation = if request == Request::Retry {
    match shared.state.lock() {
      Ok(state) if state.retryable() => state.operation,
      Ok(_) => return,
      Err(error) => {
        eprintln!("Installer retry state unavailable: {error}");
        return;
      },
    }
  } else {
    operation
  };
  // Close after an update starts Flinch again when Start Now is checked.
  if operation == 0 {
    let offers = match shared.state.lock() {
      Ok(state) => state.offers_launch(),
      Err(error) => {
        eprintln!("Installer close state unavailable: {error}");
        false
      },
    };
    if offers
      && setup.get_launch_app()
      && let Err(reason) = launch_flinch(&ui)
    {
      eprintln!("{reason}");
      setup.set_detail(word(shared.copy(), "update_launch_failed"));
      return;
    }
  }
  let shortcuts = setup.get_start_menu() || setup.get_desktop_shortcut();
  if matches!(operation, 4 | 6 | 8) || (operation == 7 && shortcuts) {
    let request = match shared.state.lock() {
      Ok(state) => state.shortcut_request(
        operation,
        setup.get_start_menu(),
        setup.get_desktop_shortcut(),
      ),
      Err(error) => {
        eprintln!("Installer options state unavailable: {error}");
        return;
      },
    };
    if let Err(error) = submit_options(&ui, request) {
      eprintln!("{error}");
      if operation == 7 {
        setup.set_done_error(word(shared.copy(), "shortcuts_failed"));
        return;
      }
      setup.set_options_error(word(shared.copy(), "folder_invalid"));
      if let Ok(mut state) = shared.state.lock()
        && state.screen() != Some(Screen::Setup)
      {
        state.status = -2147024809;
        state.phase = Phase::Failed;
        present(&ui, &state, shared);
      }
      return;
    }
    setup.set_options_error("".into());
  }
  if operation == 6 {
    // Saved with the bundle, so later updates, repairs and uninstalls use the same language.
    let code: Vec<u16> = LANGUAGES[shared.language.load(Ordering::Acquire)]
      .encode_utf16()
      .chain(Some(0))
      .collect();
    // SAFETY: a terminated language code that lives through the synchronous copy.
    let status = unsafe { flinch_burn_set_language(code.as_ptr()) };
    if status < 0 {
      eprintln!("Save the setup language: 0x{:08X}", status as u32);
    }
  }
  let command = match shared.state.lock() {
    Ok(mut state) => match if request == Request::Retry {
      state.retry()
    } else if request == Request::RestartNow {
      state.restart_now(shortcuts)
    } else if operation == 7 {
      state.finish(shortcuts, setup.get_launch_app())
    } else {
      if operation == 4 && state.removal_confirmation {
        state.remove_data = setup.get_remove_data();
      }
      state.command(operation)
    } {
      Ok(command) => command,
      Err(error) => {
        eprintln!("Installer command rejected: {error}");
        return;
      },
    },
    Err(error) => {
      eprintln!("Installer action state unavailable: {error}");
      return;
    },
  };
  // SAFETY: bridge commands validate the operation and retain the engine outside registry locks.
  let status = command.map_or(0, |operation| unsafe { flinch_burn_command(operation) });
  let snapshot = match shared.state.lock() {
    Ok(mut state) => {
      if status < 0 {
        state.status = status;
        state.phase = Phase::Failed;
      }
      present(&ui, &state, shared);
      Some(state.clone())
    },
    Err(_) => {
      eprintln!("Installer action state unavailable");
      None
    },
  };
  if let Some(snapshot) = snapshot {
    after_result(&ui, shared, &snapshot);
  }
  if let Err(error) = finish_installer(&ui, shared) {
    eprintln!("Finish installer failed: {error}");
  }
}

fn native_window(ui: &InstallerWindow) -> Result<windows::Win32::Foundation::HWND, String> {
  use raw_window_handle::{HasWindowHandle, RawWindowHandle};
  use slint::winit_030::WinitWindowAccessor;
  ui.window()
    .with_winit_window(|window| {
      match window
        .window_handle()
        .map_err(|error| format!("Read installer HWND: {error}"))?
        .as_raw()
      {
        RawWindowHandle::Win32(handle) => {
          Ok(windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut _))
        },
        _ => Err("Installer backend did not create a Win32 window".into()),
      }
    })
    .ok_or("Installer native window is not initialized")?
}

fn apply_window_branding(window: windows::Win32::Foundation::HWND) -> Result<(), String> {
  use windows::{
    Win32::{
      Foundation::{HINSTANCE, LPARAM, WPARAM},
      System::LibraryLoader::GetModuleHandleW,
      UI::{
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        WindowsAndMessaging::{
          ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON,
          SM_CYICON, SM_CYSMICON, SendMessageW, WM_SETICON,
        },
      },
    },
    core::PCWSTR,
  };
  // SAFETY: owner-thread call for the live installer HWND. Resource 1 is the
  // compiled Flinch ICO; LR_SHARED keeps both icons alive for the process.
  unsafe {
    let module =
      GetModuleHandleW(None).map_err(|error| format!("Read installer module: {error}"))?;
    let dpi = GetDpiForWindow(window);
    for (kind, width, height) in [
      (ICON_BIG, SM_CXICON, SM_CYICON),
      (ICON_SMALL, SM_CXSMICON, SM_CYSMICON),
    ] {
      let icon = LoadImageW(
        Some(HINSTANCE(module.0)),
        PCWSTR(std::ptr::without_provenance(1)),
        IMAGE_ICON,
        GetSystemMetricsForDpi(width, dpi),
        GetSystemMetricsForDpi(height, dpi),
        LR_SHARED,
      )
      .map_err(|error| format!("Load Flinch installer icon: {error}"))?;
      SendMessageW(
        window,
        WM_SETICON,
        Some(WPARAM(kind as usize)),
        Some(LPARAM(icon.0 as isize)),
      );
    }
  }
  Ok(())
}

fn connect_instance(ui: &InstallerWindow) {
  use flinch_installer::instance::Instance;
  let owner = std::cell::RefCell::new(None::<Instance>);
  let outcome = std::cell::Cell::new(None::<i32>);
  let weak = ui.as_weak();
  ui.on_acquire_instance(move || {
    if let Some(outcome) = outcome.get() {
      return outcome;
    }
    let existing = weak.clone();
    let result = Instance::acquire_named(
      "io.github.vulptik.flinch.installer",
      move || {
        if let Err(error) = existing.upgrade_in_event_loop(|ui| {
          if let Err(error) = activate_installer(&ui) {
            eprintln!("Activate installer failed: {error}");
          }
        }) {
          eprintln!("Installer activation delivery failed: {error}");
        }
      },
      None,
    );
    let value = match result {
      Ok(Some(instance)) => {
        *owner.borrow_mut() = Some(instance);
        1
      },
      Ok(None) => 0,
      Err(error) => {
        eprintln!("Installer instance activation failed: {error:#}");
        -1
      },
    };
    outcome.set(Some(value));
    value
  });
}

fn activate_installer(ui: &InstallerWindow) -> Result<(), String> {
  ui.window().set_minimized(false);
  ui.show()
    .map_err(|error| format!("Restore installer window: {error}"))?;
  let window = native_window(ui)?;
  // SAFETY: called on the UI owner thread with its live HWND, after user
  // elevation or a secondary process's foreground permission grant.
  if !unsafe { windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(window) }.as_bool() {
    eprintln!("Windows denied installer foreground activation; flashing its taskbar button.");
    // SAFETY: flash only this owned live window; no global input or focus tricks.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::FlashWindow(window, true) };
  }
  Ok(())
}

/// The entrance lands on the current screen's logo: the Language screen's large mark on a fresh
/// install, the header mark everywhere else.
fn apply_intro(ui: &InstallerWindow, elapsed: u64) -> Result<(), String> {
  let target = ui.get_logo_target();
  let dock = if target.present {
    motion::Dock {
      x: target.left,
      y: target.top,
      size: target.w,
    }
  } else {
    motion::HEADER
  };
  let pose = motion::pose_to(elapsed, dock);
  let svg = motion::svg(&pose)?;
  let image = slint::Image::load_from_svg_data(svg.as_bytes())
    .map_err(|error| format!("Installer entrance logo failed: {error}"))?;
  let done = elapsed >= motion::DURATION_MS;
  ui.set_intro_image(image);
  ui.set_logo_padded(true);
  ui.set_logo_x(pose.x);
  ui.set_logo_y(pose.y);
  ui.set_logo_size(pose.size);
  ui.set_intro_opacity(pose.content);
  ui.set_intro_content_y(pose.content_y);
  ui.set_intro_active(!done);
  ui.global::<Setup>().set_intro_complete(done);
  Ok(())
}

fn motion_enabled() -> bool {
  use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
  };
  let mut enabled = windows::core::BOOL(0);
  // SAFETY: this read-only UI-thread query writes one initialized BOOL.
  match unsafe {
    SystemParametersInfoW(
      SPI_GETCLIENTAREAANIMATION,
      0,
      Some((&mut enabled as *mut windows::core::BOOL).cast()),
      SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )
  } {
    Ok(()) => enabled.as_bool(),
    Err(error) => {
      eprintln!("Installer animation preference unavailable; motion disabled: {error}");
      false
    },
  }
}

fn connect_intro(ui: &InstallerWindow, motion_enabled: bool) -> Result<(), String> {
  ui.global::<Setup>().set_reduced_motion(!motion_enabled);
  apply_intro(
    ui,
    if motion_enabled {
      0
    } else {
      motion::DURATION_MS
    },
  )?;
  let started = std::rc::Rc::new(std::cell::Cell::new(false));
  let timer = std::rc::Rc::new(slint::Timer::default());
  let weak = ui.as_weak();
  ui.on_start_intro(move || {
    if started.replace(true) || !motion_enabled {
      return;
    }
    let start = std::time::Instant::now();
    let mut playback = motion::PlaybackClock::default();
    let view = weak.clone();
    let stop = std::rc::Rc::downgrade(&timer);
    timer.start(slint::TimerMode::Repeated, FRAME, move || {
      let Some(ui) = view.upgrade() else {
        if let Some(timer) = stop.upgrade() {
          timer.stop();
        }
        return;
      };
      let elapsed = playback.advance(start.elapsed().as_millis().min(u64::MAX as u128) as u64);
      let failed = if let Err(error) = apply_intro(&ui, elapsed) {
        eprintln!("{error}; entrance stopped and installer controls revealed.");
        ui.set_intro_active(false);
        ui.set_logo_padded(false);
        ui.set_intro_opacity(1.0);
        ui.set_intro_content_y(0.0);
        ui.global::<Setup>().set_intro_complete(true);
        true
      } else {
        false
      };
      if (elapsed >= motion::DURATION_MS || failed)
        && let Some(timer) = stop.upgrade()
      {
        timer.stop();
      }
    });
  });
  Ok(())
}

fn render(
  window: &slint::platform::software_renderer::MinimalSoftwareWindow,
  path: &std::path::Path,
) -> Result<Vec<slint::Rgb8Pixel>, Box<dyn std::error::Error>> {
  const WIDTH: usize = flinch_installer::placement::WIDTH as usize;
  const HEIGHT: usize = flinch_installer::placement::HEIGHT as usize;
  window.request_redraw();
  let mut pixels = vec![slint::Rgb8Pixel::default(); WIDTH * HEIGHT];
  window.draw_if_needed(|renderer| {
    renderer.render(&mut pixels, WIDTH);
  });
  let image: Vec<u8> = pixels
    .iter()
    .flat_map(|pixel| [pixel.r, pixel.g, pixel.b])
    .collect();
  let mut encoder = png::Encoder::new(std::fs::File::create(path)?, WIDTH as u32, HEIGHT as u32);
  encoder.set_color(png::ColorType::Rgb);
  encoder.set_depth(png::BitDepth::Eight);
  encoder.write_header()?.write_image_data(&image)?;
  Ok(pixels)
}

fn preview(
  directory: &std::path::Path,
  locale: &str,
  system: usize,
) -> Result<(), Box<dyn std::error::Error>> {
  use slint::platform::{
    Platform, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
  };
  use std::{cell::Cell, rc::Rc};
  struct Offscreen(Rc<MinimalSoftwareWindow>);
  impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
      Ok(self.0.clone())
    }
  }
  let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
  slint::platform::set_platform(Box::new(Offscreen(window.clone())))?;
  let ui = InstallerWindow::new()?;
  let catalogs: serde_json::Value =
    serde_json::from_str(include_str!("../../../messages/installer-ui.json"))?;
  let initial_language = LANGUAGES
    .iter()
    .position(|candidate| *candidate == locale)
    .ok_or("Missing preview language")?;
  let shared = Arc::new(Shared {
    state: Mutex::new(State::default()),
    pending: AtomicBool::new(false),
    ui: ui.as_weak(),
    catalogs,
    language: AtomicUsize::new(initial_language),
    system_language: system,
    language_picked: AtomicBool::new(false),
    applied_language: AtomicUsize::new(usize::MAX),
    language_forced: true,
    language_recorded: AtomicBool::new(true),
  });
  let setup = ui.global::<Setup>();
  connect_language(&ui, &shared);
  // Offscreen states show at once; transitions are rendered on purpose below.
  let weak = ui.as_weak();
  ui.on_request_screen(move |screen| {
    if let Some(ui) = weak.upgrade() {
      let setup = ui.global::<Setup>();
      setup.set_previous_screen(screen);
      setup.set_screen(screen);
      setup.set_morph_active(false);
    }
  });
  let actions = Rc::new(std::cell::RefCell::new(Vec::new()));
  let sink = actions.clone();
  setup.on_action(move |action| sink.borrow_mut().push(action));
  let counter = |hook: &Rc<Cell<u32>>| {
    let hook = hook.clone();
    move || hook.set(hook.get() + 1)
  };
  let browsed = Rc::new(Cell::new(0));
  let restarts = Rc::new(Cell::new(0));
  let retries = Rc::new(Cell::new(0));
  let logs = Rc::new(Cell::new(0));
  let copies = Rc::new(Cell::new(0));
  let links = Rc::new(Cell::new(0));
  setup.on_browse_folder(counter(&browsed));
  setup.on_restart_now_requested(counter(&restarts));
  setup.on_retry_requested(counter(&retries));
  setup.on_open_log_requested(counter(&logs));
  setup.on_copy_details_requested(counter(&copies));
  setup.on_see_new_requested(counter(&links));
  let tip_shared = shared.clone();
  let tip_view = ui.as_weak();
  setup.on_tip_step(move |delta| {
    if let Some(ui) = tip_view.upgrade() {
      let index = ui.global::<Setup>().get_tip_index();
      set_tip(&ui, &tip_shared, index + delta);
    }
  });
  ui.window().set_size(slint::PhysicalSize::new(
    flinch_installer::placement::WIDTH as u32,
    flinch_installer::placement::HEIGHT as u32,
  ));
  ui.show()?;
  std::fs::create_dir_all(directory)?;
  let click_at = |x: f32, y: f32| {
    let position = slint::LogicalPosition::new(x, y);
    ui.window()
      .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
      position,
      button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
      position,
      button: PointerEventButton::Left,
    });
  };
  let click = |target: MorphBox| -> Result<(), String> {
    if !target.present || target.w <= 0.0 || target.h <= 0.0 {
      return Err("Preview click target is missing".into());
    }
    click_at(target.left + target.w / 2.0, target.top + target.h / 2.0);
    Ok(())
  };
  // Enter on the control a click just focused, as a keyboard user would activate it.
  let enter = || {
    ui.window().dispatch_event(WindowEvent::KeyPressed {
      text: slint::platform::Key::Return.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
      text: slint::platform::Key::Return.into(),
    });
  };
  let leave = || {
    ui.window().dispatch_event(WindowEvent::PointerMoved {
      position: slint::LogicalPosition::new(-1.0, -1.0),
    });
  };
  let user_folder = "C:\\Users\\Test\\AppData\\Local\\Programs\\Flinch";
  for (index, bytes) in TIP_CLIPS.iter().enumerate() {
    let mut clip = Clip::open(bytes)?;
    if !clip.decoder.is_animated() || clip.decoder.num_frames() < 2 {
      return Err(format!("Tip clip {index} is not animated").into());
    }
    // The encoder merges unchanged frames into longer ones; the clip still plays at its own
    // pace: every delay a whole 15 fps step or more, a few seconds per loop, then frame 0 again.
    let mut total = std::time::Duration::ZERO;
    for frame in 0..clip.decoder.num_frames() {
      let (_, delay) = clip.next()?;
      let delay = delay.ok_or("An animated tip clip frame has no delay")?;
      if !(60..=2000).contains(&delay.as_millis()) {
        return Err(format!("Tip clip {index} frame {frame} lasts {delay:?}").into());
      }
      total += delay;
    }
    if !(3000..=10000).contains(&total.as_millis()) {
      return Err(format!("Tip clip {index} loops after {total:?}").into());
    }
    let (_, delay) = clip.next()?;
    if delay.is_none() {
      return Err(format!("Tip clip {index} did not loop").into());
    }
  }
  let log_tail = vec![
    "i301: Applying execute package: FlinchMsi, action: Install".to_owned(),
    "MSI (s): Product: Flinch -- Installation failed. Error 1603.".to_owned(),
    "e000: Error 0x80070643: Failed to install MSI package.".to_owned(),
  ];
  let ready = State {
    phase: Phase::Ready,
    ..Default::default()
  };
  let applying = |operation: i32, progress: i32, stage: i32| State {
    phase: Phase::Applying,
    operation,
    progress,
    stage,
    ..Default::default()
  };
  let fixtures: Vec<(&str, State)> = vec![
    ("detecting", State::default()),
    ("language", ready.clone()),
    (
      "setup",
      State {
        setup_step: true,
        ..ready.clone()
      },
    ),
    (
      "setup-machine",
      State {
        setup_step: true,
        ..ready.clone()
      },
    ),
    (
      "setup-folder",
      State {
        setup_step: true,
        ..ready.clone()
      },
    ),
    ("installing", applying(6, 58, 2)),
    (
      "permission",
      State {
        awaiting_permission: true,
        ..applying(6, 4, 0)
      },
    ),
    (
      "done",
      State {
        phase: Phase::Complete,
        operation: 6,
        progress: 100,
        optional_step: true,
        ..Default::default()
      },
    ),
    (
      "restart",
      State {
        phase: Phase::Complete,
        operation: 6,
        progress: 100,
        optional_step: true,
        restart: true,
        ..Default::default()
      },
    ),
    (
      "restart-failed",
      State {
        phase: Phase::Complete,
        operation: 6,
        progress: 100,
        optional_step: true,
        restart: true,
        restart_error: true,
        ..Default::default()
      },
    ),
    (
      "done-shortcuts-failed",
      State {
        phase: Phase::Failed,
        operation: 7,
        progress: 100,
        optional_step: true,
        status: -2147023293,
        ..Default::default()
      },
    ),
    (
      "done-launch-failed",
      State {
        phase: Phase::Complete,
        operation: 6,
        progress: 100,
        optional_step: true,
        launch_error: Some("Start flinch.exe: access denied".into()),
        ..Default::default()
      },
    ),
    ("shortcuts-progress", applying(7, 58, 2)),
    (
      "update",
      State {
        upgrade: true,
        installed_version: "1.2.1".into(),
        ..ready.clone()
      },
    ),
    (
      "manage",
      State {
        installed: true,
        ..ready.clone()
      },
    ),
    (
      "uninstall",
      State {
        installed: true,
        removal_confirmation: true,
        ..ready.clone()
      },
    ),
    (
      "failed",
      State {
        phase: Phase::Failed,
        operation: 6,
        status: 0x8007_0643_u32 as i32,
        log_tail: log_tail.clone(),
        ..Default::default()
      },
    ),
    (
      "failed-newer",
      State {
        phase: Phase::Failed,
        status: flinch_installer::NEWER_INSTALLED,
        ..Default::default()
      },
    ),
    (
      "failed-denied",
      State {
        phase: Phase::Failed,
        operation: 6,
        upgrade: true,
        status: flinch_installer::DECLINED,
        log_tail: vec![
          "e000: Error 0x800704c7: Failed to elevate.".to_owned(),
          "e000: Error 0x800704c7: Failed to apply.".to_owned(),
        ],
        ..Default::default()
      },
    ),
    (
      "repair-failed",
      State {
        phase: Phase::Failed,
        operation: 8,
        installed: true,
        status: -2147023293,
        ..Default::default()
      },
    ),
    (
      "cancelling",
      State {
        canceling: true,
        ..applying(6, 40, 2)
      },
    ),
    (
      "cancelled",
      State {
        phase: Phase::Cancelled,
        ..Default::default()
      },
    ),
    (
      "repairing",
      State {
        installed: true,
        ..applying(8, 58, 2)
      },
    ),
    (
      "uninstalling",
      State {
        installed: true,
        ..applying(4, 58, 2)
      },
    ),
    (
      "repaired",
      State {
        phase: Phase::Complete,
        operation: 8,
        installed: true,
        progress: 100,
        ..Default::default()
      },
    ),
    (
      "uninstalled",
      State {
        phase: Phase::Complete,
        operation: 4,
        installed: true,
        progress: 100,
        ..Default::default()
      },
    ),
    (
      "uninstalled-data",
      State {
        phase: Phase::Complete,
        operation: 4,
        installed: true,
        progress: 100,
        remove_data: true,
        data_removed: Some(true),
        ..Default::default()
      },
    ),
    (
      "uninstalled-data-failed",
      State {
        phase: Phase::Complete,
        operation: 4,
        installed: true,
        progress: 100,
        restart: true,
        remove_data: true,
        data_removed: Some(false),
        ..Default::default()
      },
    ),
    (
      "updated",
      State {
        phase: Phase::Complete,
        operation: 6,
        upgrade: true,
        progress: 100,
        ..Default::default()
      },
    ),
  ];
  for (name, fixture) in &fixtures {
    let name = *name;
    setup.set_install_scope(i32::from(name == "setup-machine"));
    setup.set_scope_locked(false);
    setup.set_install_directory(
      if name == "setup-machine" {
        "C:\\Program Files\\Flinch"
      } else {
        user_folder
      }
      .into(),
    );
    setup.set_editing_folder(name == "setup-folder");
    setup.set_start_menu(true);
    setup.set_desktop_shortcut(false);
    setup.set_launch_app(true);
    setup.set_remove_data(false);
    setup.set_options_error(if name == "setup-folder" {
      word(shared.copy(), "folder_invalid")
    } else {
      "".into()
    });
    set_tip(
      &ui,
      &shared,
      match name {
        "permission" => 3,
        _ if name.starts_with("done") => 1,
        _ => 0,
      },
    );
    *shared.state.lock().map_err(|error| error.to_string())? = fixture.clone();
    present(&ui, fixture, &shared);
    let expected_screen = fixture.screen().ok_or("Preview fixture has no screen")? as i32;
    let tip_card =
      expected_screen == Screen::Installing as i32 || expected_screen == Screen::Done as i32;
    let clip = setup.get_tip_index() < TIP_CLIPS.len() as i32;
    let expected_frame = if tip_card && clip {
      setup.get_tip_index()
    } else {
      -1
    };
    if setup.get_tip_frame_index() != expected_frame {
      return Err(
        format!(
          "{name} shows tip clip {} instead of {expected_frame}",
          setup.get_tip_frame_index()
        )
        .into(),
      );
    }
    if setup.get_screen() != expected_screen {
      return Err(
        format!(
          "{name} shows screen {} instead of {expected_screen}",
          setup.get_screen()
        )
        .into(),
      );
    }
    // Switching the language keeps every choice and the engine state.
    let directory_before = setup.get_install_directory();
    let scope_before = setup.get_install_scope();
    let menu_before = setup.get_start_menu();
    let desktop_before = setup.get_desktop_shortcut();
    let error_before = setup.get_options_error();
    for (index, locale) in LANGUAGES.iter().enumerate() {
      setup.invoke_language_picked(index as i32);
      let selected = &shared.catalogs[*locale];
      if ui.get_window_title() != word(selected, "setup")
        || setup.get_preservation() != word(selected, "preservation")
        || setup.get_continue_label() != word(selected, "continue")
        || (!error_before.is_empty()
          && setup.get_options_error() != word(selected, "folder_invalid"))
      {
        return Err(format!("Live language switch failed for {name}/{locale}").into());
      }
      if setup.get_install_directory() != directory_before
        || setup.get_install_scope() != scope_before
        || setup.get_start_menu() != menu_before
        || setup.get_desktop_shortcut() != desktop_before
        || setup.get_screen() != expected_screen
        || shared
          .state
          .lock()
          .map_err(|error| error.to_string())?
          .phase
          != fixture.phase
      {
        return Err(format!("Language switch reset installer state on {name}").into());
      }
    }
    setup.invoke_language_picked(initial_language as i32);
    shared.language_picked.store(false, Ordering::Release);
    leave();
    render(&window, &directory.join(format!("{name}.png")))?;
    actions.borrow_mut().clear();
    // Update, Repair and the confirmed Uninstall prompt for permission only for Everyone.
    if matches!(name, "update" | "manage" | "uninstall") {
      for machine in [false, true] {
        setup.set_install_scope(i32::from(machine));
        if ui.get_primary_box().shield != machine {
          return Err(format!("Permission shield is wrong on {name} (everyone: {machine})").into());
        }
      }
      setup.set_install_scope(0);
    }
    let mut keyboard = true;
    match name {
      "language" => {
        let cards = ui.get_language_cards_box();
        let width = (cards.w - 20.0) / 3.0;
        click_at(cards.left + width * 1.5 + 10.0, cards.top + 28.0);
        if shared.language.load(Ordering::Acquire) != 1 || setup.get_language_index() != 1 {
          return Err("Language card selection failed".into());
        }
        if !shared.language_picked.load(Ordering::Acquire) {
          return Err("Picking a language kept the greeting cycling".into());
        }
        setup.invoke_language_picked(initial_language as i32);
        click(ui.get_primary_box())?;
      },
      "setup" | "setup-machine" => {
        if name == "setup" {
          click(ui.get_everyone_box())?;
          if setup.get_install_scope() != 1 {
            return Err("Installer scope selection failed".into());
          }
          setup.set_scope_locked(true);
          click(ui.get_just_me_box())?;
          if setup.get_install_scope() != 1 {
            return Err("Installed scope was editable".into());
          }
          setup.set_scope_locked(false);
          click(ui.get_just_me_box())?;
          if setup.get_install_scope() != 0 {
            return Err("User scope selection failed".into());
          }
          click(ui.get_folder_box())?;
          if !setup.get_editing_folder() {
            return Err("Change did not open the folder field".into());
          }
          click(ui.get_folder_box())?;
          if browsed.get() != 1 {
            return Err("Installer browse action failed".into());
          }
          setup.set_editing_folder(false);
          click(ui.get_secondary_box())?;
          if actions.borrow().as_slice() != [0] {
            return Err("Setup Back failed".into());
          }
          actions.borrow_mut().clear();
        }
        let shield = ui.get_primary_box().shield;
        if shield != (name != "setup") {
          return Err(format!("Install shield is wrong on {name}").into());
        }
        click(ui.get_primary_box())?;
      },
      "setup-folder" => click(ui.get_primary_box())?,
      "installing" | "repairing" | "uninstalling" => {
        if !name.starts_with("installing") && !setup.get_progress_label().is_empty() {
          return Err(format!("Install stage text leaked into {name}").into());
        }
        if name.starts_with("installing") {
          let before = setup.get_tip_index();
          click(ui.get_tip_next_box())?;
          if setup.get_tip_index() != (before + 1).rem_euclid(TIP_COUNT) {
            return Err("Tip arrow failed".into());
          }
          enter();
          if setup.get_tip_index() != (before + 2).rem_euclid(TIP_COUNT) {
            return Err("Next Tip did not answer the keyboard".into());
          }
        }
        click(ui.get_secondary_box())?;
      },
      "permission" | "cancelling" | "detecting" | "shortcuts-progress" => {
        keyboard = false;
        if name == "permission" {
          click(ui.get_secondary_box())?;
          if !actions.borrow().is_empty() {
            return Err("The permission card let clicks reach the screen".into());
          }
        }
      },
      "done" | "done-shortcuts-failed" | "done-launch-failed" => {
        setup.set_start_menu(false);
        setup.set_desktop_shortcut(false);
        click(ui.get_menu_box())?;
        click(ui.get_desktop_box())?;
        if !setup.get_start_menu() || !setup.get_desktop_shortcut() {
          return Err("Post-install shortcut choices failed".into());
        }
        setup.set_launch_app(true);
        click(ui.get_secondary_box())?;
        if setup.get_launch_app() {
          return Err("Start Now could not be cleared".into());
        }
        click(ui.get_secondary_box())?;
        if !setup.get_launch_app() {
          return Err("Start Now could not be checked".into());
        }
        let before = setup.get_tip_index();
        click(ui.get_tip_next_box())?;
        if setup.get_tip_index() != (before + 1).rem_euclid(TIP_COUNT) {
          return Err("Done tip arrow failed".into());
        }
        if !actions.borrow().is_empty() {
          return Err("Done choices submitted an action".into());
        }
        click(ui.get_primary_box())?;
      },
      "restart" => {
        if setup.get_launch_app() {
          return Err("Start Now stayed checked with a restart pending".into());
        }
        click(ui.get_secondary_box())?;
        if actions.borrow().as_slice() != [7] {
          return Err("Restart Later failed".into());
        }
        actions.borrow_mut().clear();
        click(ui.get_primary_box())?;
        if restarts.get() != 1 || !actions.borrow().is_empty() {
          return Err("Restart Now failed".into());
        }
        keyboard = false;
      },
      "update" => {
        click(ui.get_link_box())?;
        if links.get() != 1 {
          return Err("See What's New failed".into());
        }
        enter();
        if links.get() != 2 {
          return Err("See What's New did not answer the keyboard".into());
        }
        click(ui.get_secondary_box())?;
        click(ui.get_primary_box())?;
      },
      "manage" => {
        click(ui.get_leading_box())?;
        click(ui.get_secondary_box())?;
        click(ui.get_primary_box())?;
      },
      "uninstall" => {
        click(ui.get_remove_data_box())?;
        if !setup.get_remove_data() {
          return Err("Remove All Flinch Data could not be checked".into());
        }
        click(ui.get_remove_data_box())?;
        click(ui.get_secondary_box())?;
        click(ui.get_primary_box())?;
      },
      "failed" | "failed-newer" | "failed-denied" | "repair-failed" => {
        let (copied, logged, retried) = (copies.get(), logs.get(), retries.get());
        if setup.get_retry_available() != fixture.retryable() {
          return Err(format!("Retry availability is wrong on {name}").into());
        }
        click(ui.get_copy_box())?;
        enter();
        if copies.get() != copied + 2 {
          return Err(
            format!("Copy Details did not answer the mouse and keyboard on {name}").into(),
          );
        }
        click(ui.get_leading_box())?;
        if fixture.retryable() {
          click(ui.get_secondary_box())?;
        } else if ui.get_secondary_box().present || ui.get_primary_box().label != setup.get_close()
        {
          return Err(format!("{name} offered Retry for a failure it cannot repeat").into());
        }
        click(ui.get_primary_box())?;
        let retried_now = retries.get() - retried;
        if copies.get() == copied
          || logs.get() == logged
          || retried_now != u32::from(fixture.retryable())
        {
          return Err(format!("Failure actions did not reach their hooks on {name}").into());
        }
        let (reason, fix) = flinch_installer::failure_lines(fixture.status);
        if setup.get_failed_reason() != word(shared.copy(), reason)
          || setup.get_failed_fix()
            != fix.map_or_else(Default::default, |key| word(shared.copy(), key))
        {
          return Err(format!("{name} explains the wrong failure").into());
        }
        keyboard = false;
      },
      "restart-failed" => {
        if setup.get_done_error() != word(shared.copy(), "restart_failed")
          || ui.get_primary_box().label != setup.get_restart_now()
        {
          return Err("A failed restart lost Restart Now or its message".into());
        }
        click(ui.get_secondary_box())?;
        if actions.borrow().as_slice() != [7] {
          return Err("Restart Later failed after a failed restart".into());
        }
        actions.borrow_mut().clear();
        let before = restarts.get();
        click(ui.get_primary_box())?;
        if restarts.get() != before + 1 || !actions.borrow().is_empty() {
          return Err("Restart Now was not available again".into());
        }
        keyboard = false;
      },
      "uninstalled-data" | "uninstalled-data-failed" => {
        let key = if name == "uninstalled-data" {
          "data_removed"
        } else {
          "data_remove_failed"
        };
        if !setup
          .get_detail()
          .contains(word(shared.copy(), key).as_str())
        {
          return Err(format!("{name} does not report the data removal").into());
        }
        click(ui.get_primary_box())?;
      },
      _ => click(ui.get_primary_box())?,
    }
    let expected: &[i32] = match name {
      "language" => &[11],
      "setup" | "setup-machine" | "setup-folder" | "update" => {
        if name == "update" {
          &[0, 6]
        } else {
          &[6]
        }
      },
      "installing" | "repairing" | "uninstalling" => &[9],
      "done" | "done-shortcuts-failed" | "done-launch-failed" => &[7],
      "manage" => &[4, 0, 8],
      "uninstall" => &[0, 4],
      "failed" | "failed-newer" | "failed-denied" | "repair-failed" => &[0],
      "permission" | "cancelling" | "detecting" | "shortcuts-progress" | "restart"
      | "restart-failed" => &[],
      _ => &[0],
    };
    if actions.borrow().as_slice() != expected {
      return Err(
        format!(
          "Installer {name} input failed: {:?}, expected {expected:?}",
          actions.borrow()
        )
        .into(),
      );
    }
    if ui.get_keyboard_navigation() {
      return Err("Mouse interaction left keyboard decorations visible".into());
    }
    if keyboard {
      let before = actions.borrow().len();
      let last = actions.borrow().last().copied();
      ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "\n".into() });
      ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: "\n".into() });
      if actions.borrow().len() != before + 1 || actions.borrow().last().copied() != last {
        return Err(format!("Installer {name} keyboard activation failed").into());
      }
      if !ui.get_keyboard_navigation() {
        return Err("Keyboard navigation highlight was disabled".into());
      }
    }
    actions.borrow_mut().clear();
    click_at(flinch_installer::placement::WIDTH as f32 - 16.0, 16.0);
    let close_operation = if fixture.busy() { 9 } else { 10 };
    if actions.borrow().as_slice() != [close_operation] {
      return Err(format!("Installer {name} window close action failed").into());
    }
    leave();
    let pixels = render(&window, &directory.join(format!("{name}-after-input.png")))?;
    std::fs::remove_file(directory.join(format!("{name}-after-input.png")))?;
    let corner = pixels[8 * flinch_installer::placement::WIDTH as usize + 648];
    if name != "permission" && (corner.r, corner.g, corner.b) != (17, 17, 19) {
      return Err(format!("Mouse click left a visible focus border on {name}").into());
    }
    ui.global::<InstallerInteraction>().set_keyboard_mode(false);
  }
  // A fast install's completion keeps Installing up while its stages catch up: Cancel is off
  // and closing the window closes instead of cancelling.
  let running = State {
    display: true,
    ..applying(6, 40, 2)
  };
  let mut complete = running.clone();
  complete.apply_event(5, 0, 0)?;
  present(&ui, &running, &shared);
  *shared.state.lock().map_err(|error| error.to_string())? = complete.clone();
  present(&ui, &complete, &shared);
  if setup.get_screen() != Screen::Installing as i32 || setup.get_busy() {
    return Err("A fast install's completion did not hold Installing".into());
  }
  actions.borrow_mut().clear();
  click(ui.get_secondary_box())?;
  click_at(flinch_installer::placement::WIDTH as f32 - 16.0, 16.0);
  leave();
  if actions.borrow().as_slice() != [10] {
    return Err(format!("Held Installing input failed: {:?}", actions.borrow()).into());
  }
  actions.borrow_mut().clear();
  // A hidden run is never held; showing one also ends the paced run.
  present(
    &ui,
    &State {
      display: false,
      ..complete
    },
    &shared,
  );
  if setup.get_screen() != Screen::Done as i32 {
    return Err("A hidden install's completion was held".into());
  }
  check_transition_input(&ui, &shared, &actions, &click)?;
  render_transitions(&ui, &window, &shared, directory)?;
  // The entrance lands on the Language screen's logo; controls wait for it to finish.
  present(&ui, &ready, &shared);
  // The empty window, the reveal, then points through the motion (thousandths of MOTION_MS).
  let reveal = motion::EMPTY_WINDOW_MS;
  let moving = |share: u64| reveal + motion::FADE_IN_MS + motion::MOTION_MS * share / 1000;
  for elapsed in [
    0,
    reveal / 2,
    reveal,
    reveal + motion::FADE_IN_MS / 5,
    reveal + motion::FADE_IN_MS * 3 / 5,
    moving(0),
    moving(135),
    moving(225),
    moving(375),
    moving(545),
    moving(795),
    motion::DURATION_MS,
  ] {
    apply_intro(&ui, elapsed)?;
    render(
      &window,
      &directory.join(format!("intro-{elapsed:04}ms.png")),
    )?;
    actions.borrow_mut().clear();
    click(ui.get_primary_box())?;
    let expected: &[i32] = if elapsed < motion::DURATION_MS {
      &[]
    } else {
      &[11]
    };
    if actions.borrow().as_slice() != expected {
      return Err(format!("Installer entrance input gate failed at {elapsed}ms").into());
    }
  }
  let target = ui.get_logo_target();
  if (ui.get_logo_x() - target.left).abs() > 0.5 || (ui.get_logo_size() - target.w).abs() > 0.5 {
    return Err("The entrance did not land on the Language logo".into());
  }
  Ok(())
}

/// Transitions never block input: the incoming screen takes clicks from the first frame and
/// the outgoing one takes none, in both directions of a step.
fn check_transition_input(
  ui: &InstallerWindow,
  shared: &Arc<Shared>,
  actions: &std::rc::Rc<std::cell::RefCell<Vec<i32>>>,
  click: &dyn Fn(MorphBox) -> Result<(), String>,
) -> Result<(), Box<dyn std::error::Error>> {
  let setup = ui.global::<Setup>();
  let begin = |from: Screen, to: Screen| {
    setup.set_previous_screen(from as i32);
    setup.set_screen(to as i32);
    setup.set_morph_shared(true);
    setup.set_morph_active(true);
    set_transition(&setup, 0.05, true);
  };
  let end = || {
    setup.set_morph_active(false);
    set_transition(&setup, 1.0, true);
  };
  let show = |state: State| -> Result<(), String> {
    present(ui, &state, shared);
    *shared.state.lock().map_err(|error| error.to_string())? = state;
    Ok(())
  };
  let ready = State {
    phase: Phase::Ready,
    ..Default::default()
  };
  // Back from Setup: Language's cards and Continue answer at once; Setup's Back does not.
  show(State {
    setup_step: true,
    ..ready.clone()
  })?;
  let back = ui.get_secondary_box();
  show(ready.clone())?;
  setup.invoke_language_picked(0);
  begin(Screen::Setup, Screen::Language);
  actions.borrow_mut().clear();
  click(back)?;
  let cards = ui.get_language_cards_box();
  let width = (cards.w - 20.0) / 3.0;
  click(MorphBox {
    present: true,
    left: cards.left + (width + 10.0) * 2.0,
    top: cards.top,
    w: width,
    h: 56.0,
    ..Default::default()
  })?;
  // Picking re-presents the screen, which ends the offscreen transition; start it again.
  begin(Screen::Setup, Screen::Language);
  click(ui.get_primary_box())?;
  end();
  if setup.get_language_index() != 2 || actions.borrow().as_slice() != [11] {
    return Err(
      format!(
        "Setup to Language blocked input: language {}, actions {:?}",
        setup.get_language_index(),
        actions.borrow()
      )
      .into(),
    );
  }
  setup.invoke_language_picked(0);
  // Back from Uninstall: Manage's buttons answer at once; Uninstall's do not.
  show(State {
    installed: true,
    removal_confirmation: true,
    ..ready.clone()
  })?;
  setup.set_remove_data(false);
  let data = ui.get_remove_data_box();
  show(State {
    installed: true,
    ..ready
  })?;
  begin(Screen::Uninstall, Screen::Manage);
  actions.borrow_mut().clear();
  click(data)?;
  click(ui.get_leading_box())?;
  click(ui.get_primary_box())?;
  end();
  if setup.get_remove_data() || actions.borrow().as_slice() != [4, 8] {
    return Err(format!("Uninstall to Manage blocked input: {:?}", actions.borrow()).into());
  }
  actions.borrow_mut().clear();
  Ok(())
}

/// Mid-transition frames of the main flow, for review.
fn render_transitions(
  ui: &InstallerWindow,
  window: &slint::platform::software_renderer::MinimalSoftwareWindow,
  shared: &Arc<Shared>,
  directory: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
  let setup = ui.global::<Setup>();
  setup.set_install_scope(0);
  setup.set_editing_folder(false);
  setup.set_options_error("".into());
  for (name, from, to, state) in [
    (
      "transition-language-setup",
      Screen::Language,
      Screen::Setup,
      State {
        phase: Phase::Ready,
        setup_step: true,
        ..Default::default()
      },
    ),
    (
      "transition-setup-installing",
      Screen::Setup,
      Screen::Installing,
      State {
        phase: Phase::Applying,
        operation: 6,
        progress: 3,
        ..Default::default()
      },
    ),
    (
      "transition-installing-done",
      Screen::Installing,
      Screen::Done,
      State {
        phase: Phase::Complete,
        operation: 6,
        progress: 100,
        optional_step: true,
        ..Default::default()
      },
    ),
  ] {
    present(ui, &state, shared);
    setup.set_previous_screen(from as i32);
    setup.set_screen(to as i32);
    setup.set_morph_shared(true);
    setup.set_morph_active(true);
    for t in [0.3, 0.6] {
      set_transition(&setup, t, true);
      render(
        window,
        &directory.join(format!(
          "{name}-{:03}ms.png",
          (t * motion::TRANSITION_MS as f32) as u32
        )),
      )?;
    }
    setup.set_morph_active(false);
    set_transition(&setup, 1.0, true);
  }
  Ok(())
}

fn system_language() -> &'static str {
  #[link(name = "kernel32")]
  unsafe extern "system" {
    fn GetUserDefaultUILanguage() -> u16;
  }
  // SAFETY: this Windows locale query has no pointer arguments or side effects.
  let language = unsafe { GetUserDefaultUILanguage() } & 0x03ff;
  match language {
    0x0c => "fr",
    0x07 => "de",
    0x0a => "es",
    0x10 => "it",
    _ => "en",
  }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
  if let Err(error) = tracing_subscriber::fmt()
    .with_writer(std::io::stderr)
    .try_init()
  {
    eprintln!("Installer diagnostic logging could not initialize: {error}");
  }
  let catalogs: serde_json::Value =
    serde_json::from_str(include_str!("../../../messages/installer-ui.json"))?;
  let system = system_language();
  let forced = match std::env::var("FLINCH_INSTALLER_LANGUAGE") {
    Ok(locale) => Some(locale),
    Err(std::env::VarError::NotPresent) => None,
    Err(error) => return Err(error.into()),
  };
  // An update has no bundle-saved language yet; the app's record from the last setup stands in.
  // It exists only when that choice differed from Windows, so Windows is right otherwise.
  let recorded = match flinch_installer::data::native::recorded_language() {
    Ok(recorded) => recorded.filter(|code| LANGUAGES.contains(&code.as_str())),
    Err(error) => {
      eprintln!("{error}");
      None
    },
  };
  let language_forced = forced.is_some();
  let locale = forced.or(recorded).unwrap_or_else(|| system.into());
  let copy = catalogs
    .get(&locale)
    .ok_or("Unsupported installer language")?;
  let reference = catalogs["en"]
    .as_object()
    .ok_or("Installer reference catalog is invalid")?;
  let selected = copy.as_object().ok_or("Installer catalog is invalid")?;
  if reference.keys().any(|key| {
    selected
      .get(key)
      .and_then(serde_json::Value::as_str)
      .is_none_or(str::is_empty)
  }) {
    return Err("Installer catalog is incomplete".into());
  }
  let language = LANGUAGES
    .iter()
    .position(|candidate| *candidate == locale)
    .ok_or("Unsupported installer language")?;
  let system_index = LANGUAGES
    .iter()
    .position(|candidate| *candidate == system)
    .ok_or("Unsupported system language")?;
  let args: Vec<_> = std::env::args().collect();
  if args.get(1).map(String::as_str) == Some("--preview") {
    return preview(
      std::path::Path::new(args.get(2).ok_or("Preview output directory is required")?),
      &locale,
      system_index,
    );
  }
  let chrome_failure = std::rc::Rc::new(std::cell::RefCell::new(None));
  slint::BackendSelector::new()
    .backend_name("winit".into())
    .renderer_name("skia-software".into())
    .with_winit_custom_application_handler(chrome::ChromeHandler::new(chrome_failure.clone()))
    .select()?;
  let ui = InstallerWindow::new()?;
  let shared = Arc::new(Shared {
    state: Mutex::new(State::default()),
    pending: AtomicBool::new(false),
    ui: ui.as_weak(),
    catalogs,
    language: AtomicUsize::new(language),
    system_language: system_index,
    language_picked: AtomicBool::new(false),
    applied_language: AtomicUsize::new(usize::MAX),
    language_forced,
    language_recorded: AtomicBool::new(false),
  });
  let motion = motion_enabled();
  connect_transitions(&ui, motion);
  connect_intro(&ui, motion)?;
  connect_instance(&ui);
  connect_options(&ui, &shared)?;
  connect_language(&ui, &shared);
  connect_tips(&ui, &shared, motion);
  let _greeting = connect_greeting(&ui, &shared, motion);
  connect_failure_hooks(&ui, &shared);
  PACED.with(|paced| *paced.borrow_mut() = Arc::downgrade(&shared));
  present(&ui, &State::default(), &shared);
  let actions = shared.clone();
  ui.global::<Setup>()
    .on_action(move |operation| perform(&actions, operation, Request::Action));
  let restart = shared.clone();
  ui.global::<Setup>()
    .on_restart_now_requested(move || perform(&restart, 7, Request::RestartNow));
  let closing = shared.clone();
  ui.window().on_close_requested(move || {
    // Reserve cancellation before submitting it: completion may arrive immediately.
    let command = match closing.state.lock() {
      Ok(mut state) => {
        let operation = if state.busy() { 9 } else { 0 };
        state.command(operation)
      },
      Err(error) => Err(format!("Installer close state unavailable: {error}")),
    };
    let command = match command {
      Ok(command) => command,
      Err(error) => {
        eprintln!("{error}");
        return slint::CloseRequestResponse::KeepWindowShown;
      },
    };
    // SAFETY: cancellation never terminates Windows Installer or a shared prerequisite process.
    let status = command.map_or(0, |operation| unsafe { flinch_burn_command(operation) });
    if status < 0 {
      eprintln!("Installer close failed: 0x{:08X}", status as u32);
    }
    if let Ok(state) = closing.state.lock()
      && let Some(ui) = closing.ui.upgrade()
    {
      present(&ui, &state, &closing);
    }
    slint::CloseRequestResponse::KeepWindowShown
  });
  let worker_state = shared.clone();
  let (finished, completion) = std::sync::mpsc::sync_channel(1);
  std::thread::Builder::new()
    .name("installer-burn".into())
    .spawn(move || {
      // SAFETY: the Arc's address stays stable for the entire synchronous SDK run.
      let status = unsafe {
        flinch_burn_run(
          notify,
          &worker_state as *const Arc<Shared> as *mut std::ffi::c_void,
        )
      };
      if let Err(error) = finished.send(status) {
        eprintln!("Installer completion receiver disconnected: {error}");
      }
      // SAFETY: this is the final event, after all SDK callbacks have stopped.
      unsafe {
        notify(
          &worker_state as *const Arc<Shared> as *mut std::ffi::c_void,
          7,
          status,
          0,
        );
      }
    })?;
  slint::run_event_loop_until_quit()?;
  let chrome_error = chrome_failure.borrow_mut().take();
  if chrome_error.is_some() {
    // SAFETY: request cancellation without terminating a shared installer transaction.
    let cancellation = unsafe { flinch_burn_command(9) };
    if cancellation < 0 {
      eprintln!(
        "Installer chrome failure cancellation failed: 0x{:08X}",
        cancellation as u32
      );
    }
  }
  let status = completion.recv_timeout(std::time::Duration::from_secs(5))?;
  if let Some(error) = chrome_error {
    return Err(format!("Installer window chrome failed: {error}").into());
  }
  if status < 0 {
    return Err(format!("Burn connection failed: 0x{:08X}", status as u32).into());
  }
  Ok(())
}

fn main() {
  if let Err(error) = run() {
    eprintln!("Flinch installer failed: {error}");
    std::process::exit(1);
  }
}
