//! The worker process's request loop and its threads, shared by every platform: one session per
//! worker, driven by JSON-line requests on stdin and reported as events on stdout. The parent
//! process enforces deadlines around blocking native calls.
use crate::{
  EngineError, ErrorKind, Result, artifact,
  control::{Inbox, Interrupts},
  limits,
  protocol::{self, Command, Event, Request, Response},
  recorder::{Media, Pacer, PreparedSession},
  session::StateMachine,
  types::*,
  watchdog::{Stage, Watchdog},
};
use std::{
  io::BufReader,
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, SyncSender},
  },
  time::{Duration, Instant},
};

pub(crate) fn emit(sender: &SyncSender<Event>, event: Event) -> Result<()> {
  sender
    .try_send(event)
    .map_err(|e| EngineError::new(ErrorKind::Saturation, "worker events", e.to_string()))
}
/// Sends a heartbeat every `period` until `stopped` is set, reporting a stalled native stage once
/// instead. An event channel that is full or closed ends the worker as stopped.
pub(crate) fn beat(
  stopped: &AtomicBool,
  watchdog: &Watchdog,
  events: &SyncSender<Event>,
  period: Duration,
) {
  while !stopped.load(Ordering::Acquire) {
    std::thread::sleep(period);
    if let Err(error) = watchdog.check() {
      if events.try_send(Event::StageStalled(error)).is_err() {
        stopped.store(true, Ordering::Release);
      }
      break;
    }
    if events.try_send(Event::Heartbeat).is_err() {
      stopped.store(true, Ordering::Release);
      break;
    }
  }
}
/// Runs one worker: `warm` beside the request loop after Hello (a request never waits for it, and
/// a failure is a diagnostic), `init` for the platform's per-thread runtimes before the session,
/// and `prepare` for each Prepare request.
pub(crate) fn serve<M: Media, G>(
  warm: Option<fn() -> Result<()>>,
  init: impl FnOnce() -> Result<G>,
  prepare: impl FnMut(SessionSpec, Arc<Interrupts>, Arc<Watchdog>) -> Result<PreparedSession<M>>,
) -> Result<()> {
  let watchdog = Arc::new(Watchdog::default());
  let requests = Arc::new(Inbox::default());
  let outgoing_identity = requests.clone();
  let (send, events) = mpsc::sync_channel::<Event>(128);
  let stopped = Arc::new(AtomicBool::new(false));
  let done = stopped.clone();
  let (flushed_tx, flushed) = mpsc::sync_channel(1);
  std::thread::Builder::new()
    .name("video event writer".into())
    .spawn(move || {
      let mut output = std::io::stdout().lock();
      while let Ok(event) = events.recv() {
        let terminal = matches!(event, Event::Outcome(_));
        let session = match outgoing_identity.session() {
          Ok(session) => session,
          Err(error) => {
            eprintln!("{error}");
            done.store(true, Ordering::Release);
            break;
          },
        };
        if let Err(e) = protocol::write(
          &mut output,
          &Response {
            version: protocol::VERSION,
            session: session.clone(),
            event,
          },
        ) {
          eprintln!("{e}");
          done.store(true, Ordering::Release);
          break;
        }
        if terminal {
          if flushed_tx.try_send(()).is_err() {
            eprintln!("Terminal flush receiver closed");
          }
          break;
        }
      }
    })
    .map_err(|e| EngineError::io("event thread", e))?;
  emit(&send, Event::Hello)?;
  if let Some(warm_up) = warm {
    std::thread::Builder::new()
      .name("video warm-up".into())
      .spawn(move || {
        if let Err(error) = warm_up() {
          eprintln!("Standby warm-up: {error}");
        }
      })
      .map_err(|e| EngineError::io("warm-up thread", e))?;
  }
  let heartbeat = send.clone();
  let alive = stopped.clone();
  let stage_watchdog = watchdog.clone();
  std::thread::Builder::new()
    .name("video heartbeat".into())
    .spawn(move || {
      beat(
        &alive,
        &stage_watchdog,
        &heartbeat,
        Duration::from_millis(500),
      )
    })
    .map_err(|e| EngineError::io("heartbeat thread", e))?;
  let incoming = requests.clone();
  let rejections = send.clone();
  let cancelled = stopped.clone();
  std::thread::Builder::new()
    .name("video requests".into())
    .spawn(move || {
      let mut input = BufReader::new(std::io::stdin().lock());
      loop {
        match protocol::read::<Request>(&mut input) {
          Ok(Some(request)) => {
            let id = request.id;
            let reply = match incoming.submit(request) {
              Ok(reply) => reply,
              Err(error) => Some(Event::Rejected { id, error }),
            };
            if let Some(reply) = reply
              && let Err(error) = emit(&rejections, reply)
            {
              eprintln!("{error}");
              cancelled.store(true, Ordering::Release);
              break;
            }
          },
          Ok(None) => {
            cancelled.store(true, Ordering::Release);
            break;
          },
          Err(e) => {
            eprintln!("{e}");
            cancelled.store(true, Ordering::Release);
            break;
          },
        }
      }
      if let Err(error) = incoming.close() {
        eprintln!("{error}");
        cancelled.store(true, Ordering::Release);
      }
    })
    .map_err(|e| EngineError::io("request thread", e))?;
  let _platform = init()?;
  run_session(&requests, send.clone(), &stopped, &watchdog, prepare)?;
  stopped.store(true, Ordering::Release);
  // A confirmed flush replaces timing assumptions; a wedged pipe remains parent-bounded.
  drop(send);
  flushed
    .recv_timeout(limits::ABORT_TIMEOUT)
    .map_err(|e| EngineError::new(ErrorKind::Timeout, "terminal event flush", e.to_string()))?;
  Ok(())
}
pub(crate) fn run_session<M: Media>(
  requests: &Arc<Inbox>,
  send: SyncSender<Event>,
  stopped: &AtomicBool,
  watchdog: &Arc<Watchdog>,
  mut prepare: impl FnMut(SessionSpec, Arc<Interrupts>, Arc<Watchdog>) -> Result<PreparedSession<M>>,
) -> Result<()> {
  let mut state = StateMachine::default();
  let mut prepared: Option<PreparedSession<M>> = None;
  let mut last_stats = Instant::now();
  let mut terminal = None;
  let poll_timer = M::waiter()?;
  while !stopped.load(Ordering::Acquire) {
    let wait = if state.state() == SessionState::Paused {
      Duration::from_millis(100)
    } else if matches!(
      state.state(),
      SessionState::Starting | SessionState::Recording
    ) {
      Duration::from_millis(2)
    } else {
      Duration::from_millis(100)
    };
    let received = if wait == Duration::from_millis(2) {
      poll_timer.wait(1000)?;
      requests.receive(Duration::ZERO)
    } else {
      requests.receive(wait)
    };
    match received {
      Ok(Some(request)) => {
        if let Err(e) = state.request(&request.command) {
          let rejected = Event::Rejected {
            id: request.id,
            error: e.clone(),
          };
          requests.complete(request.id, rejected)?;
          emit(
            &send,
            Event::Rejected {
              id: request.id,
              error: e,
            },
          )?;
          continue;
        }
        emit(&send, Event::State(state.state()))?;
        let stopping = matches!(request.command, Command::Stop);
        let result: Result<()> = (|| {
          match request.command {
            Command::Prepare(spec) => {
              prepared = Some(prepare(
                spec,
                requests.interrupts.clone(),
                watchdog.clone(),
              )?);
              emit(
                &send,
                Event::Prepared(
                  prepared
                    .as_ref()
                    .ok_or_else(|| EngineError::protocol("Prepared session missing"))?
                    .artifact
                    .directory
                    .clone(),
                ),
              )?;
              state.confirm(SessionState::Ready)?;
            },
            Command::Start => {
              prepared
                .as_mut()
                .ok_or_else(|| EngineError::protocol("No prepared session"))?
                .start()?;
            },
            Command::Pause => {
              prepared
                .as_mut()
                .ok_or_else(|| EngineError::protocol("No session"))?
                .pause()?;
              state.confirm(SessionState::Paused)?;
            },
            Command::Resume => {
              prepared
                .as_mut()
                .ok_or_else(|| EngineError::protocol("No session"))?
                .resume()?;
              state.confirm(SessionState::Recording)?;
            },
            Command::Microphone(audible) => {
              prepared
                .as_mut()
                .ok_or_else(|| EngineError::protocol("No session"))?
                .microphone(audible)?;
            },
            Command::Stop => {
              state.confirm(SessionState::Finalizing)?;
              emit(&send, Event::State(state.state()))?;
              if let Some(p) = prepared.as_mut().filter(|p| p.first_encoded) {
                p.finish()?;
                state.confirm(SessionState::Completed)?;
                terminal = Some(if p.snapshot.degraded {
                  OutcomeKind::Degraded
                } else {
                  OutcomeKind::Completed
                });
              } else {
                if let Some(p) = &mut prepared {
                  p.abandon()?;
                }
                state.request(&Command::Abort)?;
                state.confirm(SessionState::Aborted)?;
                terminal = Some(OutcomeKind::Aborted);
              }
            },
            Command::Abort => {
              if let Some(p) = &mut prepared {
                p.abandon()?;
              }
              state.confirm(SessionState::Aborted)?;
              terminal = Some(OutcomeKind::Aborted);
            },
          }
          Ok(())
        })();
        match result {
          Ok(()) => {
            requests.complete(
              request.id,
              Event::Ack {
                id: request.id,
                state: state.state(),
              },
            )?;
            emit(
              &send,
              Event::Ack {
                id: request.id,
                state: state.state(),
              },
            )?;
            emit(&send, Event::State(state.state()))?;
          },
          Err(error)
            if error.kind == ErrorKind::Cancelled
              && requests.interrupts.checkpoint("control", stopping).is_err() =>
          {
            let rejected = Event::Rejected {
              id: request.id,
              error,
            };
            requests.complete(request.id, rejected.clone())?;
            emit(&send, rejected)?;
            // The interrupting command is already admitted and has a reserved priority slot.
            continue;
          },
          Err(e) => {
            watchdog.remember(&e);
            state.fail();
            let outcome = failure(&mut prepared, e);
            emit(&send, Event::Outcome(outcome))?;
            break;
          },
        }
      },
      Ok(None) => {},
      Err(error) if error.kind == ErrorKind::Cancelled => break,
      Err(error) => return Err(error),
    }
    if let Some(kind) = terminal {
      let outcome = if let Some(p) = prepared.as_mut() {
        p.snapshot.state = state.state();
        let published = matches!(kind, OutcomeKind::Completed | OutcomeKind::Degraded);
        let mut outcome = RecordingOutcome {
          thumbnail: p.thumbnail.clone().filter(|_| published),
          kind,
          output: if published {
            Some(p.artifact.output.clone())
          } else {
            None
          },
          partial: if p.artifact.partial.exists() {
            Some(p.artifact.partial.clone())
          } else {
            None
          },
          error: None,
          snapshot: p.snapshot.clone(),
        };
        if let Err(mut error) =
          artifact::write_json(&p.artifact.directory.join("result.json"), &outcome)
        {
          // If publication succeeded, a reporting error must retain the real output path.
          error.recoverable_path = outcome.output.clone().or_else(|| outcome.partial.clone());
          if matches!(outcome.kind, OutcomeKind::Completed | OutcomeKind::Degraded) {
            outcome.kind = OutcomeKind::Degraded;
            outcome.snapshot.degraded = true;
          }
          outcome.error = Some(error);
        }
        outcome
      } else if kind == OutcomeKind::Aborted {
        RecordingOutcome {
          thumbnail: None,
          kind,
          output: None,
          partial: None,
          error: None,
          snapshot: SessionSnapshot {
            state: SessionState::Aborted,
            ..Default::default()
          },
        }
      } else {
        return Err(EngineError::protocol("Terminal session missing"));
      };
      emit(&send, Event::Outcome(outcome))?;
      break;
    }
    if matches!(
      state.state(),
      SessionState::Starting | SessionState::Recording | SessionState::Paused
    ) && let Some(p) = &mut prepared
    {
      match p.tick() {
        Ok(first) => {
          if first && state.state() == SessionState::Starting {
            state.confirm(SessionState::Recording)?;
            p.snapshot.state = SessionState::Recording;
            emit(&send, Event::State(state.state()))?;
          }
        },
        Err(e) => {
          watchdog.remember(&e);
          let _native_stage = watchdog.begin(Stage::Capture, limits::CONTROL_TIMEOUT)?;
          state.fail();
          let outcome = failure(&mut prepared, e);
          emit(&send, Event::Outcome(outcome))?;
          break;
        },
      }
    }
    if last_stats.elapsed() >= Duration::from_secs(1) {
      if let Some(p) = &mut prepared {
        let _native_stage = watchdog.begin(Stage::Capture, limits::CONTROL_TIMEOUT)?;
        if let Err(error) = p
          .check_topology()
          .and_then(|_| p.sample_resources())
          .map_err(|error| p.capture_recovery_error(error))
        {
          watchdog.remember(&error);
          state.fail();
          let outcome = failure(&mut prepared, error);
          emit(&send, Event::Outcome(outcome))?;
          break;
        }
        if p.artifact.partial.exists() {
          match std::fs::metadata(&p.artifact.partial) {
            Ok(metadata) => p.snapshot.bytes_written = metadata.len(),
            Err(error) => {
              state.fail();
              let outcome = failure(&mut prepared, EngineError::io("output size", error));
              emit(&send, Event::Outcome(outcome))?;
              break;
            },
          }
        }
        emit(&send, Event::Stats(p.snapshot.clone()))?;
      }
      last_stats = Instant::now();
    }
  }
  Ok(())
}
pub(crate) fn failure<M: Media>(
  prepared: &mut Option<PreparedSession<M>>,
  mut error: EngineError,
) -> RecordingOutcome {
  let (partial, snapshot) = if let Some(p) = prepared {
    p.snapshot.state = SessionState::Failed;
    error.recoverable_path = Some(p.artifact.partial.clone());
    (Some(p.artifact.partial.clone()), p.snapshot.clone())
  } else {
    (
      None,
      SessionSnapshot {
        state: SessionState::Failed,
        ..Default::default()
      },
    )
  };
  let mut outcome = RecordingOutcome {
    thumbnail: None,
    kind: OutcomeKind::Failed,
    output: None,
    partial,
    error: Some(error),
    snapshot,
  };
  if let Some(p) = prepared
    && let Err(e) = artifact::write_json(&p.artifact.directory.join("result.json"), &outcome)
  {
    if let Some(original) = &mut outcome.error {
      original
        .reason
        .push_str(&format!("; failure manifest: {e}"));
    }
    eprintln!("Failure manifest: {e}");
  }
  outcome
}
