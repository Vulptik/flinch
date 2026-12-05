//! The Linux recording notice: one persistent desktop notification while a video records, with
//! Stop and Pause or Resume buttons (clicking the notice itself stops). GNOME on Wayland lets no
//! app keep a toolbar above other windows, so this, the tray and the record shortcut are the
//! recording's controls. It is posted when recording starts, updated in place on pause and
//! resume (the desktop shows the banner again then), and closed when recording stops. A notice
//! the user dismisses stays dismissed until the next recording.

use std::collections::HashMap;
use std::sync::OnceLock;

use futures_util::StreamExt;
use tokio::sync::watch;
use zbus::Variant;

use crate::app::context::{AppHandle, WeakAppHandle};

const DESTINATION: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";
const STOP: &str = "stop";
const PAUSE: &str = "pause";
const DEFAULT_ACTION: &str = "default";

/// What the notice should show: `None` without a video recording, else whether it is paused.
#[derive(Clone, PartialEq, Eq)]
struct Wanted {
  paused: Option<bool>,
  language: String,
}

static STATE: OnceLock<watch::Sender<Wanted>> = OnceLock::new();

/// Keeps the notice in step with the recording; `paused` is `None` when no video records.
pub(crate) fn update(app: &AppHandle, paused: Option<bool>) {
  let wanted = Wanted {
    paused,
    language: crate::i18n::get_lang(app),
  };
  match STATE.get() {
    Some(state) => {
      state.send_if_modified(|current| {
        let changed = *current != wanted;
        *current = wanted;
        changed
      });
    },
    None => {
      if paused.is_none() {
        return;
      }
      let (state, changes) = watch::channel(wanted);
      if STATE.set(state).is_ok() {
        crate::app::runtime::spawn(keep(app.downgrade(), changes));
      }
    },
  }
}

/// One task for the app's life: shows, updates and closes the notice, and runs its buttons.
async fn keep(app: WeakAppHandle, mut changes: watch::Receiver<Wanted>) {
  let proxy = match connect().await {
    Ok(proxy) => proxy,
    Err(error) => {
      tracing::warn!(error = %format!("{error:#}"), "Recording notice unavailable");
      return;
    },
  };
  let mut invoked = match proxy.receive_signal("ActionInvoked").await {
    Ok(signals) => signals
      .filter_map(|message| async move { message.body().deserialize::<(u32, String)>().ok() })
      .boxed(),
    Err(error) => {
      tracing::warn!(%error, "Recording notice buttons unavailable");
      futures_util::stream::empty().boxed()
    },
  };
  let mut closed = match proxy.receive_signal("NotificationClosed").await {
    Ok(signals) => signals
      .filter_map(|message| async move {
        message
          .body()
          .deserialize::<(u32, u32)>()
          .ok()
          .map(|(id, _)| id)
      })
      .boxed(),
    Err(error) => {
      tracing::debug!(%error, "Recording notice dismissals unavailable");
      futures_util::stream::empty().boxed()
    },
  };
  // The shown notice, and whether the user dismissed it during this recording.
  let mut shown: Option<u32> = None;
  let mut dismissed = false;
  let mut wanted = changes.borrow_and_update().clone();
  loop {
    match wanted.paused {
      Some(paused) if !dismissed => match show(&proxy, shown, paused, &wanted.language).await {
        Ok(id) => shown = Some(id),
        Err(error) => tracing::warn!(error = %format!("{error:#}"), "Recording notice failed"),
      },
      Some(_) => {},
      None => {
        dismissed = false;
        if let Some(id) = shown.take() {
          close(&proxy, id).await;
        }
      },
    }
    loop {
      tokio::select! {
        changed = changes.changed() => {
          if changed.is_err() {
            if let Some(id) = shown.take() {
              close(&proxy, id).await;
            }
            return;
          }
          wanted = changes.borrow_and_update().clone();
          break;
        },
        Some((id, action)) = invoked.next() => {
          if shown == Some(id) {
            act(&app, &action);
          }
        },
        Some(id) = closed.next() => {
          if shown == Some(id) {
            shown = None;
            dismissed = wanted.paused.is_some();
          }
        },
      }
    }
  }
}

async fn connect() -> anyhow::Result<zbus::Proxy<'static>> {
  let connection = zbus::Connection::session().await?;
  Ok(zbus::Proxy::new(&connection, DESTINATION, PATH, INTERFACE).await?)
}

/// Posts the notice, or replaces the shown one in place.
async fn show(
  proxy: &zbus::Proxy<'static>,
  replaces: Option<u32>,
  paused: bool,
  language: &str,
) -> anyhow::Result<u32> {
  let labels = crate::i18n::recording_controls(language);
  let title = if paused {
    labels.paused
  } else {
    labels.recording
  };
  let toggle = if paused { labels.resume } else { labels.pause };
  let actions = [
    DEFAULT_ACTION,
    labels.stop,
    STOP,
    labels.stop,
    PAUSE,
    toggle,
  ];
  let mut hints: HashMap<&str, Variant<'_>> = HashMap::new();
  hints.insert(
    "desktop-entry",
    Variant::from(crate::app::desktop_entry::APP_ID),
  );
  hints.insert("urgency", Variant::U8(1));
  hints.insert("suppress-sound", Variant::Bool(true));
  // Stays after a button press, and out of the notification history.
  hints.insert("resident", Variant::Bool(true));
  hints.insert("transient", Variant::Bool(true));
  let reply = proxy
    .call_method(
      "Notify",
      &(
        "Flinch",
        replaces.unwrap_or(0),
        crate::app::desktop_entry::APP_ID,
        title,
        "",
        actions.as_slice(),
        hints,
        0i32,
      ),
    )
    .await?;
  Ok(reply.body().deserialize::<u32>()?)
}

async fn close(proxy: &zbus::Proxy<'static>, id: u32) {
  if let Err(error) = proxy.call_method("CloseNotification", &(id,)).await {
    tracing::debug!(%error, id, "Recording notice was already closed");
  }
}

/// A button press: Stop (or a click on the notice) stops and saves; Pause toggles.
fn act(app: &WeakAppHandle, action: &str) {
  let Some(app) = app.upgrade() else {
    return;
  };
  match action {
    STOP | DEFAULT_ACTION => {
      crate::app::runtime::spawn(async move {
        if let Err(error) = crate::commands::stop_active_recording_if_any(app).await {
          tracing::error!(%error, "Cannot stop the recording from its notice");
        }
      });
    },
    PAUSE => {
      crate::app::runtime::spawn(
        crate::recording::coordinator::RecordingCoordinator::toggle_tray_pause(app),
      );
    },
    _ => {},
  }
}
