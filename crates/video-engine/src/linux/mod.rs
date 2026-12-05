//! Linux recording backend pieces.
mod aac;
pub(crate) mod audio;
mod encoder;
pub mod gif;
pub(crate) mod media;
pub mod mp4;
mod pipewire;
pub(crate) mod session;
pub mod supervisor;
pub mod worker;
pub mod x264;

pub use worker::{PIPEWIRE_NODE_ARGUMENT, SYNTHETIC_ARGUMENT, worker};
