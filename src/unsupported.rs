//! Explicit errors for features not yet ported to Linux. Each caller names the feature, so a
//! failure says what is missing instead of silently doing nothing.

pub(crate) fn unsupported(feature: &str) -> anyhow::Error {
  anyhow::anyhow!("{feature} is not available on Linux yet")
}

/// The same error as a message, for boundaries that return `Result<T, String>`.
pub(crate) fn unsupported_message(feature: &str) -> String {
  unsupported(feature).to_string()
}
