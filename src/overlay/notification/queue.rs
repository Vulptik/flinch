//! The notification queue outside Windows: requests go in order to one delivery task on the worker
//! runtime, which the platform's `manager` runs (`deliver`) and which the first request starts.
//! Quiet tests collect requests through an isolated manager, as on Windows.

use std::sync::Mutex;

use tokio::sync::mpsc;

use super::manager::deliver;
use super::types::NotificationRequest;

const CAPACITY: usize = 16;

pub struct NotificationManager {
  #[cfg(test)]
  test_requests: Option<Mutex<Vec<NotificationRequest>>>,
  sender: Mutex<Option<mpsc::Sender<NotificationRequest>>>,
}

impl Default for NotificationManager {
  fn default() -> Self {
    Self::new()
  }
}

impl NotificationManager {
  #[cfg(test)]
  pub(crate) fn isolated() -> Self {
    Self {
      test_requests: Some(Mutex::new(Vec::new())),
      sender: Mutex::new(None),
    }
  }

  #[cfg(test)]
  pub(crate) fn take_test_requests(&self) -> Vec<NotificationRequest> {
    self
      .test_requests
      .as_ref()
      .expect("isolated notification delivery")
      .lock()
      .expect("notification fixture")
      .drain(..)
      .collect()
  }

  /// Created without a connection; the first notification starts the delivery task.
  pub fn new() -> Self {
    Self {
      #[cfg(test)]
      test_requests: None,
      sender: Mutex::new(None),
    }
  }

  /// Fire-and-forget: queues the request for the delivery task, which shows it if the current
  /// settings allow.
  pub fn notify(
    &self,
    request: NotificationRequest,
    _app: Option<&crate::app::context::AppHandle>,
  ) {
    #[cfg(test)]
    if let Some(requests) = &self.test_requests {
      requests
        .lock()
        .expect("isolated notification sink")
        .push(request);
      return;
    }
    let mut sender = self
      .sender
      .lock()
      .unwrap_or_else(|error| error.into_inner());
    let request = match sender.as_ref() {
      Some(queue) => match queue.try_send(request) {
        Ok(()) => return,
        Err(mpsc::error::TrySendError::Full(request)) => {
          tracing::warn!(
            title = %request.title,
            critical = request.critical,
            "Notification queue full; notification dropped"
          );
          return;
        },
        // The delivery task ended: start a new one.
        Err(mpsc::error::TrySendError::Closed(request)) => request,
      },
      None => request,
    };
    let (next, requests) = mpsc::channel(CAPACITY);
    if let Err(error) = next.try_send(request) {
      tracing::error!(%error, "New notification queue refused its first request");
    }
    crate::app::runtime::spawn(deliver(requests));
    *sender = Some(next);
  }

  /// Ends the delivery task once it has shown what is already queued.
  pub fn shutdown(&self) {
    self
      .sender
      .lock()
      .unwrap_or_else(|error| error.into_inner())
      .take();
  }
}

/// The settings `request` is shown with, or `None` when they leave it out; Flinch's sound plays
/// here when they ask for it. Read each time, as on Windows, so a change applies to the next
/// notification.
pub(super) async fn admit(request: &NotificationRequest) -> Option<crate::config::Config> {
  let config = match tokio::task::spawn_blocking(crate::config::Config::load).await {
    Ok(config) => config,
    Err(error) => {
      tracing::error!(%error, "Notification settings could not be read");
      return None;
    },
  };
  if !request.should_display(config.notifications_enabled) {
    return None;
  }
  if config.notification_sound && request.play_sound {
    super::sound::play();
  }
  Some(config)
}
