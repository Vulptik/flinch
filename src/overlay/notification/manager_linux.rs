//! Notifications on Linux, shown by the desktop through the freedesktop notification service.
//! Wayland lets no app place its own card in a screen corner, so the shell draws them and picks
//! their place. One task on the worker runtime owns the session connection: it shows requests in
//! order, opens the file's folder when a notification is clicked, and keeps a processing notice
//! current until its work completes. Quiet tests collect requests through an isolated manager, as
//! on Windows.

use std::{
  collections::{HashMap, VecDeque},
  path::PathBuf,
  sync::{Arc, Mutex, OnceLock, atomic::AtomicBool},
  time::Duration,
};

use futures_util::StreamExt;
use tokio::sync::mpsc;
use zbus::{Structure, Variant};

use super::types::{ClickAction, NotificationRequest, ProcessingFeedback, ThumbnailImage};

const CAPACITY: usize = 16;
/// Clicks are remembered for this many recent notifications; older ones are long gone.
const CLICK_MEMORY: usize = 32;
/// How often a processing notice's stage and elapsed time are refreshed.
const PROCESSING_REFRESH: Duration = Duration::from_secs(1);
const DESTINATION: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";
/// The action the desktop invokes when the notification itself is clicked.
const DEFAULT_ACTION: &str = "default";
/// Notification services that keep each card up for their own time, whatever the app asks.
const TIMEOUT_IGNORED: [&str; 2] = ["gnome-shell", "notify-osd"];

/// How long the service gets to name itself.
const SERVER_TIMEOUT: Duration = Duration::from_secs(2);

/// The desktop's notification service, by the name it reports once connected.
static SERVER: OnceLock<String> = OnceLock::new();

/// Whether this desktop decides how long notifications stay, so Flinch's duration does nothing.
/// The service is asked once; if it cannot be reached, Flinch's duration is assumed to apply.
pub(crate) async fn duration_managed_by_desktop() -> bool {
  if SERVER.get().is_none() {
    match Desktop::connect().await {
      Ok(desktop) => remember_server(&desktop).await,
      Err(error) => {
        tracing::debug!(error = %format!("{error:#}"), "Notification service unreachable");
      },
    }
  }
  SERVER.get().is_some_and(|name| ignores_timeout(name))
}

async fn remember_server(desktop: &Desktop) {
  match desktop.server().await {
    Ok(server) => {
      tracing::debug!(%server, "Notification service");
      let _ = SERVER.set(server);
    },
    Err(error) => tracing::debug!(error = %format!("{error:#}"), "Notification service unnamed"),
  }
}

fn ignores_timeout(server: &str) -> bool {
  TIMEOUT_IGNORED
    .iter()
    .any(|ignored| server.eq_ignore_ascii_case(ignored))
}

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

/// Shows a plain notification with no settings check, for the startup moments before the
/// manager exists.
pub(crate) async fn show_text(title: &str, body: &str) -> anyhow::Result<()> {
  let desktop = Desktop::connect().await?;
  desktop
    .send(0, &Content::text(title, body), -1)
    .await
    .map(|_| ())
}

async fn deliver(mut requests: mpsc::Receiver<NotificationRequest>) {
  let mut desktop = match Desktop::connect().await {
    Ok(desktop) => desktop,
    Err(error) => {
      tracing::warn!(
        error = %format!("{error:#}"),
        "Desktop notifications unavailable; notifications are logged instead"
      );
      while let Some(request) = requests.recv().await {
        tracing::info!(title = %request.title, body = %request.body, "Notification");
      }
      return;
    },
  };
  if SERVER.get().is_none() {
    remember_server(&desktop).await;
  }
  let (mut invoked, mut closed) = match desktop.signals().await {
    Ok(signals) => signals,
    Err(error) => {
      tracing::warn!(error = %format!("{error:#}"), "Notification clicks are unavailable");
      (
        futures_util::stream::empty().boxed(),
        futures_util::stream::empty().boxed(),
      )
    },
  };
  let mut refresh = tokio::time::interval(PROCESSING_REFRESH);
  refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
  loop {
    tokio::select! {
      request = requests.recv() => match request {
        Some(request) => desktop.show(request).await,
        None => break,
      },
      Some((id, action)) = invoked.next() => desktop.invoked(id, &action),
      Some(id) = closed.next() => desktop.forget(id),
      _ = refresh.tick(), if !desktop.processing.is_empty() => desktop.refresh().await,
    }
  }
  for notice in std::mem::take(&mut desktop.processing) {
    desktop.close(notice.id).await;
  }
}

/// What one notification says and shows.
struct Content<'a> {
  title: &'a str,
  body: String,
  thumbnail: Option<&'a ThumbnailImage>,
  clickable: bool,
  /// Left out of the desktop's notification history.
  transient: bool,
}

impl<'a> Content<'a> {
  fn text(title: &'a str, body: &str) -> Self {
    Self {
      title,
      body: body.to_owned(),
      thumbnail: None,
      clickable: false,
      transient: false,
    }
  }
}

/// A processing notice kept current until its work completes.
struct Processing {
  id: u32,
  title: String,
  body: String,
  feedback: ProcessingFeedback,
  completed: Option<Arc<AtomicBool>>,
}

impl Processing {
  fn done(&self) -> bool {
    self
      .completed
      .as_ref()
      .is_some_and(|done| done.load(std::sync::atomic::Ordering::Acquire))
  }
}

type Signals<T> = futures_util::stream::BoxStream<'static, T>;

struct Desktop {
  proxy: zbus::Proxy<'static>,
  clicks: VecDeque<(u32, PathBuf)>,
  processing: Vec<Processing>,
}

impl Desktop {
  async fn connect() -> anyhow::Result<Self> {
    let connection = zbus::Connection::session().await?;
    let proxy = zbus::Proxy::new(&connection, DESTINATION, PATH, INTERFACE).await?;
    Ok(Self {
      proxy,
      clicks: VecDeque::new(),
      processing: Vec::new(),
    })
  }

  /// The service's name, the first field of GetServerInformation.
  async fn server(&self) -> anyhow::Result<String> {
    // A slow service must not hold back the first notification.
    let reply = tokio::time::timeout(
      SERVER_TIMEOUT,
      self.proxy.call_method("GetServerInformation", &()),
    )
    .await??;
    let (name, _vendor, _version, _spec) = reply
      .body()
      .deserialize::<(String, String, String, String)>()?;
    Ok(name)
  }

  async fn signals(&self) -> anyhow::Result<(Signals<(u32, String)>, Signals<u32>)> {
    let invoked = self
      .proxy
      .receive_signal("ActionInvoked")
      .await?
      .filter_map(|message| async move { message.body().deserialize::<(u32, String)>().ok() })
      .boxed();
    let closed = self
      .proxy
      .receive_signal("NotificationClosed")
      .await?
      .filter_map(|message| async move {
        message
          .body()
          .deserialize::<(u32, u32)>()
          .ok()
          .map(|(id, _)| id)
      })
      .boxed();
    Ok((invoked, closed))
  }

  async fn show(&mut self, request: NotificationRequest) {
    // Read each time, as on Windows, so settings changes apply to the next notification.
    let config = match tokio::task::spawn_blocking(crate::config::Config::load).await {
      Ok(config) => config,
      Err(error) => {
        tracing::error!(%error, "Notification settings could not be read");
        return;
      },
    };
    if !request.should_display(config.notifications_enabled) {
      return;
    }
    if config.notification_sound && request.play_sound {
      super::sound::play();
    }
    let click = request
      .click_action
      .as_ref()
      .map(|ClickAction::OpenFolder(path)| path.clone());
    let content = Content {
      title: &request.title,
      body: request
        .processing
        .as_ref()
        .map_or_else(|| request.body.clone(), ProcessingFeedback::body),
      thumbnail: request.thumbnail.as_ref(),
      clickable: click.is_some(),
      transient: request.processing.is_some(),
    };
    // A processing notice stays until its work completes; others last the configured time,
    // which some desktops shorten or ignore.
    let timeout = if request.processing.is_some() {
      0
    } else {
      i32::try_from(config.notification_duration_ms).unwrap_or(i32::MAX)
    };
    let id = match self.send(0, &content, timeout).await {
      Ok(id) => id,
      Err(error) => {
        tracing::error!(error = %format!("{error:#}"), title = %request.title, "Notification failed");
        return;
      },
    };
    if let Some(path) = click {
      if self.clicks.len() == CLICK_MEMORY {
        self.clicks.pop_front();
      }
      self.clicks.push_back((id, path));
    }
    if let Some(feedback) = request.processing {
      self.processing.push(Processing {
        id,
        title: request.title.clone(),
        body: content.body,
        feedback,
        completed: request.completed,
      });
    }
  }

  /// Sends one notification and returns its id; `replaces` 0 starts a new one.
  async fn send(&self, replaces: u32, content: &Content<'_>, timeout: i32) -> anyhow::Result<u32> {
    let mut hints: HashMap<&str, Variant<'_>> = HashMap::new();
    hints.insert(
      "desktop-entry",
      Variant::from(crate::app::desktop_entry::APP_ID),
    );
    hints.insert("urgency", Variant::U8(1));
    // Flinch plays its own sound when its settings ask for one.
    hints.insert("suppress-sound", Variant::Bool(true));
    if content.transient {
      hints.insert("transient", Variant::Bool(true));
    }
    if let Some(thumbnail) = content.thumbnail {
      hints.insert("image-data", image_data(thumbnail)?);
    }
    let actions: &[&str] = if content.clickable {
      &[DEFAULT_ACTION, ""]
    } else {
      &[]
    };
    let reply = self
      .proxy
      .call_method(
        "Notify",
        &(
          "Flinch",
          replaces,
          crate::app::desktop_entry::APP_ID,
          content.title,
          content.body.as_str(),
          actions,
          hints,
          timeout,
        ),
      )
      .await?;
    Ok(reply.body().deserialize::<u32>()?)
  }

  fn invoked(&mut self, id: u32, action: &str) {
    if action != DEFAULT_ACTION {
      return;
    }
    if let Some(index) = self.clicks.iter().position(|(click, _)| *click == id)
      && let Some((_, path)) = self.clicks.remove(index)
    {
      crate::app::runtime::spawn(async move {
        if let Err(error) = crate::app::platform::reveal_in_folder(path).await {
          tracing::warn!(error = %format!("{error:#}"), "Cannot open the capture's folder");
        }
      });
    }
  }

  fn forget(&mut self, id: u32) {
    self.clicks.retain(|(click, _)| *click != id);
    self.processing.retain(|notice| notice.id != id);
  }

  /// Closes finished processing notices and updates the rest in place.
  async fn refresh(&mut self) {
    let mut index = 0;
    while index < self.processing.len() {
      if self.processing[index].done() {
        let notice = self.processing.swap_remove(index);
        self.close(notice.id).await;
        continue;
      }
      let body = self.processing[index].feedback.body();
      if body != self.processing[index].body {
        let notice = &self.processing[index];
        let content = Content {
          title: &notice.title,
          body: body.clone(),
          thumbnail: None,
          clickable: false,
          transient: true,
        };
        match self.send(notice.id, &content, 0).await {
          Ok(_) => self.processing[index].body = body,
          Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "Processing notice update failed");
          },
        }
      }
      index += 1;
    }
  }

  async fn close(&self, id: u32) {
    if let Err(error) = self.proxy.call_method("CloseNotification", &(id,)).await {
      tracing::debug!(%error, id, "Notification was already closed");
    }
  }
}

/// The `image-data` hint: width, height, row stride, alpha, bits per sample, channels, pixels.
fn image_data(thumbnail: &ThumbnailImage) -> anyhow::Result<Variant<'static>> {
  let width = i32::try_from(thumbnail.width)?;
  let height = i32::try_from(thumbnail.height)?;
  anyhow::ensure!(
    thumbnail.rgba.len() == thumbnail.width as usize * thumbnail.height as usize * 4,
    "Thumbnail pixels do not match its size"
  );
  Ok(Variant::from(
    Structure::builder()
      .add_field(width)
      .add_field(height)
      .add_field(width * 4)
      .add_field(true)
      .add_field(8i32)
      .add_field(4i32)
      .add_field(thumbnail.rgba.clone())
      .build()?,
  ))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_services_known_to_ignore_timeouts_manage_the_duration() {
    assert!(ignores_timeout("gnome-shell"));
    assert!(ignores_timeout("Notify-OSD"));
    for server in ["Plasma", "Xfce Notify Daemon", "dunst", "mako", ""] {
      assert!(!ignores_timeout(server), "{server}");
    }
  }

  #[test]
  fn thumbnails_become_rgba_image_data() {
    let thumbnail = ThumbnailImage {
      rgba: vec![7; 2 * 3 * 4],
      width: 2,
      height: 3,
    };
    let value = image_data(&thumbnail).expect("image data");
    assert_eq!(value.value_signature().to_string(), "(iiibiiay)");
    let short = ThumbnailImage {
      rgba: vec![0; 4],
      width: 2,
      height: 3,
    };
    assert!(image_data(&short).is_err());
  }
}
