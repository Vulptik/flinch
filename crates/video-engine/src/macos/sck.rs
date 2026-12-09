//! A running ScreenCaptureKit stream, shared by the screen source (`stream`) and the sound
//! sources (`audio`). The stream lives on its own thread from its start to its stop, since its
//! objects stay on the thread that made them; samples and the stream's end reach the source
//! through its handlers, on ScreenCaptureKit's sample queue.
use crate::{EngineError, ErrorKind, Result};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{
  AllocAnyThread, DefinedClass, define_class, msg_send,
  rc::Retained,
  runtime::{NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
  SCContentFilter, SCRunningApplication, SCShareableContent, SCStream, SCStreamConfiguration,
  SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};
use std::{
  sync::mpsc::{self, Receiver, Sender},
  thread::JoinHandle,
  time::Duration,
};

/// How long ScreenCaptureKit has to list the displays, start or stop a stream.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Called with each sample and its output.
type SampleHandler = Box<dyn Fn(&CMSampleBuffer, SCStreamOutputType) + Send + Sync>;
/// Sets a new stream's configuration.
type Configure = Box<dyn FnOnce(&SCStreamConfiguration) -> Result<()> + Send>;

/// What a stream calls back with, on ScreenCaptureKit's sample queue.
pub(crate) struct Handlers {
  pub(crate) sample: SampleHandler,
  /// The system ended the stream, with its reason.
  pub(crate) stopped: Box<dyn Fn(String) + Send + Sync>,
}

/// What a stream records.
pub(crate) struct Settings {
  /// The stage its errors name, such as "ScreenCaptureKit capture".
  pub(crate) stage: &'static str,
  /// The CoreGraphics display it shows; `None` takes the first display ScreenCaptureKit offers
  /// (a sound stream still needs one).
  pub(crate) display: Option<u32>,
  /// Sets the stream's configuration.
  pub(crate) configure: Configure,
  /// The outputs the handlers receive.
  pub(crate) outputs: Vec<SCStreamOutputType>,
}

/// A ScreenCaptureKit failure with its error's description.
pub(crate) fn described(reason: &str, error: *mut NSError) -> String {
  // SAFETY: ScreenCaptureKit passes a valid error or null, retained for the call.
  match unsafe { Retained::retain(error) } {
    Some(error) => format!("{reason}: {}", error.localizedDescription()),
    None => reason.to_owned(),
  }
}

/// A started stream; dropping it stops the stream.
pub(crate) struct Running {
  stage: &'static str,
  quit: Option<Sender<()>>,
  thread: Option<JoinHandle<Result<()>>>,
}

impl Running {
  /// Starts a stream and waits until ScreenCaptureKit has started it.
  pub(crate) fn start(settings: Settings, handlers: Handlers) -> Result<Self> {
    let stage = settings.stage;
    let (quit, quits) = mpsc::channel();
    let (started, starts) = mpsc::channel();
    let thread = std::thread::Builder::new()
      .name("ScreenCaptureKit stream".into())
      .spawn(move || {
        let result = run(settings, handlers, &started, &quits);
        if let Err(error) = &result {
          // Before the start answer, the error is that answer; after it, the stop's failure,
          // which `stop` returns. The owner may have given up waiting.
          let _ = started.send(Err(error.clone()));
        }
        result
      })
      .map_err(|e| EngineError::io("ScreenCaptureKit thread", e))?;
    let mut running = Self {
      stage,
      quit: Some(quit),
      thread: Some(thread),
    };
    let answer = starts.recv_timeout(ANSWER_TIMEOUT * 2).unwrap_or_else(|_| {
      Err(EngineError::new(
        ErrorKind::Timeout,
        stage,
        "ScreenCaptureKit did not start the stream",
      ))
    });
    if let Err(error) = answer {
      // The start failed; the thread's own error is the one already returned.
      let _ = running.stop();
      return Err(error);
    }
    Ok(running)
  }

  /// Whether the stream has not been stopped.
  pub(crate) fn running(&self) -> bool {
    self.thread.is_some()
  }

  /// Stops the stream and waits for its thread.
  pub(crate) fn stop(&mut self) -> Result<()> {
    if let Some(quit) = self.quit.take() {
      // The thread may have ended already; then there is nothing to stop.
      let _ = quit.send(());
    }
    match self.thread.take().map(JoinHandle::join) {
      None | Some(Ok(Ok(()))) => Ok(()),
      Some(Ok(Err(error))) => Err(error),
      Some(Err(_)) => Err(EngineError::new(
        ErrorKind::Native,
        self.stage,
        "The ScreenCaptureKit thread panicked",
      )),
    }
  }
}

impl Drop for Running {
  fn drop(&mut self) {
    if let Err(error) = self.stop() {
      eprintln!("{error}");
    }
  }
}

/// The stream's thread: finds the display, starts the stream, answers `started`, then holds the
/// stream until `quits` says to stop it.
fn run(
  settings: Settings,
  handlers: Handlers,
  started: &Sender<Result<()>>,
  quits: &Receiver<()>,
) -> Result<()> {
  let stage = settings.stage;
  let refused = |reason: String| EngineError::new(ErrorKind::Capability, stage, reason);
  let content = shareable_content(stage)?;
  // SAFETY: `content` is a valid snapshot for the duration of the call.
  let displays = unsafe { content.displays() };
  let display = match settings.display {
    Some(wanted) => displays
      .iter()
      // SAFETY: plain property read on a valid display.
      .find(|display| unsafe { display.displayID() } == wanted)
      .ok_or_else(|| refused(format!("Display {wanted} is not available")))?,
    None => displays
      .firstObject()
      .ok_or_else(|| refused("ScreenCaptureKit offers no display".to_owned()))?,
  };
  // Flinch's own windows stay out of every recording, as Windows keeps its recording overlay out
  // with `WDA_EXCLUDEFROMCAPTURE`: the recording border and toolbar may then sit on the recorded
  // area. ScreenCaptureKit leaves out a whole app, so Flinch's pins and Settings stay out too,
  // and any sound Flinch plays; screenshots are not filtered. The app is this worker's parent.
  let host = std::os::unix::process::parent_id() as i32;
  // SAFETY: `content` is a valid snapshot; plain property reads on its applications.
  let flinch: Retained<NSArray<SCRunningApplication>> = unsafe {
    NSArray::from_retained_slice(
      &content
        .applications()
        .iter()
        .filter(|app| app.processID() == host)
        .collect::<Vec<_>>(),
    )
  };
  let none = NSArray::new();
  // SAFETY: a new filter and configuration from a valid display and applications.
  let (filter, configuration) = unsafe {
    (
      SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
        SCContentFilter::alloc(),
        &display,
        &flinch,
        &none,
      ),
      SCStreamConfiguration::new(),
    )
  };
  (settings.configure)(&configuration)?;
  let output = Output::new(handlers);
  let delegate = ProtocolObject::<dyn SCStreamDelegate>::from_ref(&*output);
  // SAFETY: the filter and configuration are valid; the stream keeps the delegate weakly, and
  // `output` outlives the stream on this thread.
  let stream = unsafe {
    SCStream::initWithFilter_configuration_delegate(
      SCStream::alloc(),
      &filter,
      &configuration,
      Some(delegate),
    )
  };
  let queue = DispatchQueue::new("dev.vulptik.flinch.capture", None);
  for kind in settings.outputs {
    // SAFETY: the output and queue are valid and stay alive while the stream runs.
    unsafe {
      stream.addStreamOutput_type_sampleHandlerQueue_error(
        ProtocolObject::<dyn SCStreamOutput>::from_ref(&*output),
        kind,
        Some(&queue),
      )
    }
    .map_err(|error| refused(error.localizedDescription().to_string()))?;
  }
  answer(|handler| {
    // SAFETY: the handler matches the completion handler's signature and owns what it uses.
    unsafe { stream.startCaptureWithCompletionHandler(Some(handler)) }
  })
  .map_err(|reason| refused(format!("Cannot start the stream: {reason}")))?;
  // The owner may have given up waiting; it then stops this stream at once.
  let _ = started.send(Ok(()));
  // Any message, or the owner going away, stops the stream.
  let _ = quits.recv();
  answer(|handler| {
    // SAFETY: as for the start.
    unsafe { stream.stopCaptureWithCompletionHandler(Some(handler)) }
  })
  .map_err(|reason| {
    EngineError::new(
      ErrorKind::DeviceLost,
      stage,
      format!("Cannot stop the stream: {reason}"),
    )
  })
}

/// The displays ScreenCaptureKit offers. A refusal is the missing Screen Recording permission.
fn shareable_content(stage: &'static str) -> Result<Retained<SCShareableContent>> {
  let (sender, answers) = mpsc::channel();
  let handler = RcBlock::new(
    move |content: *mut SCShareableContent, error: *mut NSError| {
      // SAFETY: ScreenCaptureKit passes a valid content object or null, retained for the call.
      let content = unsafe { Retained::retain(content) };
      let _ = sender.send(content.ok_or_else(|| {
        described(
          "Screen Recording is not allowed for Flinch, or the displays cannot be listed",
          error,
        )
      }));
    },
  );
  // SAFETY: the handler matches the completion handler's signature and owns everything it uses.
  unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
  answers
    .recv_timeout(ANSWER_TIMEOUT)
    .map_err(|_| {
      EngineError::new(
        ErrorKind::Timeout,
        stage,
        "ScreenCaptureKit did not list the displays",
      )
    })?
    .map_err(|reason| EngineError::new(ErrorKind::Capability, stage, reason))
}

/// Runs `call` with a completion handler and waits for its answer.
fn answer(
  call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>),
) -> std::result::Result<(), String> {
  let (sender, answers) = mpsc::channel();
  let handler = RcBlock::new(move |error: *mut NSError| {
    let _ = sender.send(if error.is_null() {
      Ok(())
    } else {
      Err(described("ScreenCaptureKit refused", error))
    });
  });
  call(&handler);
  answers
    .recv_timeout(ANSWER_TIMEOUT)
    .map_err(|_| "ScreenCaptureKit did not answer".to_owned())?
}

define_class!(
  /// Receives a stream's samples on its sample queue, and its end.
  #[unsafe(super(NSObject))]
  #[name = "FlinchStreamOutput"]
  #[ivars = Handlers]
  struct Output;

  unsafe impl NSObjectProtocol for Output {}

  unsafe impl SCStreamOutput for Output {
    #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
    fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
      (self.ivars().sample)(sample, kind);
    }
  }

  unsafe impl SCStreamDelegate for Output {
    #[unsafe(method(stream:didStopWithError:))]
    fn did_stop(&self, _stream: &SCStream, error: &NSError) {
      (self.ivars().stopped)(error.localizedDescription().to_string());
    }
  }
);

impl Output {
  fn new(handlers: Handlers) -> Retained<Self> {
    let this = Self::alloc().set_ivars(handlers);
    // SAFETY: NSObject's init on a freshly allocated instance.
    unsafe { msg_send![super(this), init] }
  }
}
