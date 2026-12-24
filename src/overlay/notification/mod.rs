#[cfg(target_os = "linux")]
#[path = "card_linux.rs"]
mod card;
#[cfg(windows)]
mod manager;
#[cfg(target_os = "linux")]
#[path = "manager_linux.rs"]
mod manager;
#[cfg(target_os = "macos")]
#[path = "manager_macos.rs"]
mod manager;
#[cfg(not(windows))]
mod queue;
#[cfg(windows)]
mod renderer;
mod sound;
pub mod thumbnail;
mod types;

#[cfg(windows)]
pub use manager::NotificationManager;
#[cfg(not(windows))]
pub(crate) use manager::settings_applied;
#[cfg(not(windows))]
pub(crate) use manager::show_text as show_desktop_text;
#[cfg(not(windows))]
pub use queue::NotificationManager;
#[cfg(target_os = "linux")]
#[path = "recording_linux.rs"]
mod recording;
#[cfg(target_os = "linux")]
pub(crate) use recording::update as update_recording_notice;
/// The offscreen replay renders its toasts with the production layout.
#[cfg(all(test, windows))]
pub(crate) use renderer::render_toast;
pub use thumbnail::build_thumbnail_image;
pub use types::{
  ClickAction, NOTIFICATION_THUMB_SIZE, NotificationPosition, NotificationRequest,
  ProcessingFeedback, ThumbnailImage,
};
