//! Windows recording sessions: the Prepare sequence over D3D11, capture and encoder tier
//! selection, and the [`Direct3D`] pieces the shared session loop ([`crate::recorder`]) drives.
use super::{
  audio_service::AudioService,
  capture::{Acquisition, Capture, Composite, PointerShape},
  encoding::EncoderService,
  gpu::{self, Gpu},
  mux::Writer,
};
use crate::{
  EngineError, ErrorKind, Result,
  artifact::{self, SessionArtifact},
  control::Interrupts,
  limits,
  recorder::{
    CaptureSource, ClickOverlay, CursorLayer, DisplaySource, GpuClock, Media, Pacer, Picture,
    ResourceSource, VideoEncoder,
  },
  time,
  types::*,
  watchdog::Watchdog,
};
#[cfg(test)]
use crate::{
  control::Inbox,
  protocol::{self, Command, Event, Request},
  watchdog::Stage,
  worker::{beat, failure, run_session},
};
#[cfg(test)]
use std::sync::{
  atomic::{AtomicBool, Ordering},
  mpsc,
};
use std::{
  sync::Arc,
  time::{Duration, Instant},
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// A captured output and its offset in the desktop cache.
type Placed = (gpu::Output, (u32, u32));
struct NativeDisplay {
  outputs: Vec<Placed>,
  synthetic: bool,
}
/// Windows withdrew desktop duplication (mode change, secure desktop, another fullscreen owner).
fn access_lost(error: &EngineError) -> bool {
  error.native_code == Some(windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST.0)
}
/// One capture part per output; a part that cannot be created fails the whole composite.
fn composite_capture(gpu: &Gpu, outputs: &[Placed], spec: &SessionSpec) -> Result<Composite> {
  outputs
    .iter()
    .map(|(output, origin)| Capture::new_at(gpu, output, spec.capture, spec.cursor, *origin))
    .collect::<Result<Vec<_>>>()
    .map(Composite::new)
}
impl DisplaySource<Direct3D> for NativeDisplay {
  fn memory(&self) -> Result<Option<crate::metrics::resources::GpuMemory>> {
    use windows::{Win32::Graphics::Dxgi::*, core::Interface};
    let Some((output, _)) = self.outputs.first() else {
      return Ok(None);
    };
    let adapter: IDXGIAdapter3 = match output.adapter.cast() {
      Ok(adapter) => adapter,
      Err(error) if error.code() == windows::Win32::Foundation::E_NOINTERFACE => return Ok(None),
      Err(error) => return Err(EngineError::native("GPU memory observer", error)),
    };
    let mut memory = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: read-only process-local accounting on this session's retained adapter, with a live output.
    unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut memory) }
      .map_err(|error| EngineError::native("GPU memory query", error))?;
    Ok(Some(crate::metrics::resources::GpuMemory {
      local_usage_bytes: memory.CurrentUsage,
      local_budget_bytes: memory.Budget,
      local_reservation_bytes: memory.CurrentReservation,
      local_available_reservation_bytes: memory.AvailableForReservation,
    }))
  }
  fn check(&self, _: &Gpu) -> Result<()> {
    if self.synthetic {
      return Ok(());
    }
    super::session_status::check()?;
    for (output, _) in &self.outputs {
      // SAFETY: read-only descriptor query on the retained output; it never captures the desktop.
      let desc = unsafe { output.output.GetDesc1() }
        .map_err(|e| EngineError::native("display topology", e))?;
      let rect = desc.DesktopCoordinates;
      let info = &output.info;
      if !desc.AttachedToDesktop.as_bool()
        || (rect.left, rect.top) != (info.x, info.y)
        || rect.right - rect.left != info.width as i32
        || rect.bottom - rect.top != info.height as i32
        || desc.ColorSpace.0 as u32 != info.color_space
        || desc.Rotation.0 as u32 != info.rotation
      {
        return Err(EngineError::new(
          ErrorKind::DeviceLost,
          "display topology",
          format!(
            "Display {} detached or changed position, dimensions, rotation or color space",
            info.id
          ),
        ));
      }
    }
    Ok(())
  }
  fn recreate(&self, gpu: &Gpu, spec: &SessionSpec) -> Result<Composite> {
    composite_capture(gpu, &self.outputs, spec)
  }
}
/// Native owners acquired during Prepare. Quiet tests substitute COM doubles and run the same stages.
trait Platform {
  fn display(&mut self, spec: &SessionSpec) -> Result<MonitorInfo>;
  fn gpu(&mut self, info: &MonitorInfo, region: Option<Region>, fps: u32) -> Result<Gpu>;
  fn capture(&mut self, gpu: &Gpu, spec: &SessionSpec) -> Result<Composite>;
  fn compositor(
    &mut self,
    gpu: &Gpu,
    shader: super::cursor::ShaderCompile,
  ) -> Result<super::cursor::CursorCompositor>;
  /// Click highlights for a picture whose top-left lies at `origin` on the virtual screen.
  fn clicks(
    &mut self,
    gpu: &Gpu,
    origin: (i32, i32),
    shaders: super::cursor::ShaderCompile<super::clicks::Shaders>,
  ) -> Result<super::clicks::ClickLayer>;
  fn encoder(
    &mut self,
    gpu: &Gpu,
    info: &MonitorInfo,
    spec: &SessionSpec,
    watchdog: Arc<Watchdog>,
  ) -> Result<EncoderService>;
  fn audio(&mut self, spec: &SessionSpec, watchdog: Arc<Watchdog>) -> Result<AudioService>;
  /// DWM's composition period (the clock that stamps presents), for the hybrid sync policy.
  fn composition_period(&mut self) -> Result<Option<u64>>;
  fn source(self, spec: &SessionSpec) -> Result<Box<dyn DisplaySource<Direct3D>>>;
}
struct NativePlatform {
  outputs: Vec<Placed>,
}
impl NativePlatform {
  fn adapter(&self) -> Result<&windows::Win32::Graphics::Dxgi::IDXGIAdapter1> {
    self
      .outputs
      .first()
      .map(|(output, _)| &output.adapter)
      .ok_or_else(|| EngineError::protocol("Prepare used the display before selecting it"))
  }
}
impl Platform for NativePlatform {
  fn display(&mut self, spec: &SessionSpec) -> Result<MonitorInfo> {
    if gpu::os_build()? < 19041 {
      return Err(EngineError::new(
        ErrorKind::Capability,
        "OS",
        "Windows build 19041 is required",
      ));
    }
    let mut outputs: Vec<Option<gpu::Output>> = gpu::outputs()?.into_iter().map(Some).collect();
    let infos: Vec<MonitorInfo> = outputs.iter().flatten().map(|o| o.info.clone()).collect();
    let indices = select_outputs(&infos, spec)?;
    let (canvas, origins) = canvas(&indices.iter().map(|i| &infos[*i]).collect::<Vec<_>>())?;
    let placed: Vec<(i64, i64, i64, i64)> = indices
      .iter()
      .map(|index| {
        let info = &infos[*index];
        let (x, y) = (i64::from(info.x), i64::from(info.y));
        (x, y, x + i64::from(info.width), y + i64::from(info.height))
      })
      .collect();
    if let Some(uncovered) = uncovered_pixels(&canvas, spec.region, &placed) {
      eprintln!("Spanned area: {uncovered} pixels lie on no display and record black");
    }
    self.outputs = indices
      .iter()
      .zip(origins)
      .map(|(index, origin)| {
        outputs
          .get_mut(*index)
          .and_then(Option::take)
          .map(|output| (output, origin))
          .ok_or_else(|| EngineError::protocol("Selected display left the inventory"))
      })
      .collect::<Result<_>>()?;
    Ok(canvas)
  }
  fn gpu(&mut self, info: &MonitorInfo, region: Option<Region>, fps: u32) -> Result<Gpu> {
    Gpu::new(self.adapter()?, info.width, info.height, region, fps)
  }
  fn capture(&mut self, gpu: &Gpu, spec: &SessionSpec) -> Result<Composite> {
    composite_capture(gpu, &self.outputs, spec)
  }
  fn compositor(
    &mut self,
    gpu: &Gpu,
    shader: super::cursor::ShaderCompile,
  ) -> Result<super::cursor::CursorCompositor> {
    super::cursor::CursorCompositor::with_bytecode(gpu, &shader.wait(limits::PREPARE_TIMEOUT)?)
  }
  fn clicks(
    &mut self,
    gpu: &Gpu,
    origin: (i32, i32),
    shaders: super::cursor::ShaderCompile<super::clicks::Shaders>,
  ) -> Result<super::clicks::ClickLayer> {
    // Marks are sized for the display under the picture's center.
    let center = |start: i32, length: u32| start.saturating_add((length / 2) as i32);
    let scale = super::clicks::scale_at(
      center(origin.0, gpu.source_width),
      center(origin.1, gpu.source_height),
    )?;
    let painter = super::clicks::ClickPainter::new(gpu, &shaders.wait(limits::PREPARE_TIMEOUT)?)?;
    Ok(super::clicks::ClickLayer::new(painter, scale, origin))
  }
  fn encoder(
    &mut self,
    gpu: &Gpu,
    info: &MonitorInfo,
    spec: &SessionSpec,
    watchdog: Arc<Watchdog>,
  ) -> Result<EncoderService> {
    EncoderService::new_with_watchdog(
      &gpu.device,
      info.adapter_luid,
      (gpu.width, gpu.height),
      spec,
      gpu.conversion(),
      watchdog,
    )
  }
  fn audio(&mut self, spec: &SessionSpec, watchdog: Arc<Watchdog>) -> Result<AudioService> {
    AudioService::new_with_watchdog(
      spec.capture == CaptureKind::Synthetic,
      super::audio_service::Inputs::of(spec),
      watchdog,
    )
  }
  fn composition_period(&mut self) -> Result<Option<u64>> {
    gpu::composition_period()
  }
  fn source(self, spec: &SessionSpec) -> Result<Box<dyn DisplaySource<Direct3D>>> {
    if self.outputs.is_empty() {
      return Err(EngineError::protocol(
        "Prepare finished without a selected display",
      ));
    }
    Ok(Box::new(NativeDisplay {
      outputs: self.outputs,
      synthetic: spec.capture == CaptureKind::Synthetic,
    }))
  }
}
/// Capture backends tried in order. Duplication is the fastest path and feeds the GPU cursor
/// compositor; WGC covers displays that duplication refuses (for example cross-adapter outputs).
fn capture_candidates(requested: CaptureKind) -> Vec<CaptureKind> {
  match requested {
    CaptureKind::Auto => vec![CaptureKind::Dxgi, CaptureKind::Wgc],
    explicit => vec![explicit],
  }
}
/// Selected once during Prepare: a later failure of the chosen backend recreates that backend only.
/// A duplication backend with another backend after it must also deliver a first frame, so one that
/// opens but stays silent falls back instead of failing at Start.
fn select_capture(
  platform: &mut impl Platform,
  gpu: &Gpu,
  spec: &SessionSpec,
  interrupts: &Interrupts,
) -> Result<(Composite, CaptureTierReport)> {
  let mut tier = CaptureTierReport {
    requested: spec.capture,
    ..Default::default()
  };
  let candidates = capture_candidates(spec.capture);
  let last = candidates.len().saturating_sub(1);
  for (index, candidate) in candidates.into_iter().enumerate() {
    let attempt = SessionSpec {
      capture: candidate,
      ..spec.clone()
    };
    let opened = platform.capture(gpu, &attempt).and_then(|mut capture| {
      // WGC delivers only after StartCapture, so only duplication is probed here.
      if index < last && candidate.is_duplication() {
        first_frame(&mut capture, gpu, interrupts, limits::CAPTURE_PROBE_TIMEOUT)?;
      }
      Ok(capture)
    });
    match opened {
      Ok(capture) => {
        tier.selected = Some(candidate);
        return Ok((capture, tier));
      },
      Err(error) if error.kind == ErrorKind::Cancelled => return Err(error),
      Err(error) => tier.rejected.push(CaptureRejection {
        capture: candidate,
        error,
      }),
    }
  }
  Err(capture_rejection(spec.capture, tier.rejected))
}
/// Acquire until the capture holds a frame, within `timeout`. The frame stays in the desktop cache,
/// so Start begins from it; its presents are not counted toward the recording's frame trace.
fn first_frame(
  capture: &mut Composite,
  gpu: &Gpu,
  interrupts: &Interrupts,
  timeout: Duration,
) -> Result<()> {
  let start = Instant::now();
  loop {
    interrupts.checkpoint("capture probe", false)?;
    capture.acquire(gpu)?;
    if capture.valid {
      capture.take_presents();
      return Ok(());
    }
    if start.elapsed() > timeout {
      return Err(EngineError::new(
        ErrorKind::Timeout,
        "capture probe",
        format!("No capture frame arrived within {} ms", timeout.as_millis()),
      ));
    }
    std::thread::sleep(Duration::from_millis(1));
  }
}
/// Every automatic backend unsupported here is one typed unavailability; otherwise the first real
/// failure is primary, since an unsupported tier only says it does not apply (each cause is kept).
fn capture_rejection(requested: CaptureKind, mut rejected: Vec<CaptureRejection>) -> EngineError {
  let unavailable = requested == CaptureKind::Auto
    && !rejected.is_empty()
    && rejected
      .iter()
      .all(|r| r.error.kind == ErrorKind::Capability);
  rejected.sort_by_key(|r| r.error.kind == ErrorKind::Capability);
  let error = first_rejection(
    rejected
      .into_iter()
      .map(|rejection| (format!("{:?}", rejection.capture), rejection.error)),
    "No capture backend was attempted",
  );
  if unavailable {
    EngineError::new(
      ErrorKind::Capability,
      crate::types::CAPTURE_UNAVAILABLE_STAGE,
      format!("{}: {}", error.stage, error.reason),
    )
  } else {
    error
  }
}
/// The highest tier's original cause stays primary; lower tiers are appended.
fn first_rejection(
  rejected: impl IntoIterator<Item = (String, EngineError)>,
  empty: &str,
) -> EngineError {
  let mut rejected = rejected.into_iter();
  let Some((_, mut error)) = rejected.next() else {
    return EngineError::protocol(empty);
  };
  for (tier, rejection) in rejected {
    error
      .reason
      .push_str(&format!("; {tier} also rejected: {rejection}"));
  }
  error
}
/// Tiers tried in order. Each vendor encoder needs the display's own adapter; the hardware MF
/// encoder joins automatic selection only after acceptance (it stalls on the tested AMD driver).
fn encoder_candidates(requested: EncoderKind, vendor_id: u32) -> Vec<EncoderKind> {
  match requested {
    EncoderKind::Auto => match vendor_encoder(vendor_id) {
      Some(vendor) => vec![vendor, EncoderKind::Software],
      None => vec![EncoderKind::Software],
    },
    explicit => vec![explicit],
  }
}
/// Selected once during Prepare: a later failure of the chosen encoder is a session failure.
fn select_encoder(
  platform: &mut impl Platform,
  gpu: &Gpu,
  info: &MonitorInfo,
  spec: &SessionSpec,
  watchdog: &Arc<Watchdog>,
) -> Result<(EncoderService, TierReport)> {
  let mut tier = TierReport {
    requested: spec.encoder,
    ..Default::default()
  };
  for candidate in encoder_candidates(spec.encoder, info.vendor_id) {
    let attempt = SessionSpec {
      encoder: candidate,
      ..spec.clone()
    };
    match platform.encoder(gpu, info, &attempt, watchdog.clone()) {
      Ok(encoder) => {
        tier.selected = Some(candidate);
        return Ok((encoder, tier));
      },
      Err(error) if error.kind == ErrorKind::Cancelled => return Err(error),
      Err(error) => tier.rejected.push(TierRejection {
        encoder: candidate,
        error,
      }),
    }
  }
  Err(first_rejection(
    tier
      .rejected
      .into_iter()
      .map(|rejection| (format!("{:?}", rejection.encoder), rejection.error)),
    "No encoder tier was attempted",
  ))
}
/// Pick the requested attached display. Only the AMF encoder requires the display's AMD adapter.
fn select_output<'a>(
  outputs: impl IntoIterator<Item = &'a MonitorInfo>,
  spec: &SessionSpec,
) -> Result<usize> {
  let (index, info) = outputs
    .into_iter()
    .enumerate()
    .find(|(_, info)| {
      if spec.monitor == "primary" {
        info.x == 0 && info.y == 0
      } else if let Some((x, y, width, height)) = monitor_geometry(&spec.monitor) {
        (info.x, info.y, info.width, info.height) == (x, y, width, height)
      } else {
        info.id.eq_ignore_ascii_case(&spec.monitor)
      }
    })
    .ok_or_else(|| {
      EngineError::new(
        ErrorKind::Capability,
        "monitor",
        "Requested attached monitor was not found",
      )
    })?;
  if let Some(vendor) = encoder_vendor(spec.encoder)
    && vendor.id != info.vendor_id
  {
    return Err(EngineError::new(
      ErrorKind::Capability,
      "adapter",
      format!(
        "{:?} requires the display's {} adapter",
        spec.encoder, vendor.name
      ),
    ));
  }
  Ok(index)
}
pub(super) struct Vendor {
  pub id: u32,
  pub name: &'static str,
}
/// The adapter vendor a hardware encoder runs on (PCI vendor IDs).
pub(super) fn encoder_vendor(encoder: EncoderKind) -> Option<Vendor> {
  match encoder {
    EncoderKind::Amf => Some(Vendor {
      id: 0x1002,
      name: "AMD",
    }),
    EncoderKind::Nvenc => Some(Vendor {
      id: 0x10de,
      name: "NVIDIA",
    }),
    EncoderKind::Qsv => Some(Vendor {
      id: 0x8086,
      name: "Intel",
    }),
    EncoderKind::MediaFoundation | EncoderKind::Software | EncoderKind::Auto => None,
  }
}
/// The vendor encoder automatic selection tries first on an adapter.
fn vendor_encoder(vendor_id: u32) -> Option<EncoderKind> {
  [EncoderKind::Amf, EncoderKind::Nvenc, EncoderKind::Qsv]
    .into_iter()
    .find(|encoder| encoder_vendor(*encoder).is_some_and(|vendor| vendor.id == vendor_id))
}
/// The requested display, then each spanned one. Every display must be attached and listed once,
/// and share the first display's adapter: cross-adapter composition has no accepted path yet.
fn select_outputs(infos: &[MonitorInfo], spec: &SessionSpec) -> Result<Vec<usize>> {
  let first = select_output(infos, spec)?;
  let mut indices = vec![first];
  for id in &spec.span {
    let index = select_output(
      infos,
      &SessionSpec {
        monitor: id.clone(),
        ..spec.clone()
      },
    )?;
    if indices.contains(&index) {
      return Err(EngineError::protocol("A display is listed twice"));
    }
    if infos[index].adapter_luid != infos[first].adapter_luid {
      return Err(EngineError::new(
        ErrorKind::Capability,
        "span",
        "Recording across displays on different graphics adapters is not supported yet",
      ));
    }
    indices.push(index);
  }
  Ok(indices)
}
/// The outputs' bounding box as one canvas, and each output's offset in it. The canvas keeps the
/// first output's adapter and properties; a single output is its own canvas.
fn canvas(infos: &[&MonitorInfo]) -> Result<(MonitorInfo, Vec<(u32, u32)>)> {
  let first = *infos
    .first()
    .ok_or_else(|| EngineError::protocol("No display selected"))?;
  if infos.len() == 1 {
    return Ok((first.clone(), vec![(0, 0)]));
  }
  let edges = |info: &MonitorInfo| {
    let (x, y) = (i64::from(info.x), i64::from(info.y));
    (x, y, x + i64::from(info.width), y + i64::from(info.height))
  };
  let (mut left, mut top, mut right, mut bottom) = edges(first);
  for info in infos {
    let (l, t, r, b) = edges(info);
    (left, top, right, bottom) = (left.min(l), top.min(t), right.max(r), bottom.max(b));
  }
  let size = |value: i64| u32::try_from(value).map_err(|e| EngineError::protocol(e.to_string()));
  let origins = infos
    .iter()
    .map(|info| {
      Ok((
        size(i64::from(info.x) - left)?,
        size(i64::from(info.y) - top)?,
      ))
    })
    .collect::<Result<Vec<_>>>()?;
  let position =
    |value: i64| i32::try_from(value).map_err(|e| EngineError::protocol(e.to_string()));
  Ok((
    MonitorInfo {
      id: infos
        .iter()
        .map(|info| info.id.as_str())
        .collect::<Vec<_>>()
        .join("+"),
      x: position(left)?,
      y: position(top)?,
      width: size(right - left)?,
      height: size(bottom - top)?,
      ..first.clone()
    },
    origins,
  ))
}
/// Pixels of the recorded area (the region, or the whole canvas) that no display covers, when any.
/// Displays never overlap on a Windows desktop, so covered areas add up.
fn uncovered_pixels(
  canvas: &MonitorInfo,
  region: Option<Region>,
  displays: &[(i64, i64, i64, i64)],
) -> Option<u64> {
  let (x, y) = (i64::from(canvas.x), i64::from(canvas.y));
  let (left, top, right, bottom) = match region {
    Some(r) => {
      let (l, t) = (x + i64::from(r.x), y + i64::from(r.y));
      (l, t, l + i64::from(r.width), t + i64::from(r.height))
    },
    None => (
      x,
      y,
      x + i64::from(canvas.width),
      y + i64::from(canvas.height),
    ),
  };
  let covered: i64 = displays
    .iter()
    .map(|(l, t, r, b)| {
      (right.min(*r) - left.max(*l)).max(0) * (bottom.min(*b) - top.max(*t)).max(0)
    })
    .sum();
  u64::try_from((right - left) * (bottom - top) - covered)
    .ok()
    .filter(|uncovered| *uncovered > 0)
}
/// An application monitor identity `x,y,WxH` in virtual-desktop pixels: an exact output rectangle.
pub(crate) fn monitor_geometry(monitor: &str) -> Option<(i32, i32, u32, u32)> {
  let mut parts = monitor.splitn(3, ',');
  let x = parts.next()?.trim().parse().ok()?;
  let y = parts.next()?.trim().parse().ok()?;
  let (width, height) = parts.next()?.trim().split_once('x')?;
  Some((x, y, width.parse().ok()?, height.parse().ok()?))
}
/// Consecutive stage durations against one monotonic origin, so stages sum to at most the total.
struct StageClock {
  origin: Instant,
  last: Instant,
}
impl StageClock {
  fn new() -> Self {
    let origin = Instant::now();
    Self {
      origin,
      last: origin,
    }
  }
  fn lap(&mut self) -> u64 {
    let now = Instant::now();
    let elapsed = now.duration_since(self.last).as_micros() as u64;
    self.last = now;
    elapsed
  }
  fn total(&self) -> u64 {
    self.last.duration_since(self.origin).as_micros() as u64
  }
}

pub(crate) type PreparedSession = crate::recorder::PreparedSession<Direct3D>;
impl PreparedSession {
  #[cfg(test)]
  pub fn new(spec: SessionSpec) -> Result<Self> {
    Self::with_interrupts(
      spec,
      Arc::new(Interrupts::default()),
      Arc::new(Watchdog::default()),
    )
  }
  fn with_interrupts(
    spec: SessionSpec,
    interrupts: Arc<Interrupts>,
    watchdog: Arc<Watchdog>,
  ) -> Result<Self> {
    Self::prepare(
      spec,
      interrupts,
      watchdog,
      NativePlatform {
        outputs: Vec::new(),
      },
    )
  }
  /// The one Prepare sequence. Lab provenance (binary hash, AAC calibration) is not part of it;
  /// the supervisor records that after the terminal result.
  fn prepare(
    mut spec: SessionSpec,
    interrupts: Arc<Interrupts>,
    watchdog: Arc<Watchdog>,
    mut platform: impl Platform,
  ) -> Result<Self> {
    interrupts.checkpoint("prepare", false)?;
    let mut clock = StageClock::new();
    let mut stages = crate::metrics::PrepareStages::default();
    spec.validate()?;
    // Device-independent; it overlaps display, GPU and capture creation instead of following them.
    // Automatic capture starts it speculatively and drops it when WGC (which draws the cursor) wins.
    let mut cursor_shader =
      if spec.cursor && (spec.capture.is_duplication() || spec.capture == CaptureKind::Auto) {
        Some(super::cursor::ShaderCompile::start()?)
      } else {
        None
      };
    let click_shaders = if spec.clicks {
      Some(super::clicks::start_compile()?)
    } else {
      None
    };
    stages.validate_us = clock.lap();
    let info = platform.display(&spec)?;
    if spec.region.is_none() && (info.width % 2 == 1 || info.height % 2 == 1) {
      // NV12 needs an even picture: an odd display records its largest even area, as the
      // app's area rounding does, and the crop is explicit in the session's recorded spec.
      spec.region = Some(Region {
        x: 0,
        y: 0,
        width: info.width & !1,
        height: info.height & !1,
      });
    }
    if let Some(region) = spec.region {
      // Fail before any session file exists; the crop is display-relative and never clipped.
      // A rotated display's desktop cache is upright, so its regions crop like any other.
      region.within(info.width, info.height)?;
    }
    stages.display_us = clock.lap();
    interrupts.checkpoint("prepare display", false)?;
    let artifact = SessionArtifact::create(&spec)?;
    let recovery_directory = artifact.directory.clone();
    (|| {
      let journal = artifact::Journal::open(&artifact.directory.join("measurements.jsonl"))?;
      artifact::write_json(&artifact.directory.join("capabilities.json"), &info)?;
      stages.artifact_us = clock.lap();
      let gpu = platform.gpu(&info, spec.region, spec.fps)?;
      if !spec.span.is_empty() {
        gpu.clear_desktop()?;
      }
      stages.gpu_us = clock.lap();
      interrupts.checkpoint("prepare GPU", false)?;
      let (capture, capture_tier) = select_capture(&mut platform, &gpu, &spec, &interrupts)?;
      let spec = SessionSpec {
        capture: capture_tier
          .selected
          .ok_or_else(|| EngineError::protocol("Capture selected without a backend"))?,
        ..spec
      };
      stages.capture_us = clock.lap();
      let shader = cursor_shader
        .take()
        .filter(|_| spec.capture.is_duplication());
      let compositor = if let Some(shader) = shader {
        let compositor = platform.compositor(&gpu, shader)?;
        stages.cursor_us = Some(clock.lap());
        Some(compositor)
      } else {
        None
      };
      let clicks = match click_shaders {
        Some(shaders) => Some(platform.clicks(&gpu, (info.x, info.y), shaders)?),
        None => None,
      };
      interrupts.checkpoint("prepare capture", false)?;
      let (encoder, tier) = select_encoder(&mut platform, &gpu, &info, &spec, &watchdog)?;
      let spec = SessionSpec {
        encoder: tier
          .selected
          .ok_or_else(|| EngineError::protocol("Encoder selected without a tier"))?,
        ..spec
      };
      stages.encoder_us = clock.lap();
      interrupts.checkpoint("prepare encoder", false)?;
      let aac = if spec.audio_track() {
        let audio = platform.audio(&spec, watchdog.clone())?;
        stages.audio_us = Some(clock.lap());
        Some(audio)
      } else {
        None
      };
      artifact::write_json(
        &artifact.directory.join("source-formats.json"),
        &serde_json::json!({
          "capture":spec.capture,"encoder":spec.encoder,"monitor":info.id,"tones":capture.tones(),
          "audio_mode":spec.audio_mode(),
          "audio":aac.as_ref().and_then(|audio|audio.source.as_ref()),
          "microphone":aac.as_ref().and_then(|audio|audio.microphone_source.as_ref()),
        }),
      )?;
      interrupts.checkpoint("prepare audio", false)?;
      let gpu_timers = super::telemetry::GpuTimers::new(&gpu.device)?;
      let resources = super::telemetry::ResourceSampler::new()?;
      let composition = if spec.capture == CaptureKind::Synthetic {
        Ok(None)
      } else {
        platform.composition_period()
      };
      let display = platform.source(&spec)?;
      stages.reports_us = clock.lap();
      stages.total_us = clock.total();
      let mut timings = super::telemetry::Timings::default();
      timings.prepare.record(stages.total_us);
      let snapshot = SessionSnapshot {
        state: SessionState::Ready,
        texture_bytes: gpu.bytes,
        surfaces: gpu.surfaces.len() as u32,
        prepare_stages: Some(stages),
        tier: Some(tier),
        capture_tier: Some(capture_tier),
        conversion: Some(gpu.conversion()),
        ..Default::default()
      };
      // Without composition timing the session keeps the fixed grid, and says why.
      let phase_lock = match composition {
        Ok(period) => time::PhaseLock::for_composition(spec.fps, period),
        Err(error) => {
          eprintln!("Fixed slot grid: {error}");
          None
        },
      };
      Self::assemble(crate::recorder::Prepared {
        capture,
        encoder,
        aac,
        compositor,
        clicks,
        gpu,
        artifact,
        snapshot,
        spec,
        phase_lock,
        display,
        timings,
        gpu_timers,
        resources,
        journal,
        interrupts,
        watchdog,
      })
    })()
    .map_err(|mut error: EngineError| {
      error.recoverable_path = Some(recovery_directory);
      error
    })
  }
}
/// Windows' session pieces: D3D11 capture and conversion, the encoder tiers, the fragmented MP4
/// sink writer and WASAPI audio.
pub(crate) struct Direct3D;
impl Media for Direct3D {
  type Gpu = Gpu;
  type Capture = Composite;
  type Compositor = super::cursor::CursorCompositor;
  type Clicks = super::clicks::ClickLayer;
  type GpuTimers = super::telemetry::GpuTimers;
  type Encoder = EncoderService;
  type Writer = Writer;
  type Audio = AudioService;
  type Resources = super::telemetry::ResourceSampler;
  type Waiter = super::timer::Waiter;
  fn qpc() -> Result<u64> {
    super::qpc()
  }
  fn access_lost(error: &EngineError) -> bool {
    access_lost(error)
  }
  fn access_denied(error: &EngineError) -> bool {
    error.native_code == Some(windows::Win32::Foundation::E_ACCESSDENIED.0)
  }
  fn waiter() -> Result<Self::Waiter> {
    super::timer::Waiter::new()
  }
}
impl Picture for Gpu {
  type Texture = ID3D11Texture2D;
  fn desktop(&self) -> &ID3D11Texture2D {
    &self.desktop
  }
  fn surfaces(&self) -> &[ID3D11Texture2D] {
    &self.surfaces
  }
  fn width(&self) -> u32 {
    self.width
  }
  fn height(&self) -> u32 {
    self.height
  }
  fn copy_surface(&self, target: u32, source: u32) {
    // SAFETY: both textures remain immutable to the CPU; target was returned by its native sample owner.
    unsafe {
      self.context.CopyResource(
        &self.surfaces[target as usize],
        &self.surfaces[source as usize],
      );
    }
  }
  fn convert(&self, source: &ID3D11Texture2D, slot: usize) -> Result<()> {
    Gpu::convert(self, source, slot)
  }
  fn flush(&self) {
    // SAFETY: publish recorded GPU commands before the encoder's native owner consumes
    // the texture. Flush submits work; it does not wait for GPU completion or read pixels.
    unsafe {
      self.context.Flush();
    }
  }
  fn last_frame(
    &self,
    slot: u32,
    directory: &std::path::Path,
  ) -> Result<crate::thumbnail::Thumbnail> {
    super::thumbnail::last_frame(self, slot, directory)
  }
}
impl CaptureSource<Gpu> for Composite {
  fn start(&self) -> Result<()> {
    Composite::start(self)
  }
  fn stop(&mut self) -> Result<()> {
    Composite::stop(self)
  }
  fn acquire(&mut self, gpu: &Gpu) -> Result<Acquisition> {
    Composite::acquire(self, gpu)
  }
  fn valid(&self) -> bool {
    self.valid
  }
  fn pointer(&self) -> &PointerShape {
    &self.pointer
  }
  fn pointer_mut(&mut self) -> &mut PointerShape {
    &mut self.pointer
  }
  fn synthetic_index(&mut self, index: u64) {
    Composite::synthetic_index(self, index)
  }
  fn take_presents(&mut self) -> u32 {
    Composite::take_presents(self)
  }
  fn take_pointer_failures(&mut self) -> Vec<EngineError> {
    Composite::take_pointer_failures(self)
  }
}
impl CursorLayer<Gpu> for super::cursor::CursorCompositor {
  fn compose<'a>(&mut self, gpu: &'a Gpu, shape: &PointerShape) -> Result<&'a ID3D11Texture2D> {
    super::cursor::CursorCompositor::compose(self, gpu, shape)
  }
}
impl ClickOverlay<Gpu> for super::clicks::ClickLayer {
  fn tick(&mut self, now: u64) -> bool {
    super::clicks::ClickLayer::tick(self, now)
  }
  fn pause(&mut self) {
    super::clicks::ClickLayer::pause(self)
  }
  fn paint<'a>(
    &mut self,
    gpu: &'a Gpu,
    source: &'a ID3D11Texture2D,
    now: u64,
  ) -> Result<&'a ID3D11Texture2D> {
    super::clicks::ClickLayer::paint(self, gpu, source, now)
  }
}
impl GpuClock<Gpu> for super::telemetry::GpuTimers {
  fn begin(&mut self, gpu: &Gpu) -> Option<usize> {
    super::telemetry::GpuTimers::begin(self, &gpu.context)
  }
  fn end(&self, gpu: &Gpu, index: usize) {
    super::telemetry::GpuTimers::end(self, &gpu.context, index)
  }
  fn collect(&mut self, gpu: &Gpu, timings: &mut super::telemetry::Timings) -> Result<()> {
    super::telemetry::GpuTimers::collect(self, &gpu.context, timings)
  }
}
impl VideoEncoder<Gpu> for EncoderService {
  fn busy(&self, slot: u32) -> bool {
    EncoderService::busy(self, slot)
  }
  fn submit_with_source(
    &self,
    texture: &ID3D11Texture2D,
    slot: u32,
    pts: u64,
    duration: u64,
    key: bool,
    source_qpc_100ns: Option<u64>,
  ) -> Result<bool> {
    EncoderService::submit_with_source(self, texture, slot, pts, duration, key, source_qpc_100ns)
  }
  fn poll(&mut self) -> Result<Option<EncodedPacket>> {
    EncoderService::poll(self)
  }
  fn extra(&self) -> &[u8] {
    EncoderService::extra(self)
  }
  fn drain(&self) -> Result<bool> {
    EncoderService::drain(self)
  }
  fn drained(&self) -> bool {
    EncoderService::drained(self)
  }
  fn cancel(&self) {
    EncoderService::cancel(self)
  }
  fn report(&self) -> Result<Option<crate::metrics::EncoderReport>> {
    EncoderService::report(self)
  }
}
impl ResourceSource for super::telemetry::ResourceSampler {
  fn sample_detailed(&mut self) -> Result<(f64, crate::metrics::resources::ProcessResources)> {
    super::telemetry::ResourceSampler::sample_detailed(self)
  }
}
impl Pacer for super::timer::Waiter {
  fn wait(&self, microseconds: u32) -> Result<()> {
    super::timer::Waiter::wait(self, microseconds)
  }
}
/// Worker argument for a standby worker launched before the user asks to record.
pub const WARM_ARGUMENT: &str = "--warm";
/// One-time process costs that every first Prepare otherwise pays: DXGI enumeration and the
/// D3D11 device/video-processor driver initialization (measured: first Prepare
/// 84–98 ms, later ones in the same process 55–63 ms). Nothing created here is kept.
pub fn warm_up() -> Result<()> {
  let outputs = gpu::outputs()?;
  let output = outputs
    .first()
    .ok_or_else(|| EngineError::new(ErrorKind::Capability, "warm-up", "No attached display"))?;
  drop(Gpu::new(&output.adapter, 64, 64, None, 60)?);
  Ok(())
}
pub fn worker() -> Result<()> {
  worker_with(false)
}
/// `warm` runs [`warm_up`] beside the request loop after Hello; a request never waits for it,
/// and a warm-up failure is a diagnostic, because Prepare reports the same cause if it recurs.
pub fn worker_with(warm: bool) -> Result<()> {
  // DuplicateOutput1 needs per-monitor DPI awareness; failing to get it is reported, not fatal,
  // because WGC sessions do not need it and a duplication session then fails with its own cause.
  if let Err(error) = super::dpi::ensure_per_monitor_v2() {
    eprintln!("{error}; DuplicateOutput1 will be refused by Windows");
  }
  // Before anything slow, so starting a worker never shows the busy cursor.
  // Not fatal: the cursor then times out on its own, as it did before.
  if let Err(error) = super::launch_feedback::end() {
    eprintln!("{error}; Windows keeps the launch cursor until it times out");
  }
  crate::worker::serve::<Direct3D, _>(
    warm.then_some(warm_up as fn() -> Result<()>),
    // COM before MF, as before; the tuple drops in field order, so MF shuts down before COM.
    || {
      let com = super::Apartment::new()?;
      let mf = super::MediaRuntime::new()?;
      Ok((mf, com))
    },
    PreparedSession::with_interrupts,
  )
}

#[cfg(test)]
#[path = "runtime/tests.rs"]
mod tests;
