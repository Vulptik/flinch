//! Linux recording backend pieces.
pub(crate) mod audio;
mod encoder;
pub(crate) mod media;
mod pipewire;
pub(crate) mod session;
pub mod supervisor;
pub mod worker;
pub(crate) mod x11;
pub mod x264;

pub use worker::{
  PIPEWIRE_NODE_ARGUMENT, PIPEWIRE_SIZE_ARGUMENT, SYNTHETIC_ARGUMENT, X11_SCREEN_ARGUMENT, worker,
};
