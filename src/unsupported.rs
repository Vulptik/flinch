//! Explicit errors for features not yet ported to this platform. Each caller names the feature, so
//! a failure says what is missing instead of silently doing nothing.

#[cfg(target_os = "linux")]
const PLATFORM: &str = "Linux";
#[cfg(target_os = "macos")]
const PLATFORM: &str = "macOS";

pub(crate) fn unsupported(feature: &str) -> anyhow::Error {
  anyhow::anyhow!("{feature} is not available on {PLATFORM} yet")
}

/// The same error as a message, for boundaries that return `Result<T, String>`.
#[cfg(target_os = "linux")]
pub(crate) fn unsupported_message(feature: &str) -> String {
  unsupported(feature).to_string()
}
