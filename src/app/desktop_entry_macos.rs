//! How this copy was installed, as Settings names it. The app from the disk image is an installer
//! copy, as on Windows: Settings checks for updates and links to the download. A bare binary, as
//! `cargo run` starts it, reports no channel, as on unpackaged Linux.

pub(crate) fn channel() -> &'static str {
  if objc2_foundation::NSBundle::mainBundle()
    .bundleIdentifier()
    .is_some()
  {
    "installer"
  } else {
    ""
  }
}
