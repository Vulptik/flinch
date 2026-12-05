#[cfg(windows)]
pub fn get_memory_usage() -> usize {
  use windows::Win32::System::ProcessStatus::*;
  use windows::Win32::System::Threading::GetCurrentProcess;

  unsafe {
    let process = GetCurrentProcess();
    let mut pmc = PROCESS_MEMORY_COUNTERS {
      cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
      ..Default::default()
    };

    if GetProcessMemoryInfo(process, &mut pmc, pmc.cb).is_ok() {
      return pmc.WorkingSetSize;
    }
  }

  0
}

/// Resident set size from `/proc/self/status`, the Linux counterpart of the working set.
#[cfg(not(windows))]
pub fn get_memory_usage() -> usize {
  std::fs::read_to_string("/proc/self/status")
    .ok()
    .and_then(|status| {
      status.lines().find_map(|line| {
        line
          .strip_prefix("VmRSS:")?
          .trim()
          .strip_suffix("kB")?
          .trim()
          .parse::<usize>()
          .ok()
      })
    })
    .map_or(0, |kilobytes| kilobytes * 1024)
}
