//! Linux's part of worker supervision: the worker is killed when the host ends, and may inherit the portal's PipeWire connection as file descriptor 3.
use crate::Result;
use std::{
  os::{
    fd::{AsRawFd, OwnedFd},
    unix::process::CommandExt,
  },
  process::{Child, Command},
  sync::{OnceLock, mpsc},
};

/// Nothing to hold: the parent-death signal is set inside the child.
pub(crate) type Guard = ();

/// The file descriptor a worker finds its inherited PipeWire connection on.
pub const INHERITED_FD: i32 = 3;

/// The worker gets SIGKILL when its parent ends, and refuses to start if the parent is gone.
pub(crate) fn configure(command: &mut Command) -> &mut Command {
  // SAFETY: getpid is async-signal-safe and runs before the fork.
  let parent = unsafe { libc::getpid() };
  // SAFETY: only async-signal-safe calls (prctl, getppid) run between fork and exec.
  unsafe {
    command.pre_exec(move || {
      if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
        return Err(std::io::Error::last_os_error());
      }
      // The parent may have ended before the signal was armed.
      if libc::getppid() != parent {
        return Err(std::io::Error::other(
          "The host ended before its worker started",
        ));
      }
      Ok(())
    })
  }
}

pub(crate) fn attach(_child: &Child) -> Result<Guard> {
  Ok(())
}

type Launch = (Command, mpsc::SyncSender<std::io::Result<Child>>);
static LAUNCHER: OnceLock<std::io::Result<mpsc::Sender<Launch>>> = OnceLock::new();

/// Spawns on one thread that lives as long as the process: the parent-death signal follows the
/// thread that forked, and the host may launch from a pool thread that ends when idle.
pub(crate) fn spawn(command: Command) -> std::io::Result<Child> {
  let launcher = LAUNCHER.get_or_init(|| {
    let (requests, launches) = mpsc::channel::<Launch>();
    std::thread::Builder::new()
      .name("video worker launcher".into())
      .spawn(move || {
        while let Ok((mut command, reply)) = launches.recv() {
          // The requester may have given up; its child then still ends with this process.
          let _ = reply.send(command.spawn());
        }
      })
      .map(|_| requests)
  });
  let launcher = launcher
    .as_ref()
    .map_err(|error| std::io::Error::new(error.kind(), error.to_string()))?;
  let (reply, result) = mpsc::sync_channel(1);
  launcher
    .send((command, reply))
    .map_err(|_| std::io::Error::other("The worker launcher has ended"))?;
  result
    .recv()
    .map_err(|_| std::io::Error::other("The worker launcher has ended"))?
}

/// Passes `remote` to the worker as file descriptor 3. A close-on-exec copy above the standard
/// streams is what the child moves there, so the stdio pipes set up before it cannot replace it.
pub(crate) fn inherit(command: &mut Command, remote: &OwnedFd) -> std::io::Result<()> {
  // SAFETY: duplicates an open descriptor into a new one this function owns.
  let copy = unsafe { libc::fcntl(remote.as_raw_fd(), libc::F_DUPFD_CLOEXEC, INHERITED_FD) };
  if copy < 0 {
    return Err(std::io::Error::last_os_error());
  }
  // SAFETY: `copy` is a new descriptor owned by nothing else.
  let copy = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(copy) };
  let source = copy.as_raw_fd();
  // SAFETY: only async-signal-safe calls (dup2, fcntl) run between fork and exec; the closure
  // owns `copy`, so it stays open until the command is dropped after the spawn.
  unsafe {
    command.pre_exec(move || {
      let _keep = &copy;
      if source == INHERITED_FD {
        // dup2 onto itself keeps close-on-exec; clear it instead.
        if libc::fcntl(source, libc::F_SETFD, 0) != 0 {
          return Err(std::io::Error::last_os_error());
        }
      } else if libc::dup2(source, INHERITED_FD) != INHERITED_FD {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  Ok(())
}
