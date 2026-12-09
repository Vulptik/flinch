//! macOS recording backend: ScreenCaptureKit capture (`stream`), VideoToolbox H.264
//! (`encoder`), and the software pipeline's CPU pictures and fragmented MP4 writer
//! (`crate::software`).
pub mod audio;
pub(crate) mod clicks;
pub(crate) mod encoder;
pub(crate) mod media;
mod sck;
pub(crate) mod session;
mod stream;
pub mod supervisor;
pub mod worker;

pub use worker::{DISPLAY_ARGUMENT, SYNTHETIC_ARGUMENT, worker};
