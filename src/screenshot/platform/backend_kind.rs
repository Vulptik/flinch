/// Which capture backend an active recording is using.
/// Stored as AtomicU8 for cheap, lock-free reads from screenshot code.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CaptureBackendKind {
  /// Desktop Duplication API (DXGI). Default for video.
  Dxgi = 1,
  /// Windows Graphics Capture. Fallback when DXGI unavailable.
  Wgc = 2,
  /// GDI BitBlt. Last-resort fallback (RDP, headless, no GPU).
  Gdi = 3,
}
