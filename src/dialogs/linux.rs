//! Task dialogs on Linux: a small Flinch window with the message, its buttons and the optional
//! "don't show again" box, answered like Windows' task dialog. The caller's thread waits for the
//! answer while the window runs on the interface thread, so the interface thread itself never
//! asks: it would wait on itself.

use super::{
  TASK_DIALOG_OK_ID, TaskDialogCommonButtons, TaskDialogIcon, TaskDialogOptions, TaskDialogResult,
};
use flinch_settings::slint::{self, ComponentHandle, ModelRc, SharedString, VecModel};
use flinch_settings::ui::{TaskDialogButtonData, TaskDialogWindow};
use std::cell::RefCell;
use std::sync::mpsc;

/// What closing the window without a button answers, as Windows' task dialog does.
pub(super) const TASK_DIALOG_CANCEL_ID: i32 = 2;

/// The dialog's content, owned so it can cross to the interface thread.
struct Request {
  title: String,
  heading: String,
  body: String,
  warning: bool,
  buttons: Vec<(i32, String)>,
  default_button: i32,
  verification: String,
}

type Answer = Result<TaskDialogResult, String>;

thread_local! {
  /// Open dialogs, kept alive until answered, each with its asker's reply channel.
  static OPEN: RefCell<Vec<(u64, TaskDialogWindow, mpsc::SyncSender<Answer>)>> =
    const { RefCell::new(Vec::new()) };
  static NEXT_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn show_task_dialog(options: &TaskDialogOptions<'_>) -> Answer {
  if std::thread::current().name() == Some("main") {
    return Err("A dialog cannot wait on the interface thread".into());
  }
  let request = request(options);
  let (answer, answered) = mpsc::sync_channel(1);
  let failed = answer.clone();
  slint::invoke_from_event_loop(move || {
    if let Err(error) = open(request, answer) {
      let _ = failed.send(Err(error));
    }
  })
  .map_err(|error| format!("No interface to show the dialog on: {error}"))?;
  answered
    .recv()
    .map_err(|_| "The dialog closed without an answer".to_owned())?
}

fn request(options: &TaskDialogOptions<'_>) -> Request {
  let mut buttons: Vec<(i32, String)> = options
    .custom_buttons
    .iter()
    .map(|button| (button.id, button.label.to_owned()))
    .collect();
  match options.common_buttons {
    TaskDialogCommonButtons::OkCancel => {
      buttons.push((TASK_DIALOG_OK_ID, "OK".to_owned()));
      let language = crate::config::Config::load().language;
      let cancel = crate::i18n::native_settings(&language, "system_reset_cancel")
        .unwrap_or_else(|_| "Cancel".to_owned());
      buttons.push((TASK_DIALOG_CANCEL_ID, cancel));
    },
    TaskDialogCommonButtons::None if buttons.is_empty() => {
      buttons.push((TASK_DIALOG_OK_ID, "OK".to_owned()));
    },
    TaskDialogCommonButtons::None => {},
  }
  Request {
    title: options.window_title.to_owned(),
    heading: options.main_instruction.to_owned(),
    body: options.content.to_owned(),
    warning: options.icon == TaskDialogIcon::Warning,
    buttons,
    default_button: options.default_button,
    verification: options.verification_text.unwrap_or_default().to_owned(),
  }
}

/// The interface is closing: every open dialog answers as if closed, so no asker waits on a
/// window that will never answer (the worker runtime would wait for it before exiting).
pub(crate) fn shutdown() {
  for (_, window, answer) in OPEN.with(|open| std::mem::take(&mut *open.borrow_mut())) {
    let _ = answer.try_send(Ok(TaskDialogResult {
      button_id: TASK_DIALOG_CANCEL_ID,
      verification_checked: false,
    }));
    if let Err(error) = window.hide() {
      tracing::debug!(%error, "Dialog already hidden");
    }
  }
}

/// Shows the window; its first answer is sent and closes it.
fn open(request: Request, answer: mpsc::SyncSender<Answer>) -> Result<(), String> {
  let window = TaskDialogWindow::new().map_err(|error| error.to_string())?;
  window.set_chrome_inset(crate::settings::chrome::inset());
  window.set_window_title(SharedString::from(request.title));
  window.set_heading(request.heading.into());
  window.set_body(request.body.into());
  window.set_warning(request.warning);
  window.set_verification(request.verification.into());
  let buttons: Vec<TaskDialogButtonData> = request
    .buttons
    .into_iter()
    .map(|(id, label)| TaskDialogButtonData {
      id,
      label: label.into(),
      primary: id == request.default_button,
    })
    .collect();
  window.set_buttons(ModelRc::new(VecModel::from(buttons)));
  let id = NEXT_ID.with(|next| {
    let id = next.get();
    next.set(id.wrapping_add(1));
    id
  });
  let kept = answer.clone();
  let reply = move |window: &TaskDialogWindow, button_id: i32| {
    // Only the first answer counts; the caller has stopped listening after it.
    let _ = answer.try_send(Ok(TaskDialogResult {
      button_id,
      verification_checked: window.get_verified(),
    }));
    if let Err(error) = window.hide() {
      tracing::debug!(%error, "Dialog already hidden");
    }
    OPEN.with(|open| open.borrow_mut().retain(|(shown, _, _)| *shown != id));
  };
  let chosen = reply.clone();
  let weak = window.as_weak();
  window.on_chosen(move |button| {
    if let Some(window) = weak.upgrade() {
      chosen(&window, button);
    }
  });
  let weak = window.as_weak();
  window.on_dismissed(move || {
    if let Some(window) = weak.upgrade() {
      reply(&window, TASK_DIALOG_CANCEL_ID);
    }
  });
  window.show().map_err(|error| error.to_string())?;
  OPEN.with(|open| open.borrow_mut().push((id, window, kept)));
  Ok(())
}
