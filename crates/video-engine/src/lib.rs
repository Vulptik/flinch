//! Isolated Windows recording engine. No UI, global hooks or FFmpeg dependencies.
pub mod artifact;
pub mod audio;
pub mod clicks;
pub mod client;
mod control;
pub mod convert;
pub mod gif;
pub mod host;
pub mod interop;
pub mod keyframes;
pub mod limits;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod metrics;
pub mod progressive;
pub mod protocol;
mod recorder;
pub mod recovery;
pub mod session;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod software;
pub mod supervisor;
pub mod thumbnail;
pub mod time;
mod timeline;
pub mod types;
mod watchdog;
#[cfg(windows)]
pub mod windows;
mod worker;
mod writer;

pub use types::{EngineError, ErrorKind, Result};
