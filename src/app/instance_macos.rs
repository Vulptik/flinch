//! Single instance on macOS: an exclusive lock on a file in the user's cache directory, released
//! when the instance shuts down or exits.
//!
//! macOS itself keeps one copy of an app running: opening Flinch again from Finder, the Dock,
//! Spotlight or `open` does not start a process but sends the running one a reopen event, which
//! shows settings, as a second launch does on Windows. Only starting the executable directly runs
//! a second process; it finds the lock taken and exits.

use std::{
  fs::{File, OpenOptions, TryLockError},
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

use anyhow::Context;
use objc2::{
  AllocAnyThread, DefinedClass, define_class, msg_send, rc::Retained, runtime::NSObject, sel,
};
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSObjectProtocol};

const IDENTIFIER: &str = "dev.vulptik.Flinch";
/// The reopen Apple event: `kCoreEventClass`, `kAEReopenApplication`.
const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
const REOPEN_APPLICATION: u32 = u32::from_be_bytes(*b"rapp");

type Show = Arc<dyn Fn() + Send + Sync>;

/// How long a reopen waits before showing settings, for a notification click that comes with it.
const REOPEN_DELAY: Duration = Duration::from_millis(300);
/// How close a notification click must be to a reopen to have caused it.
const CLICK_WINDOW: Duration = Duration::from_secs(1);

/// When a notification was last clicked.
static CLICKED: Mutex<Option<Instant>> = Mutex::new(None);

/// Notes a click on one of Flinch's notifications. macOS also asks Flinch to reopen then, as for a
/// second launch, and that reopen is the click's, not a request for settings.
pub(crate) fn notification_clicked() {
  match CLICKED.lock() {
    Ok(mut clicked) => *clicked = Some(Instant::now()),
    Err(error) => tracing::warn!(%error, "Notification click state poisoned"),
  }
}

/// Whether a notification click came within `CLICK_WINDOW` of now.
fn clicked_recently() -> bool {
  match CLICKED.lock() {
    Ok(clicked) => clicked.is_some_and(|at| at.elapsed() <= CLICK_WINDOW),
    Err(error) => {
      tracing::warn!(%error, "Notification click state poisoned");
      false
    },
  }
}

thread_local! {
  /// The reopen handler; the Apple event manager does not keep it alive.
  static REOPEN: std::cell::RefCell<Option<Retained<Reopen>>> = const { std::cell::RefCell::new(None) };
}

pub struct Instance(Mutex<Option<File>>);

impl Instance {
  pub fn acquire(
    suffix: &str,
    callback: impl Fn() + Send + Sync + 'static,
    _shutdown: impl Fn() -> Result<(), String> + Send + Sync + 'static,
  ) -> anyhow::Result<Option<Self>> {
    let directory = dirs::cache_dir().context("No cache directory for the single-instance lock")?;
    std::fs::create_dir_all(&directory)
      .with_context(|| format!("Create {}", directory.display()))?;
    let path = directory.join(format!("{IDENTIFIER}{suffix}.lock"));
    let file = OpenOptions::new()
      .create(true)
      .write(true)
      .truncate(false)
      .open(&path)
      .with_context(|| format!("Open {}", path.display()))?;
    match file.try_lock() {
      Ok(()) => {
        listen(Arc::new(callback));
        Ok(Some(Self(Mutex::new(Some(file)))))
      },
      Err(TryLockError::WouldBlock) => {
        tracing::info!("Flinch is already running; this launch exits");
        Ok(None)
      },
      Err(TryLockError::Error(error)) => {
        Err(error).with_context(|| format!("Lock {}", path.display()))
      },
    }
  }

  /// Releases the lock so a new instance can start.
  pub fn shutdown(&self) {
    match self.0.lock() {
      Ok(mut owned) => drop(owned.take()),
      Err(error) => tracing::error!(%error, "Single-instance lock state poisoned"),
    }
  }
}

/// Takes reopen events once the event loop runs: AppKit installs its own reopen handler when it
/// finishes launching, which this one replaces.
fn listen(show: Show) {
  let reopen = Reopen::new(show);
  flinch_settings::slint::Timer::single_shot(Duration::ZERO, move || {
    let manager = NSAppleEventManager::sharedAppleEventManager();
    // SAFETY: `reopen` answers the selector with the handler signature the manager calls, and
    // REOPEN keeps it alive for the life of the process.
    unsafe {
      manager.setEventHandler_andSelector_forEventClass_andEventID(
        &reopen,
        sel!(handleReopen:withReplyEvent:),
        CORE_EVENT_CLASS,
        REOPEN_APPLICATION,
      );
    }
    REOPEN.with(|slot| *slot.borrow_mut() = Some(reopen));
  });
}

define_class!(
  /// Shows settings when Flinch is opened again while it runs.
  #[unsafe(super(NSObject))]
  #[name = "FlinchReopenHandler"]
  #[ivars = Show]
  struct Reopen;

  unsafe impl NSObjectProtocol for Reopen {}

  impl Reopen {
    #[unsafe(method(handleReopen:withReplyEvent:))]
    fn handle_reopen(&self, _event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
      // A notification click's reopen may come before or after the click itself.
      let show = Arc::clone(self.ivars());
      flinch_settings::slint::Timer::single_shot(REOPEN_DELAY, move || {
        if clicked_recently() {
          tracing::debug!("Reopened by a notification click; settings stay closed");
        } else {
          show();
        }
      });
    }
  }
);

impl Reopen {
  fn new(show: Show) -> Retained<Self> {
    let this = Self::alloc().set_ivars(show);
    // SAFETY: NSObject's init on a freshly allocated instance.
    unsafe { msg_send![super(this), init] }
  }
}
