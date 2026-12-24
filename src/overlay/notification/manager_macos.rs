//! Notifications on macOS, shown by the system's Notification Center, as Linux hands them to the
//! desktop: macOS draws them, places them and decides how long a banner stays. One task on the
//! worker runtime delivers requests in order (`deliver`, which `super::queue` runs). Each asks
//! macOS whether Flinch may show notifications: macOS asks the user the first time and answers at
//! once after, so allowing them later in System Settings applies to the next one. Clicking a
//! notification reveals its file in Finder. A processing notice is shown once, with its stage but
//! no running time, and removed when its work completes: replacing it to update its time would
//! alert again each second. Notifications
//! need Flinch to run as an app; a bare binary (as `cargo run` starts it) logs them instead.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSString, NSURL};
use objc2_user_notifications::{
  UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAttachment,
  UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions, UNNotificationRequest,
  UNNotificationResponse, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use tokio::sync::{mpsc, oneshot};

use super::types::{ClickAction, NotificationRequest, ThumbnailImage};

/// How often finished processing notices are looked for.
const PROCESSING_REFRESH: Duration = Duration::from_secs(1);
/// The `userInfo` key holding the file a click reveals.
const PATH_KEY: &str = "path";

/// macOS places banners and decides how long they stay, so Flinch's settings for both do nothing.
pub(crate) async fn settings_applied() -> super::types::SettingsApplied {
  super::types::SettingsApplied {
    position: false,
    duration: false,
  }
}

/// Shows a plain notification with no settings check, for the startup moments before the
/// manager exists.
pub(crate) async fn show_text(title: &str, body: &str) -> Result<()> {
  let center = Center::open().await?;
  center
    .send(&Content {
      title,
      body,
      thumbnail: None,
      click: None,
    })
    .await
    .map(|_| ())
}

pub(super) async fn deliver(mut requests: mpsc::Receiver<NotificationRequest>) {
  let mut refused = false;
  let mut processing: Vec<Processing> = Vec::new();
  let mut refresh = tokio::time::interval(PROCESSING_REFRESH);
  refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
  loop {
    tokio::select! {
      request = requests.recv() => match request {
        Some(request) => match Center::open().await {
          Ok(center) => {
            refused = false;
            // A finished processing notice goes first: its banner would hold back the next one
            // ("Video saved" after "Processing video"), which macOS then never shows.
            let (done, running): (Vec<_>, Vec<_>) =
              processing.into_iter().partition(Processing::done);
            center.remove(done.into_iter().map(|notice| notice.id));
            processing = running;
            if let Some(notice) = center.show(request).await {
              processing.push(notice);
            }
          },
          Err(error) => {
            if !refused {
              tracing::warn!(
                error = %format!("{error:#}"),
                "macOS notifications unavailable; notifications are logged until they are allowed"
              );
              refused = true;
            }
            tracing::info!(title = %request.title, body = %request.body, "Notification");
          },
        },
        None => break,
      },
      _ = refresh.tick(), if !processing.is_empty() => {
        let (done, running): (Vec<_>, Vec<_>) =
          processing.into_iter().partition(Processing::done);
        Center.remove(done.into_iter().map(|notice| notice.id));
        processing = running;
      },
    }
  }
  Center.remove(processing.into_iter().map(|notice| notice.id));
}

/// A processing notice, removed once its work completes.
struct Processing {
  id: String,
  completed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl Processing {
  fn done(&self) -> bool {
    self
      .completed
      .as_ref()
      .is_some_and(|done| done.load(Ordering::Acquire))
  }
}

/// What one notification says and shows.
struct Content<'a> {
  title: &'a str,
  body: &'a str,
  thumbnail: Option<&'a ThumbnailImage>,
  /// The file a click reveals.
  click: Option<&'a std::path::Path>,
}

/// The Notification Center once Flinch may use it: its permission asked and its click handler set.
/// The center itself is fetched where it is used: its objects stay on one side of each `await`.
struct Center;

/// An answer macOS gives through a completion handler.
type Answer = oneshot::Receiver<Result<()>>;

impl Center {
  async fn open() -> Result<Self> {
    ask_permission()?
      .await
      .map_err(|_| anyhow!("macOS did not answer the notification permission request"))?
      .context("macOS does not allow Flinch's notifications")?;
    Ok(Self)
  }

  /// Shows `request` if the current settings allow; a processing notice comes back to be removed
  /// once its work completes.
  async fn show(&self, request: NotificationRequest) -> Option<Processing> {
    super::queue::admit(&request).await?;
    let body = request.processing.as_ref().map_or_else(
      || request.body.clone(),
      |feedback| feedback.label().to_owned(),
    );
    let content = Content {
      title: &request.title,
      body: &body,
      thumbnail: request.thumbnail.as_ref(),
      click: request
        .click_action
        .as_ref()
        .map(|ClickAction::OpenFolder(path)| path.as_path()),
    };
    match self.send(&content).await {
      Ok(id) => request.processing.map(|_| Processing {
        id,
        completed: request.completed,
      }),
      Err(error) => {
        tracing::error!(error = %format!("{error:#}"), title = %request.title, "Notification failed");
        None
      },
    }
  }

  /// Shows one notification and returns its identifier.
  async fn send(&self, content: &Content<'_>) -> Result<String> {
    let (id, added) = add(content);
    added
      .await
      .map_err(|_| anyhow!("macOS did not answer the notification"))??;
    Ok(id)
  }

  /// Takes notifications off the screen and out of the Notification Center.
  fn remove(&self, ids: impl Iterator<Item = String>) {
    let ids: Vec<Retained<NSString>> = ids.map(|id| NSString::from_str(&id)).collect();
    if !ids.is_empty() {
      UNUserNotificationCenter::currentNotificationCenter()
        .removeDeliveredNotificationsWithIdentifiers(&NSArray::from_retained_slice(&ids));
    }
  }
}

/// Sets the click handler and asks macOS whether Flinch may show notifications.
fn ask_permission() -> Result<Answer> {
  // The Notification Center belongs to an app: without a bundle it raises an exception.
  if NSBundle::mainBundle().bundleIdentifier().is_none() {
    return Err(anyhow!("Flinch is not running as an app bundle"));
  }
  let center = UNUserNotificationCenter::currentNotificationCenter();
  let delegate = DELEGATE.get_or_init(Delegate::create);
  center.setDelegate(Some(ProtocolObject::from_ref(&**delegate)));
  let (answer, answered) = oneshot::channel();
  let answer = std::sync::Mutex::new(Some(answer));
  let handler = RcBlock::new(move |granted: Bool, error: *mut NSError| {
    let outcome = if granted.as_bool() {
      Ok(())
    } else {
      Err(match described(error) {
        Some(error) => anyhow!(error),
        None => anyhow!("notifications are turned off for Flinch in System Settings"),
      })
    };
    reply(&answer, outcome);
  });
  center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &handler);
  Ok(answered)
}

/// Hands `content` to the Notification Center under a new identifier.
fn add(content: &Content<'_>) -> (String, Answer) {
  static NEXT: AtomicU64 = AtomicU64::new(0);
  let id = format!("flinch-{}", NEXT.fetch_add(1, Ordering::Relaxed));
  let notification = UNMutableNotificationContent::new();
  notification.setTitle(&NSString::from_str(content.title));
  notification.setBody(&NSString::from_str(content.body));
  if let Some(path) = content.click.and_then(std::path::Path::to_str) {
    let info = NSDictionary::<NSString, AnyObject>::from_slices(
      &[&*NSString::from_str(PATH_KEY)],
      &[&*NSString::from_str(path)],
    );
    // SAFETY: `userInfo` takes any property-list dictionary; this one maps a string to a string.
    unsafe { notification.setUserInfo(&Retained::cast_unchecked::<NSDictionary>(info)) };
  }
  if let Some(thumbnail) = content.thumbnail {
    match attachment(&id, thumbnail) {
      Ok(attachment) => notification.setAttachments(&NSArray::from_retained_slice(&[attachment])),
      Err(error) => {
        tracing::warn!(error = %format!("{error:#}"), "Notification shown without its thumbnail")
      },
    }
  }
  let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
    &NSString::from_str(&id),
    &notification,
    None,
  );
  let (added, answer) = oneshot::channel();
  let added = std::sync::Mutex::new(Some(added));
  let handler = RcBlock::new(move |error: *mut NSError| {
    reply(
      &added,
      described(error).map_or(Ok(()), |error| Err(anyhow!(error))),
    );
  });
  UNUserNotificationCenter::currentNotificationCenter()
    .addNotificationRequest_withCompletionHandler(&request, Some(&handler));
  (id, answer)
}

/// The description of an error macOS passes to a completion handler, if it passes one.
fn described(error: *mut NSError) -> Option<String> {
  // SAFETY: macOS passes a valid error or null, retained for the call.
  unsafe { Retained::retain(error) }.map(|error| error.localizedDescription().to_string())
}

/// Sends a completion handler's answer once; macOS calls each handler once.
fn reply(answer: &std::sync::Mutex<Option<oneshot::Sender<Result<()>>>>, outcome: Result<()>) {
  if let Some(answer) = answer.lock().ok().and_then(|mut answer| answer.take()) {
    let _ = answer.send(outcome);
  }
}

/// The thumbnail as an image attachment. macOS takes the file into its own store, so it is
/// written to a file of its own; one macOS refuses is deleted.
fn attachment(id: &str, thumbnail: &ThumbnailImage) -> Result<Retained<UNNotificationAttachment>> {
  let path = std::env::temp_dir().join(format!("{id}.png"));
  image::RgbaImage::from_raw(thumbnail.width, thumbnail.height, thumbnail.rgba.clone())
    .context("The thumbnail's pixels do not match its size")?
    .save(&path)
    .with_context(|| format!("Cannot write the thumbnail to {}", path.display()))?;
  let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
  // SAFETY: no options are passed.
  unsafe {
    UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
      &NSString::from_str(id),
      &url,
      None,
    )
  }
  .map_err(|error| {
    if let Err(removal) = std::fs::remove_file(&path) {
      tracing::debug!(%removal, "Cannot delete the refused thumbnail");
    }
    anyhow!("{}", error.localizedDescription())
  })
}

/// The Notification Center keeps its delegate weakly, so Flinch keeps it for good.
static DELEGATE: OnceLock<Retained<Delegate>> = OnceLock::new();

define_class!(
  /// Shows Flinch's notifications while Flinch is the active app too, and reveals a clicked
  /// notification's file.
  #[unsafe(super(NSObject))]
  #[name = "FlinchNotificationDelegate"]
  struct Delegate;

  unsafe impl NSObjectProtocol for Delegate {}

  unsafe impl UNUserNotificationCenterDelegate for Delegate {
    #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
    fn will_present(
      &self,
      _center: &UNUserNotificationCenter,
      _notification: &UNNotification,
      handler: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
    ) {
      handler.call((
        UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,
      ));
    }

    #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
    fn did_receive(
      &self,
      _center: &UNUserNotificationCenter,
      response: &UNNotificationResponse,
      handler: &DynBlock<dyn Fn()>,
    ) {
      crate::app::instance::notification_clicked();
      // SAFETY: a constant UserNotifications string.
      if *response.actionIdentifier() == *unsafe { UNNotificationDefaultActionIdentifier }
        && let Some(path) = clicked_path(response)
      {
        crate::app::runtime::spawn(async move {
          if let Err(error) = crate::app::platform::reveal_in_folder(path).await {
            tracing::warn!(error = %format!("{error:#}"), "Cannot open the capture's folder");
          }
        });
      }
      handler.call(());
    }
  }
);

// SAFETY: the delegate holds no state, and the Notification Center calls it from any thread.
unsafe impl Send for Delegate {}
// SAFETY: as above.
unsafe impl Sync for Delegate {}

impl Delegate {
  fn create() -> Retained<Self> {
    // SAFETY: a plain NSObject subclass without fields is made with `init`.
    unsafe { msg_send![Self::alloc(), init] }
  }
}

/// The file a clicked notification reveals.
fn clicked_path(response: &UNNotificationResponse) -> Option<PathBuf> {
  let info = response.notification().request().content().userInfo();
  let path = info
    .objectForKey(&NSString::from_str(PATH_KEY))?
    .downcast::<NSString>()
    .ok()?;
  Some(PathBuf::from(path.to_string()))
}
