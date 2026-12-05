#[cfg(windows)]
mod manager;
#[cfg(not(windows))]
#[path = "manager_linux.rs"]
mod manager;
#[cfg(windows)]
mod renderer;
mod sound;
pub mod thumbnail;
mod types;

pub use manager::NotificationManager;
#[cfg(not(windows))]
pub(crate) use manager::duration_managed_by_desktop;
#[cfg(not(windows))]
pub(crate) use manager::show_text as show_desktop_text;
#[cfg(not(windows))]
#[path = "recording_linux.rs"]
mod recording;
#[cfg(not(windows))]
pub(crate) use recording::update as update_recording_notice;
/// The offscreen replay renders its toasts with the production layout.
#[cfg(all(test, windows))]
pub(crate) use renderer::render_toast;
pub use thumbnail::build_thumbnail_image;
pub use types::{
  ClickAction, NOTIFICATION_THUMB_SIZE, NotificationPosition, NotificationRequest,
  ProcessingFeedback, ThumbnailImage,
};
