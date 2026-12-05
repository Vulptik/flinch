//! Windows' part of worker supervision: console interrupts for the lab, the hidden console
//! window, and the kill-on-close job that ends the worker with its host.
//! Only the child we create is attached to the job. No PID or process-name discovery.
use crate::{EngineError, Result};
use std::{
  os::windows::{
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::CommandExt,
  },
  process::{Child, Command},
};
use windows::Win32::{Foundation::HANDLE, System::JobObjects::*};

pub use crate::supervisor::WorkerProcess;

static INTERRUPTS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
unsafe extern "system" fn console_control(kind: u32) -> windows::core::BOOL {
  if kind == 0 || kind == 1 {
    INTERRUPTS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    true.into()
  } else {
    false.into()
  }
}
pub struct ConsoleSignals;
impl ConsoleSignals {
  pub fn install() -> Result<Self> {
    INTERRUPTS.store(0, std::sync::atomic::Ordering::Release);
    // SAFETY: static callback touches only an atomic; this is a process-local console handler.
    unsafe { windows::Win32::System::Console::SetConsoleCtrlHandler(Some(console_control), true) }
      .map_err(|e| EngineError::native("console control handler", e))?;
    Ok(Self)
  }
  pub fn take(&self) -> u8 {
    INTERRUPTS.swap(0, std::sync::atomic::Ordering::AcqRel)
  }
}
impl Drop for ConsoleSignals {
  fn drop(&mut self) {
    // SAFETY: unregisters exactly our own static callback, without changing other handlers.
    if let Err(e) = unsafe {
      windows::Win32::System::Console::SetConsoleCtrlHandler(Some(console_control), false)
    } {
      eprintln!("Console handler cleanup: {e}");
    }
  }
}
/// The worker's job; closing it ends the worker.
pub(crate) type Guard = OwnedHandle;
/// No console window for the worker.
pub(crate) fn configure(command: &mut Command) -> &mut Command {
  command.creation_flags(0x08000000)
}
pub(crate) fn attach(child: &Child) -> Result<OwnedHandle> {
  // SAFETY: new unnamed non-inheritable job; handle ownership transfers once to OwnedHandle.
  let handle =
    unsafe { CreateJobObjectW(None, None) }.map_err(|e| EngineError::native("worker job", e))?;
  // SAFETY: CreateJobObjectW returned this new unique owned handle.
  let job = unsafe { OwnedHandle::from_raw_handle(handle.0) };
  let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
  limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
  // SAFETY: exact ABI size, and only this newly spawned child is assigned.
  unsafe {
    SetInformationJobObject(
      handle,
      JobObjectExtendedLimitInformation,
      &limit as *const _ as *const _,
      std::mem::size_of_val(&limit) as u32,
    )
    .map_err(|e| EngineError::native("worker job limits", e))?;
    AssignProcessToJobObject(handle, HANDLE(child.as_raw_handle()))
      .map_err(|e| EngineError::native("worker job assign", e))?;
  }
  Ok(job)
}
pub(crate) fn spawn(mut command: Command) -> std::io::Result<Child> {
  command.spawn()
}
