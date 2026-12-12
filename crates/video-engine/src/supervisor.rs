//! The worker process as its host sees it: pipes for requests, events and diagnostics, each
//! drained by its own thread, and the platform's guarantee that the worker ends with the host
//! (Windows: a kill-on-close job; Linux: a parent-death signal; macOS: none yet, so it refuses to
//! launch).
//! Only the child we create is supervised. No PID or process-name discovery.
#[cfg(target_os = "linux")]
use crate::linux::supervisor as platform;
#[cfg(target_os = "macos")]
use crate::macos::supervisor as platform;
#[cfg(windows)]
use crate::windows::supervisor as platform;
use crate::{
  EngineError, ErrorKind, Result,
  protocol::{self, Request, Response},
};
use std::{
  io::{BufReader, Read},
  process::{Child, Command, Stdio},
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender},
  },
  time::{Duration, Instant},
};

pub struct WorkerProcess {
  child: Child,
  input: Option<SyncSender<Request>>,
  events: Receiver<Result<Response>>,
  diagnostics: Receiver<String>,
  diagnostics_lost: Arc<AtomicU64>,
  _job: platform::Guard,
}
impl WorkerProcess {
  pub fn spawn(executable: &std::path::Path) -> Result<Self> {
    Self::spawn_arguments(executable, &["--worker"])
  }
  pub fn spawn_verifier(
    executable: &std::path::Path,
    input: &std::path::Path,
    report: &std::path::Path,
    markers: bool,
  ) -> Result<Self> {
    let input = input
      .to_str()
      .ok_or_else(|| EngineError::protocol("Verification input is not UTF-8"))?;
    let report = report
      .to_str()
      .ok_or_else(|| EngineError::protocol("Verification report is not UTF-8"))?;
    Self::spawn_arguments(
      executable,
      &[
        "--verify-worker",
        input,
        report,
        if markers { "--markers" } else { "--decode" },
      ],
    )
  }
  pub fn spawn_fixture(
    executable: &std::path::Path,
    duration: &str,
    report: &std::path::Path,
    title: &str,
    monitor: &str,
  ) -> Result<Self> {
    let report = report
      .to_str()
      .ok_or_else(|| EngineError::protocol("Fixture report path is not UTF-8"))?;
    Self::spawn_arguments(
      executable,
      &["--fixture-worker", duration, report, title, monitor],
    )
  }
  /// Launch an engine worker through an application's own executable and worker switch.
  pub fn spawn_with(executable: &std::path::Path, args: &[&str]) -> Result<Self> {
    Self::spawn_arguments(executable, args)
  }
  fn spawn_arguments(executable: &std::path::Path, args: &[&str]) -> Result<Self> {
    let mut command = Command::new(executable);
    command.args(args);
    Self::spawn_command(command)
  }
  /// Launch a Linux worker that receives `remote` as its file descriptor 3, for example the
  /// desktop portal's PipeWire connection.
  #[cfg(target_os = "linux")]
  pub fn spawn_inheriting(
    executable: &std::path::Path,
    args: &[&str],
    remote: &std::os::fd::OwnedFd,
  ) -> Result<Self> {
    let mut command = Command::new(executable);
    command.args(args);
    platform::inherit(&mut command, remote).map_err(|e| EngineError::io("worker connection", e))?;
    Self::spawn_command(command)
  }
  fn spawn_command(mut command: Command) -> Result<Self> {
    platform::configure(
      command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped()),
    );
    let mut child = platform::spawn(command).map_err(|e| EngineError::io("worker spawn", e))?;
    // Linux needs no guard (its type is unit); Windows holds the job.
    #[allow(clippy::let_unit_value)]
    let job = match platform::attach(&child) {
      Ok(v) => v,
      Err(e) => {
        if let Err(kill) = child.kill() {
          eprintln!("Unattached worker cleanup: {kill}");
        }
        return Err(e);
      },
    };
    let mut pipe = child
      .stdin
      .take()
      .ok_or_else(|| EngineError::protocol("No worker input pipe"))?;
    let output = child
      .stdout
      .take()
      .ok_or_else(|| EngineError::protocol("No worker output pipe"))?;
    let (send, events) = mpsc::sync_channel(128);
    let mut stderr = child
      .stderr
      .take()
      .ok_or_else(|| EngineError::protocol("No worker diagnostics pipe"))?;
    let (logs, diagnostics) = mpsc::sync_channel(64);
    let diagnostics_lost = Arc::new(AtomicU64::new(0));
    let lost = diagnostics_lost.clone();
    std::thread::Builder::new()
      .name("video worker diagnostics".into())
      .spawn(move || {
        let mut bytes = [0u8; 4096];
        let mut lines = DiagnosticLines::default();
        let send = |message: String| {
          if logs.try_send(message).is_err() {
            lost.fetch_add(1, Ordering::Relaxed);
          }
        };
        loop {
          match stderr.read(&mut bytes) {
            Ok(0) => break,
            Ok(length) => lines.push(&bytes[..length]).into_iter().for_each(send),
            Err(error) => {
              lines.finish().into_iter().for_each(send);
              send(format!("Worker diagnostic pipe: {error}"));
              return;
            },
          }
        }
        lines.finish().into_iter().for_each(send);
      })
      .map_err(|e| EngineError::io("worker diagnostic reader", e))?;
    let errors = send.clone();
    let (input, commands) = mpsc::sync_channel::<Request>(4);
    std::thread::Builder::new()
      .name("video worker commands".into())
      .spawn(move || {
        while let Ok(request) = commands.recv() {
          if let Err(error) = protocol::write(&mut pipe, &request) {
            if errors.try_send(Err(error)).is_err() {
              eprintln!("Worker command error receiver closed");
            }
            break;
          }
        }
      })
      .map_err(|e| EngineError::io("command pipe writer", e))?;
    std::thread::Builder::new()
      .name("video worker events".into())
      .spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
          match protocol::read::<Response>(&mut reader) {
            Ok(Some(response)) => {
              if send.send(Ok(response)).is_err() {
                break;
              }
            },
            Ok(None) => {
              if send
                .send(Err(EngineError::protocol("Worker event pipe closed")))
                .is_err()
              {
                eprintln!("Worker event receiver closed");
              }
              break;
            },
            Err(e) => {
              if send.send(Err(e)).is_err() {
                eprintln!("Worker protocol error receiver closed");
              }
              break;
            },
          }
        }
      })
      .map_err(|e| EngineError::io("worker reader", e))?;
    Ok(Self {
      child,
      input: Some(input),
      events,
      diagnostics,
      diagnostics_lost,
      _job: job,
    })
  }
  pub fn send(&mut self, request: &Request) -> Result<()> {
    self
      .input
      .as_mut()
      .ok_or_else(|| EngineError::protocol("Worker input closed"))?
      .try_send(request.clone())
      .map_err(|e| EngineError::new(ErrorKind::Saturation, "supervisor commands", e.to_string()))
  }
  pub fn receive(&self, timeout: Duration) -> Result<Option<Response>> {
    match self.events.recv_timeout(timeout) {
      Ok(v) => v.map(Some),
      Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
      Err(e) => Err(EngineError::protocol(e.to_string())),
    }
  }
  pub fn wait(&mut self, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    self.input.take();
    loop {
      if let Some(status) = self
        .child
        .try_wait()
        .map_err(|e| EngineError::io("worker exit", e))?
      {
        return if status.success() {
          Ok(())
        } else {
          Err(EngineError::new(
            ErrorKind::Native,
            "worker exit",
            status.to_string(),
          ))
        };
      }
      if start.elapsed() >= timeout {
        return Err(EngineError::new(
          ErrorKind::Timeout,
          "worker exit",
          "Worker did not exit before deadline",
        ));
      }
      std::thread::sleep(Duration::from_millis(10));
    }
  }
  pub fn terminate(&mut self) -> Result<()> {
    match self
      .child
      .try_wait()
      .map_err(|e| EngineError::io("worker status", e))?
    {
      Some(_) => Ok(()),
      None => self
        .child
        .kill()
        .map_err(|e| EngineError::io("owned worker terminate", e)),
    }
  }
  pub fn pid(&self) -> u32 {
    self.child.id()
  }
  pub fn diagnostic(&self) -> Option<String> {
    self.diagnostics.try_recv().ok()
  }
  pub fn diagnostics_lost(&self) -> u64 {
    self.diagnostics_lost.load(Ordering::Relaxed)
  }
}
impl Drop for WorkerProcess {
  fn drop(&mut self) {
    if let Err(e) = self.terminate() {
      eprintln!("Worker cleanup: {e}");
    }
  }
}

/// Reassembles worker stderr into whole lines: pipe reads split a message anywhere (seen:
/// "Spanned area: " and "94720 pixels ..." arrived as two diagnostics). A line longer
/// than the bound is emitted in bounded pieces, so memory stays fixed.
#[derive(Default)]
struct DiagnosticLines {
  pending: Vec<u8>,
}
impl DiagnosticLines {
  const MAX_LINE: usize = 4096;
  fn push(&mut self, bytes: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    for byte in bytes {
      if *byte == b'\n' {
        lines.extend(self.take());
      } else {
        self.pending.push(*byte);
        if self.pending.len() >= Self::MAX_LINE {
          lines.extend(self.take());
        }
      }
    }
    lines
  }
  /// The final unterminated line, if any.
  fn finish(&mut self) -> Option<String> {
    self.take()
  }
  fn take(&mut self) -> Option<String> {
    let line = std::mem::take(&mut self.pending);
    let text = String::from_utf8_lossy(&line);
    let text = text.trim_end_matches('\r');
    (!text.trim().is_empty()).then(|| text.to_owned())
  }
}
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
  use super::*;
  /// A cold Windows PowerShell on a fresh CI runner can take tens of seconds to start; waits
  /// return on the first event, so only a failure pays this bound. Fixtures outlive it.
  #[cfg(windows)]
  const FIXTURE_START: Duration = Duration::from_secs(120);
  #[cfg(windows)]
  fn powershell() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("Windows root"))
      .join("System32/WindowsPowerShell/v1.0/powershell.exe")
  }
  #[test]
  fn worker_diagnostics_are_whole_lines_however_the_pipe_splits_them() {
    let mut lines = DiagnosticLines::default();
    assert!(lines.push(b"Spanned area: ").is_empty());
    assert_eq!(
      lines.push(b"94720 pixels lie on no display\r\nnext"),
      ["Spanned area: 94720 pixels lie on no display"]
    );
    assert_eq!(lines.push(b" line\n\n\r\nthird\n"), ["next line", "third"]);
    assert_eq!(lines.push(b"unterminated"), Vec::<String>::new());
    assert_eq!(lines.finish().as_deref(), Some("unterminated"));
    assert_eq!(lines.finish(), None);
    // An endless line is emitted in bounded pieces.
    let long = vec![b'x'; DiagnosticLines::MAX_LINE * 2 + 10];
    let pieces = lines.push(&long);
    assert_eq!(pieces.len(), 2);
    assert!(
      pieces
        .iter()
        .all(|piece| piece.len() == DiagnosticLines::MAX_LINE)
    );
    assert_eq!(lines.finish().map(|rest| rest.len()), Some(10));
  }
  #[cfg(windows)]
  #[test]
  fn excessive_worker_stderr_never_blocks_controls_and_its_losses_are_counted() {
    let script = "[Console]::Error.Write(('x' * 1048576)); [Console]::Out.WriteLine('{\"version\":1,\"session\":\"\",\"event\":{\"event\":\"hello\"}}'); Start-Sleep -Seconds 180";
    let mut worker = WorkerProcess::spawn_arguments(
      &powershell(),
      &["-NoProfile", "-NonInteractive", "-Command", script],
    )
    .expect("owned noisy fixture");
    // A blocked stderr pipe never delivers hello, so any finite bound tells the two apart.
    let hello = worker
      .receive(FIXTURE_START)
      .expect("bounded event")
      .expect("hello after stderr pressure");
    assert!(matches!(hello.event, crate::protocol::Event::Hello));
    assert!(worker.diagnostics_lost() > 0);
    assert!(worker.diagnostic().is_some());
    worker.terminate().expect("only owned child");
    assert!(worker.wait(Duration::from_secs(2)).is_err());
  }
  #[cfg(windows)]
  #[test]
  fn owned_job_and_protocol_have_bounded_failure_and_cleanup() {
    let script = "[Console]::Out.WriteLine('{\"version\":1,\"session\":\"\",\"event\":{\"event\":\"hello\"}}'); Start-Sleep -Seconds 180";
    let mut worker = WorkerProcess::spawn_arguments(
      &powershell(),
      &["-NoProfile", "-NonInteractive", "-Command", script],
    )
    .expect("owned fixture child");
    let hello = worker
      .receive(FIXTURE_START)
      .expect("bounded fixture event")
      .expect("hello");
    assert!(matches!(hello.event, crate::protocol::Event::Hello));
    assert!(worker.wait(Duration::from_millis(10)).is_err());
    worker.terminate().expect("terminate owned fixture");
    assert!(worker.wait(Duration::from_secs(2)).is_err()); // A killed fixture is never a successful media result.
    let mut invalid = WorkerProcess::spawn_arguments(
      &powershell(),
      &[
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "[Console]::Out.WriteLine('not-json')",
      ],
    )
    .expect("invalid fixture");
    assert!(invalid.receive(FIXTURE_START).is_err());
    invalid.wait(FIXTURE_START).expect("fixture exit");
    assert!(
      WorkerProcess::spawn(std::path::Path::new("Z:/missing-flinch-video-worker.exe")).is_err()
    );
  }
}
