//! Interrupted native recordings. Each native session writes a marker naming its destination
//! before the worker starts; a session that never published keeps its temporary folder, and the
//! next launch saves what the engine wrote to that destination (or the next free name beside it).

use flinch_video_engine::artifact::{SESSION_DIRECTORY_PREFIX, move_no_replace};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Lives in the session's temporary folder, beside the engine's session directory.
pub const MARKER: &str = "native-recovery.json";
const PARTIAL: &str = "capture.partial.mp4";
const COLLISION_ATTEMPTS: u32 = 100;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Marker {
  version: u32,
  destination: PathBuf,
  /// Where the engine publishes; present when the app stopped before moving it into place.
  engine_output: PathBuf,
  gif: bool,
  /// The app process that recorded it; that process never recovers its own live sessions.
  process: u32,
  /// Set once a recovery attempt failed, so later launches keep the files without retrying.
  #[serde(default)]
  failed: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Recovered {
  /// Saved at this path; the temporary folder is gone.
  Saved(PathBuf),
  /// Nothing was recorded; the temporary folder is gone.
  Empty,
  /// A process still has the recording open (a worker finishing up); retried next launch.
  InUse,
}

pub fn write_marker(engine_output: &Path, destination: &Path, gif: bool) -> std::io::Result<()> {
  let folder = engine_output
    .parent()
    .ok_or_else(|| std::io::Error::other("Recording temporary path has no folder"))?;
  std::fs::create_dir_all(folder)?;
  let marker = Marker {
    version: 1,
    destination: destination.to_path_buf(),
    engine_output: engine_output.to_path_buf(),
    gif,
    process: std::process::id(),
    failed: None,
  };
  let bytes = serde_json::to_vec_pretty(&marker).map_err(std::io::Error::other)?;
  std::fs::write(folder.join(MARKER), bytes)
}

/// Recovers every marked folder under `root` that has not already failed and was not recorded
/// by `current_process` (whose sessions may still be starting). Each result names its folder; a
/// failure is recorded in the marker before it is returned.
pub fn recover_all(
  root: &Path,
  current_process: u32,
  encode_gif: &dyn Fn(&Path, &Path) -> Result<(), String>,
) -> Vec<(PathBuf, Result<Recovered, String>)> {
  let Ok(entries) = std::fs::read_dir(root) else {
    return Vec::new();
  };
  let mut results = Vec::new();
  for entry in entries.flatten() {
    let folder = entry.path();
    let marker = match read_marker(&folder) {
      Ok(Some(marker)) if marker.failed.is_none() && marker.process != current_process => marker,
      Ok(_) => continue,
      Err(error) => {
        results.push((folder, Err(error)));
        continue;
      },
    };
    let result = recover(&folder, &marker, encode_gif);
    if let Err(reason) = &result
      && let Err(error) = record_failure(&folder, &marker, reason)
    {
      tracing::error!(%error, path = %folder.display(), "Cannot mark failed recovery");
    }
    results.push((folder, result));
  }
  results
}

fn read_marker(folder: &Path) -> Result<Option<Marker>, String> {
  let path = folder.join(MARKER);
  if !path.is_file() {
    return Ok(None);
  }
  let bytes = std::fs::read(&path).map_err(|e| format!("Read {}: {e}", path.display()))?;
  serde_json::from_slice(&bytes)
    .map(Some)
    .map_err(|e| format!("Parse {}: {e}", path.display()))
}

fn record_failure(folder: &Path, marker: &Marker, reason: &str) -> Result<(), String> {
  let mut marker = marker.clone();
  marker.failed = Some(reason.to_owned());
  let bytes = serde_json::to_vec_pretty(&marker).map_err(|e| e.to_string())?;
  std::fs::write(folder.join(MARKER), bytes).map_err(|e| e.to_string())
}

fn recover(
  folder: &Path,
  marker: &Marker,
  encode_gif: &dyn Fn(&Path, &Path) -> Result<(), String>,
) -> Result<Recovered, String> {
  let Some(source) = source(folder, marker)? else {
    remove_folder(folder)?;
    return Ok(Recovered::Empty);
  };
  if in_use(&source)? {
    return Ok(Recovered::InUse);
  }
  let parent = marker
    .destination
    .parent()
    .ok_or_else(|| format!("{} has no folder", marker.destination.display()))?;
  std::fs::create_dir_all(parent).map_err(|e| format!("Create {}: {e}", parent.display()))?;
  let target = crate::capture_artifact::next_available_path_with_limit(
    &marker.destination,
    "recording",
    Some(COLLISION_ATTEMPTS),
  );
  if target.exists() {
    return Err(format!("No free name beside {}", target.display()));
  }
  if marker.gif {
    // The palette pass reads the recovered intermediate; the GIF encoder refuses an existing target.
    let intermediate = folder.join("recovered.mp4");
    if intermediate.exists() {
      std::fs::remove_file(&intermediate)
        .map_err(|e| format!("Remove {}: {e}", intermediate.display()))?;
    }
    flinch_video_engine::recovery::recover(&source, &intermediate)
      .map_err(|e| format!("Recover {}: {e}", source.display()))?;
    encode_gif(&intermediate, &target)?;
  } else {
    // Staged beside the target, so it never appears half written and never crosses volumes.
    // Named after the session, so an attempt cut short by exit is replaced by the next one.
    let session = folder
      .file_name()
      .map(|name| name.to_string_lossy().into_owned())
      .ok_or_else(|| format!("{} has no name", folder.display()))?;
    let staged = parent.join(format!(".flinch-recovering-{session}.mp4"));
    if staged.exists() {
      std::fs::remove_file(&staged).map_err(|e| format!("Remove {}: {e}", staged.display()))?;
    }
    if let Err(error) = flinch_video_engine::recovery::recover(&source, &staged) {
      // The engine creates the destination before it can refuse the source.
      crate::capture_artifact::remove_file_best_effort(
        &staged,
        "recover_recording",
        "staged recovery",
      );
      return Err(format!("Recover {}: {error}", source.display()));
    }
    // As at Stop, a recording that cannot be completed is still saved in fragments.
    if let Err(error) = flinch_video_engine::progressive::finish(&staged) {
      tracing::warn!(%error, "Recovered recording kept in fragments; some players may refuse it");
    }
    if let Err(error) = move_no_replace(&staged, &target, "recovered publish") {
      crate::capture_artifact::remove_file_best_effort(
        &staged,
        "recover_recording",
        "staged recovery",
      );
      return Err(format!("Save {}: {error}", target.display()));
    }
  }
  // The recording is saved whatever happens to the folder; a kept folder is marked so no later
  // launch saves it twice.
  if let Err(error) = remove_folder(folder) {
    tracing::warn!(%error, path = %folder.display(), "Recovered recording's temporary folder kept");
    let note = format!("Recovered to {}; {error}", target.display());
    if let Err(error) = record_failure(folder, marker, &note) {
      tracing::error!(%error, path = %folder.display(), "Cannot mark recovered folder");
    }
  }
  Ok(Recovered::Saved(target))
}

/// The engine's published file if the app never moved it, else the newest session's partial.
fn source(folder: &Path, marker: &Marker) -> Result<Option<PathBuf>, String> {
  if marker.engine_output.starts_with(folder) && marker.engine_output.is_file() {
    return Ok(Some(marker.engine_output.clone()));
  }
  let entries = std::fs::read_dir(folder).map_err(|e| format!("Read {}: {e}", folder.display()))?;
  let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
  for entry in entries {
    let entry = entry.map_err(|e| format!("Read {}: {e}", folder.display()))?;
    let is_session = entry
      .file_name()
      .to_str()
      .is_some_and(|name| name.starts_with(SESSION_DIRECTORY_PREFIX));
    let partial = entry.path().join(PARTIAL);
    if !is_session || !partial.is_file() {
      continue;
    }
    let modified = partial
      .metadata()
      .and_then(|metadata| metadata.modified())
      .map_err(|e| format!("Inspect {}: {e}", partial.display()))?;
    if newest.as_ref().is_none_or(|(time, _)| modified > *time) {
      newest = Some((modified, partial));
    }
  }
  Ok(newest.map(|(_, path)| path))
}

/// Linux has no sharing modes, so another writer is found as `fuser` finds it: any process with
/// the file open among its `/proc/<pid>/fd` links. Processes of other users cannot be read and do
/// not write a user's recordings, so they are skipped.
#[cfg(target_os = "linux")]
fn in_use(path: &Path) -> Result<bool, String> {
  let path = std::fs::canonicalize(path).map_err(|e| format!("Open {}: {e}", path.display()))?;
  let processes = std::fs::read_dir("/proc").map_err(|e| format!("List processes: {e}"))?;
  for process in processes.flatten() {
    if !process
      .file_name()
      .to_string_lossy()
      .bytes()
      .all(|b| b.is_ascii_digit())
    {
      continue;
    }
    // A process that ended or belongs to another user is skipped.
    let Ok(handles) = std::fs::read_dir(process.path().join("fd")) else {
      continue;
    };
    if handles
      .flatten()
      .any(|handle| std::fs::read_link(handle.path()).is_ok_and(|target| target == path))
    {
      return Ok(true);
    }
  }
  Ok(false)
}

/// macOS has no `/proc` either, so another writer is found as `lsof` finds it: libproc lists each
/// process's open files with their paths. Processes of other users cannot be read and do not
/// write a user's recordings, so they are skipped.
#[cfg(target_os = "macos")]
fn in_use(path: &Path) -> Result<bool, String> {
  let path = std::fs::canonicalize(path).map_err(|e| format!("Open {}: {e}", path.display()))?;
  Ok(
    libproc::process_ids()?
      .into_iter()
      .any(|pid| libproc::holds(pid, &path)),
  )
}

/// The parts of `<libproc.h>` the in-use check reads; `libc` binds the calls but not these.
#[cfg(target_os = "macos")]
mod libproc {
  use std::{
    ffi::{CStr, OsStr, c_int},
    mem::size_of,
    os::unix::ffi::OsStrExt,
    path::Path,
  };

  /// `proc_pidfdinfo` flavor: a vnode's info with its path.
  const PROC_PIDFDVNODEPATHINFO: c_int = 2;

  /// `struct proc_fileinfo` from `<sys/proc_info.h>`.
  #[repr(C)]
  struct FileInfo {
    open_flags: u32,
    status: u32,
    offset: libc::off_t,
    kind: i32,
    guard_flags: u32,
  }

  /// `struct vnode_fdinfowithpath` from `<sys/proc_info.h>`.
  #[repr(C)]
  struct VnodeWithPath {
    file: FileInfo,
    vnode: libc::vnode_info_path,
  }

  /// Every process id, with room for processes started between counting and listing.
  pub(super) fn process_ids() -> Result<Vec<libc::pid_t>, String> {
    let failed = || format!("List processes: {}", std::io::Error::last_os_error());
    // SAFETY: a null buffer of size zero asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let count = usize::try_from(count)
      .ok()
      .filter(|count| *count > 0)
      .ok_or_else(failed)?;
    let mut pids: Vec<libc::pid_t> = vec![0; count + 64];
    let bytes = c_int::try_from(pids.len() * size_of::<libc::pid_t>())
      .map_err(|e| format!("List processes: {e}"))?;
    // SAFETY: the buffer is writable for `bytes` bytes and outlives the call.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    let listed = usize::try_from(listed)
      .ok()
      .filter(|listed| *listed > 0)
      .ok_or_else(failed)?;
    pids.truncate(listed);
    Ok(pids)
  }

  /// Whether `pid` has `path` open. A process that ended or belongs to another user cannot be
  /// read and counts as not holding it.
  pub(super) fn holds(pid: libc::pid_t, path: &Path) -> bool {
    // SAFETY: a null buffer of size zero asks only for the size of the descriptor list.
    let size =
      unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Ok(size) = usize::try_from(size) else {
      return false;
    };
    let mut descriptors: Vec<libc::proc_fdinfo> = (0..size / size_of::<libc::proc_fdinfo>())
      .map(|_| libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
      })
      .collect();
    let Ok(bytes) = c_int::try_from(descriptors.len() * size_of::<libc::proc_fdinfo>()) else {
      return false;
    };
    // SAFETY: the buffer is writable for `bytes` bytes and outlives the call.
    let filled = unsafe {
      libc::proc_pidinfo(
        pid,
        libc::PROC_PIDLISTFDS,
        0,
        descriptors.as_mut_ptr().cast(),
        bytes,
      )
    };
    let Ok(filled) = usize::try_from(filled) else {
      return false;
    };
    descriptors.truncate(filled / size_of::<libc::proc_fdinfo>());
    descriptors
      .iter()
      .filter(|descriptor| {
        u32::try_from(libc::PROX_FDTYPE_VNODE).is_ok_and(|vnode| descriptor.proc_fdtype == vnode)
      })
      .any(|descriptor| open_path(pid, descriptor.proc_fd).is_some_and(|open| open == path))
  }

  /// The path of `pid`'s file descriptor `fd`, if it is a file still there.
  fn open_path(pid: libc::pid_t, fd: i32) -> Option<std::path::PathBuf> {
    let size = c_int::try_from(size_of::<VnodeWithPath>()).ok()?;
    // SAFETY: the struct is plain old data, for which all zero bytes are a valid value.
    let mut info: VnodeWithPath = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is writable for `size` bytes and outlives the call.
    let read = unsafe {
      libc::proc_pidfdinfo(
        pid,
        fd,
        PROC_PIDFDVNODEPATHINFO,
        (&raw mut info).cast(),
        size,
      )
    };
    if read != size {
      return None;
    }
    // SAFETY: `vip_path` is `MAXPATHLEN` contiguous bytes, which libc splits into rows only to
    // derive traits on old compilers.
    let bytes: &[u8] = unsafe {
      std::slice::from_raw_parts(
        info.vnode.vip_path.as_ptr().cast::<u8>(),
        size_of_val(&info.vnode.vip_path),
      )
    };
    let path = CStr::from_bytes_until_nul(bytes).ok()?;
    Some(Path::new(OsStr::from_bytes(path.to_bytes())).to_path_buf())
  }
}

/// Opening with no sharing fails while any other handle (a worker still writing) is open.
#[cfg(windows)]
fn in_use(path: &Path) -> Result<bool, String> {
  use std::os::windows::fs::OpenOptionsExt;
  const ERROR_SHARING_VIOLATION: i32 = 32;
  match std::fs::OpenOptions::new()
    .read(true)
    .share_mode(0)
    .open(path)
  {
    Ok(_) => Ok(false),
    Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(true),
    Err(error) => Err(format!("Open {}: {error}", path.display())),
  }
}

fn remove_folder(folder: &Path) -> Result<(), String> {
  std::fs::remove_dir_all(folder).map_err(|e| format!("Remove {}: {e}", folder.display()))
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
