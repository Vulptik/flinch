//! macOS's part of worker supervision. There is no parent-death signal (Linux) or job object
//! (Windows), so the worker watches its host itself: a kqueue process filter on the parent ends
//! the worker the moment the host exits, however it exits.
use crate::{EngineError, ErrorKind, Result};
use std::process::{Child, Command};

/// Nothing to hold: the worker follows its parent itself (`follow_parent`).
pub(crate) type Guard = ();

pub(crate) fn configure(command: &mut Command) -> &mut Command {
  command
}

pub(crate) fn attach(_child: &Child) -> Result<Guard> {
  Ok(())
}

pub(crate) fn spawn(mut command: Command) -> std::io::Result<Child> {
  command.spawn()
}

fn failed(stage: &'static str) -> EngineError {
  EngineError::new(
    ErrorKind::Native,
    stage,
    std::io::Error::last_os_error().to_string(),
  )
}

/// In the worker: ends this process when its parent (the host) exits. A parent that is already
/// gone ends it at once.
pub(crate) fn follow_parent() -> Result<()> {
  // SAFETY: getppid only reads this process's parent id.
  let parent = unsafe { libc::getppid() };
  // launchd adopts orphans: the host ended before this worker started.
  if parent <= 1 {
    std::process::exit(1);
  }
  // SAFETY: kqueue creates a descriptor this function owns.
  let queue = unsafe { libc::kqueue() };
  if queue < 0 {
    return Err(failed("worker parent watch"));
  }
  let watch = libc::kevent {
    ident: parent as libc::uintptr_t,
    filter: libc::EVFILT_PROC,
    flags: libc::EV_ADD | libc::EV_ONESHOT,
    fflags: libc::NOTE_EXIT,
    data: 0,
    udata: std::ptr::null_mut(),
  };
  // SAFETY: one valid change, no event list; the queue is open.
  if unsafe { libc::kevent(queue, &watch, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
    if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
      // The parent exited between getppid and the registration.
      std::process::exit(1);
    }
    let error = failed("worker parent watch");
    // SAFETY: closes the descriptor created above, which nothing else holds.
    unsafe { libc::close(queue) };
    return Err(error);
  }
  // The parent may have exited before the watch was armed; it is then no longer our parent.
  // SAFETY: getppid only reads this process's parent id.
  if unsafe { libc::getppid() } != parent {
    std::process::exit(1);
  }
  std::thread::Builder::new()
    .name("video worker parent watch".into())
    .spawn(move || {
      let mut event = libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
      };
      loop {
        // SAFETY: waits for one event into a writable kevent; the queue stays open for the life
        // of this thread, which is the life of the process.
        let received =
          unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
        if received > 0 {
          // The host is gone: nobody reads this worker's output or will finish its recording.
          // The partial recording stays for the host's recovery on its next start.
          // SAFETY: _exit ends the process without running destructors that may wait on the
          // host.
          unsafe { libc::_exit(1) }
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
          // The worker still ends when its input pipe closes.
          eprintln!("The worker stopped watching its host: {error}");
          return;
        }
      }
    })
    .map_err(|e| EngineError::io("worker parent watch", e))?;
  Ok(())
}
