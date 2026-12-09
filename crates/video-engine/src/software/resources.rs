//! This process's CPU and memory for the session's resource samples. Each platform measures them
//! (`process_time`, `private_bytes`); the samples here are shared.
#[cfg(target_os = "linux")]
use crate::linux::media::{private_bytes, process_time};
#[cfg(target_os = "macos")]
use crate::macos::media::{private_bytes, process_time};
use crate::{
  EngineError, Result, metrics::resources::ProcessResources, recorder::ResourceSource,
  software::frames::qpc,
};

/// CPU use since the session's Prepare, as on Windows.
pub(crate) struct Resources {
  cpu: u64,
  qpc: u64,
}
impl Resources {
  pub(crate) fn new() -> Result<Self> {
    Ok(Self {
      cpu: process_time()?,
      qpc: qpc()?,
    })
  }
}
impl ResourceSource for Resources {
  fn sample_detailed(&mut self) -> Result<(f64, ProcessResources)> {
    let cpu = process_time()?;
    let now = qpc()?;
    if cpu < self.cpu || now < self.qpc {
      return Err(EngineError::protocol(
        "Process resource clock or CPU counter reversed",
      ));
    }
    let cores = if now > self.qpc {
      (cpu - self.cpu) as f64 / (now - self.qpc) as f64
    } else {
      0.0
    };
    Ok((
      cores,
      ProcessResources {
        qpc_100ns: now,
        cpu_total_100ns: cpu,
        private_bytes: private_bytes()?,
      },
    ))
  }
}
