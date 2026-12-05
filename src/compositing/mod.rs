pub mod backend;
pub mod compositor;
#[cfg(windows)]
pub mod dxgi_backend;
#[cfg(windows)]
pub mod gdi_fallback;
pub mod probe;

pub use backend::{CaptureBackend, FrameAcquireResult, MockCaptureBackend};
pub use compositor::{
  CaptureResult, CompositorConfig, MonitorSlice, MultiMonitorCompositor, SliceGeometry,
};
#[cfg(windows)]
pub use gdi_fallback::GdiMonitorBackend;
#[cfg(windows)]
pub use probe::probe_backend_for_monitor;
pub use probe::{ProbeResult, auto_crop_to_supported, probe_monitors};
