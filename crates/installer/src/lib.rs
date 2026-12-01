//! Installer presentation state. Burn/MSI own installation transactions.
pub mod data;
pub mod motion;
pub mod options;
pub mod pacing;
pub mod placement;
// Reuse the app's bounded native activation endpoint with an isolated installer identity.
#[cfg(feature = "native-instance")]
#[path = "../../../src/app/instance.rs"]
pub mod instance;
/// `HRESULT_FROM_WIN32(ERROR_PRODUCT_VERSION)`: a newer Flinch is installed (downgrade refused).
pub const NEWER_INSTALLED: i32 = 0x8007_0666_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)`: Flinch is installed both per user and per machine.
pub const SCOPE_CONFLICT: i32 = 0x8007_00B7_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INSTALL_ALREADY_RUNNING)`: another installation is running.
pub const INSTALL_BUSY: i32 = 0x8007_0652_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_DISK_FULL)`.
pub const DISK_FULL: i32 = 0x8007_0070_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_CANCELLED)`: the permission prompt was declined.
pub const DECLINED: i32 = 0x8007_04C7_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INSTALL_USEREXIT)`: the user cancelled and Burn rolled back.
pub const USER_EXIT: i32 = 0x8007_0642_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INSTALL_SERVICE_FAILURE)`: Windows Installer could not be reached.
pub const INSTALLER_SERVICE: i32 = 0x8007_0641_u32 as i32;

/// Catalog key for a failure that needs no generic fix line; anything else gets one.
pub fn failure_copy(status: i32) -> Option<&'static str> {
  match status {
    NEWER_INSTALLED => Some("newer_installed"),
    SCOPE_CONFLICT => Some("scope_conflict"),
    _ => None,
  }
}

/// Catalog keys for the failure screen: the reason, then the fix line when one applies.
/// Known failures explain themselves; anything else gets the generic reason and fix.
pub fn failure_lines(status: i32) -> (&'static str, Option<&'static str>) {
  match status {
    INSTALL_BUSY => ("f_busy", Some("f_busy_fix")),
    DISK_FULL => ("f_disk", Some("f_disk_fix")),
    DECLINED => ("f_denied", Some("f_denied_fix")),
    INSTALLER_SERVICE => ("f_service", Some("f_service_fix")),
    _ => match failure_copy(status) {
      Some(reason) => (reason, None),
      None => ("f_generic", Some("f_generic_fix")),
    },
  }
}

/// Burn `stage` values reported for the Flinch package being executed.
pub const STAGE_FILES: i32 = 2;
/// The MSI registers the app; set once the engine reports its registration actions.
pub const STAGE_REGISTERING: i32 = 3;

/// The setup languages, in card order.
pub const LANGUAGES: [&str; 5] = ["en", "fr", "de", "es", "it"];

/// The language recorded for the app after an install or update: the choice when it differs
/// from the display language, otherwise nothing (the app keeps following Windows).
pub fn language_record(chosen: usize, system: usize) -> Option<&'static str> {
  (chosen != system)
    .then(|| LANGUAGES.get(chosen).copied())
    .flatten()
}

/// `major.minor.patch` from the bridge's packed version (10 bits each); empty when unknown.
pub fn unpack_version(packed: i32) -> String {
  if packed < 0 {
    return String::new();
  }
  format!(
    "{}.{}.{}",
    (packed >> 20) & 0x3ff,
    (packed >> 10) & 0x3ff,
    packed & 0x3ff
  )
}

/// Longest log line kept for the failure details.
const LOG_LINE_LIMIT: usize = 160;

/// The last three meaningful lines of a Burn log: its error lines when it has any, otherwise its
/// last lines. Burn's `[pid:tid][time]` prefixes are dropped and long lines are shortened.
pub fn log_tail(text: &str) -> Vec<String> {
  let lines: Vec<&str> = text
    .lines()
    .map(|line| {
      let mut line = line.trim();
      while line.starts_with('[')
        && let Some(end) = line.find(']')
      {
        line = line[end + 1..].trim_start();
      }
      line.trim_end()
    })
    .filter(|line| !line.is_empty())
    .collect();
  let error = |line: &&str| {
    let bytes = line.as_bytes();
    bytes.len() > 4
      && bytes[0] == b'e'
      && bytes[1..4].iter().all(u8::is_ascii_digit)
      && bytes[4] == b':'
  };
  let errors: Vec<&str> = lines.iter().copied().filter(error).collect();
  let chosen = if errors.is_empty() { lines } else { errors };
  chosen[chosen.len().saturating_sub(3)..]
    .iter()
    .map(|line| {
      if line.chars().count() > LOG_LINE_LIMIT {
        let mut short: String = line.chars().take(LOG_LINE_LIMIT - 1).collect();
        short.push('…');
        short
      } else {
        (*line).to_owned()
      }
    })
    .collect()
}

/// Bytes read from the end of the log; Burn's last lines are always within them.
const LOG_WINDOW: u64 = 64 * 1024;

/// The log tail of the file at `path`, reading only its last 64 KiB.
pub fn read_log_tail(path: &std::path::Path) -> std::io::Result<Vec<String>> {
  use std::io::{Read, Seek, SeekFrom};
  let mut file = std::fs::File::open(path)?;
  let length = file.metadata()?.len();
  let start = length.saturating_sub(LOG_WINDOW);
  file.seek(SeekFrom::Start(start))?;
  let mut bytes = Vec::with_capacity((length - start) as usize);
  file.take(LOG_WINDOW).read_to_end(&mut bytes)?;
  let text = String::from_utf8_lossy(&bytes);
  // A window that starts mid-file starts mid-line; drop that partial line.
  let text = if start > 0 {
    text.split_once('\n').map_or("", |(_, rest)| rest)
  } else {
    &text
  };
  Ok(log_tail(text))
}

/// The screen shown for a presentation state. Values match the Slint `screen` property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
  Detecting = 0,
  Language = 1,
  Setup = 2,
  Installing = 3,
  Done = 4,
  Update = 5,
  Manage = 6,
  Uninstall = 7,
  Failed = 8,
  Cancelling = 9,
  Cancelled = 10,
  Progress = 11,
  Result = 12,
}

/// What the installing screen says is happening, with its stage chips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
  pub label: &'static str,
  pub note: Option<&'static str>,
  pub chips: Vec<&'static str>,
  pub current: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
  #[default]
  Detecting,
  Ready,
  Planning,
  Applying,
  Complete,
  Failed,
  Cancelled,
  Closed,
}

#[derive(Clone, Debug, Default)]
pub struct State {
  pub phase: Phase,
  pub installed: bool,
  pub upgrade: bool,
  /// An older Flinch setup is registered but no Flinch is installed (a stale entry, for example
  /// one 1.1.0 left behind). Setup then runs as a fresh install, which also clears that entry.
  pub nothing_installed: bool,
  pub progress: i32,
  pub status: i32,
  pub restart: bool,
  pub display: bool,
  pub operation: i32,
  pub stage: i32,
  pub canceling: bool,
  pub removal_confirmation: bool,
  pub existing_scope: i32,
  pub setup_step: bool,
  pub optional_step: bool,
  pub activation_requested: bool,
  pub close_after_cancel: bool,
  pub finish_requested: bool,
  pub launch_requested: bool,
  pub launch_error: Option<String>,
  /// Burn is waiting for the user to approve elevation.
  pub awaiting_permission: bool,
  /// The last elevation failed; Burn then reports a declined prompt as a user exit.
  pub elevation_failed: bool,
  /// Version of the installation an update replaces; empty when unknown.
  pub installed_version: String,
  /// Last lines of the engine log for the failure details.
  pub log_tail: Vec<String>,
  /// The language this installation's first setup saved (index into `LANGUAGES`).
  pub saved_language: Option<usize>,
  /// Restart Now was chosen on the restart screen.
  pub restart_requested: bool,
  /// The last Restart Now could not restart the computer.
  pub restart_error: bool,
  /// The Done screen's shortcuts were created, so finishing again does not repeat them.
  pub shortcuts_applied: bool,
  /// Remove All Flinch Data was checked when the uninstall was confirmed.
  pub remove_data: bool,
  /// After a successful uninstall with `remove_data`: whether everything was removed.
  pub data_removed: Option<bool>,
  /// The uninstall succeeded but Flinch is still installed: another Flinch setup of the same
  /// version still depends on it, so Burn kept it. Its data then stays too.
  pub still_installed: bool,
}

impl State {
  /// An older Flinch is really installed and this run replaces it.
  pub fn updating(&self) -> bool {
    self.upgrade && !self.nothing_installed
  }

  /// A finished update offers to start Flinch again: the update closed a running one.
  pub fn offers_launch(&self) -> bool {
    self.phase == Phase::Complete
      && self.operation == 6
      && self.updating()
      && !self.restart
      && self.status >= 0
  }

  /// The screen for this state. `Phase::Closed` keeps whatever is showing.
  pub fn screen(&self) -> Option<Screen> {
    let fresh = !self.installed && !self.updating();
    Some(match self.phase {
      _ if self.canceling && self.busy() => Screen::Cancelling,
      Phase::Detecting => Screen::Detecting,
      Phase::Ready if self.removal_confirmation => Screen::Uninstall,
      Phase::Ready if self.installed => Screen::Manage,
      Phase::Ready if self.updating() => Screen::Update,
      Phase::Ready if self.setup_step => Screen::Setup,
      Phase::Ready => Screen::Language,
      Phase::Planning | Phase::Applying if self.operation == 7 => Screen::Done,
      Phase::Planning | Phase::Applying if matches!(self.operation, 4 | 8) => Screen::Progress,
      Phase::Planning | Phase::Applying => Screen::Installing,
      _ if self.optional_step => Screen::Done,
      Phase::Complete if self.operation == 7 || (self.operation == 6 && fresh) => Screen::Done,
      Phase::Complete => Screen::Result,
      Phase::Failed => Screen::Failed,
      Phase::Cancelled => Screen::Cancelled,
      Phase::Closed => return None,
    })
  }

  /// Shortcuts sent with an operation. A fresh install creates none: Done offers them afterwards,
  /// so its defaults never reach the install transaction.
  pub fn shortcut_request(&self, operation: i32, menu: bool, desktop: bool) -> (bool, bool) {
    if operation == 6 && !self.installed && !self.updating() {
      (false, false)
    } else {
      (menu, desktop)
    }
  }

  /// The installing screen's label, note and stage chips. The Visual C++ runtime never shows:
  /// the prerequisite stage installs it before this UI can start.
  pub fn progress(&self) -> Progress {
    let chips = vec!["st_checking", "st_app", "st_finish"];
    let (label, note, chip) = if self.phase != Phase::Applying || self.stage == 0 {
      ("checking", None, "st_checking")
    } else if self.progress >= 100 {
      ("finishing", None, "st_finish")
    } else if self.stage == STAGE_REGISTERING {
      ("registering", None, "st_app")
    } else {
      ("copying", None, "st_app")
    };
    let current = chips
      .iter()
      .position(|key| *key == chip)
      .unwrap_or_default();
    Progress {
      label,
      note,
      chips,
      current,
    }
  }

  /// Restart Now finishes like Restart Later and records the request for the restart itself.
  pub fn restart_now(&mut self, shortcuts: bool) -> Result<Option<i32>, String> {
    if !self.restart {
      return Err("Restart Now requires a pending restart".into());
    }
    let command = self.finish(shortcuts, false)?;
    self.restart_requested = true;
    Ok(command)
  }

  /// Restart Now could not restart the computer: stay on Done with Restart Now available.
  pub fn restart_failed(&mut self) {
    self.restart_requested = false;
    self.restart_error = true;
    self.optional_step = true;
  }

  /// Finish is a user action; callback progress must never launch the app twice.
  pub fn finish(&mut self, shortcuts: bool, launch: bool) -> Result<Option<i32>, String> {
    if !self.optional_step || self.busy() {
      return Err("Finish requires a completed installation".into());
    }
    self.restart_error = false;
    // Only Restart Now asks for a restart, and it sets this after finishing; a later Restart
    // Later (for example after the shortcuts step failed) must never inherit it.
    self.restart_requested = false;
    let command = if shortcuts && !self.shortcuts_applied {
      self.command(7)?
    } else {
      self.optional_step = false;
      self.phase = Phase::Complete;
      None
    };
    self.finish_requested = true;
    self.launch_requested = launch;
    self.launch_error = None;
    Ok(command)
  }

  pub fn take_finish_action(&mut self) -> Option<bool> {
    if self.finish_requested && self.phase == Phase::Complete && !self.optional_step {
      self.finish_requested = false;
      Some(std::mem::take(&mut self.launch_requested) && !self.restart)
    } else {
      None
    }
  }

  pub fn launch_failed(&mut self, error: String) {
    self.optional_step = true;
    self.launch_error = Some(error);
  }

  /// Retry re-runs the operation that failed: install or update, repair, or uninstall.
  /// Detection failures and the Done screen's shortcuts have no operation to repeat.
  pub fn retryable(&self) -> bool {
    self.phase == Phase::Failed && !self.optional_step && matches!(self.operation, 4 | 6 | 8)
  }

  pub fn retry(&mut self) -> Result<Option<i32>, String> {
    if !self.retryable() {
      return Err("Only a failed install, update, repair or uninstall can be retried".into());
    }
    // The uninstall was already confirmed; retrying does not ask again.
    self.removal_confirmation = self.operation == 4;
    self.command(self.operation)
  }

  /// After a successful uninstall that asked for it, Flinch's data is removed once.
  pub fn data_removal_due(&self) -> bool {
    self.phase == Phase::Complete
      && self.operation == 4
      && self.status >= 0
      && self.remove_data
      && !self.still_installed
      && self.data_removed.is_none()
  }

  /// Reserve presentation state before submitting an asynchronous Burn command.
  /// Removing files requires a separate confirmation; Back submits nothing.
  pub fn command(&mut self, operation: i32) -> Result<Option<i32>, String> {
    if self.phase == Phase::Ready && !self.installed && !self.updating() {
      if operation == 11 {
        self.setup_step = true;
        return Ok(None);
      }
      if operation == 0 && self.setup_step {
        self.setup_step = false;
        return Ok(None);
      }
      if operation == 6 && !self.setup_step {
        return Err("Select installation scope before continuing".into());
      }
    }
    if operation == 0 && self.removal_confirmation {
      self.removal_confirmation = false;
      return Ok(None);
    }
    match operation {
      10 if !self.busy() => Ok(Some(0)),
      0 if !self.busy() => Ok(Some(0)),
      9 => {
        self.canceling = true;
        self.close_after_cancel = true;
        Ok(Some(9))
      },
      4 | 6 | 7 | 8 if !self.busy() => {
        if operation == 7 && !self.optional_step {
          return Err("Shortcut choices require a completed fresh installation".into());
        }
        if operation != 6 && operation != 7 && !self.installed {
          return Err("Maintenance requires an installed package".into());
        }
        if operation == 4 && !self.removal_confirmation {
          self.removal_confirmation = true;
          return Ok(None);
        }
        self.removal_confirmation = false;
        self.canceling = false;
        self.close_after_cancel = false;
        self.phase = Phase::Planning;
        self.operation = operation;
        self.progress = 0;
        self.stage = 0;
        self.elevation_failed = false;
        self.log_tail.clear();
        Ok(Some(operation))
      },
      _ => Err("Installer operation is invalid or another operation is active".into()),
    }
  }
  /// The user stopped the operation: Cancel (rolled back), or declining the permission prompt
  /// while cancelling. Declining it otherwise is a failure that Retry can repeat.
  fn stopped(&self, status: i32) -> bool {
    status == USER_EXIT || (status == DECLINED && self.canceling)
  }

  pub fn busy(&self) -> bool {
    matches!(
      self.phase,
      Phase::Detecting | Phase::Planning | Phase::Applying
    )
  }

  pub fn take_activation_request(&mut self) -> bool {
    std::mem::take(&mut self.activation_requested)
  }

  pub fn apply_event(&mut self, kind: i32, value: i32, detail: i32) -> Result<(), String> {
    // Burn turns a declined permission prompt into a user exit ("Failed to elevate"). Without a
    // Cancel or Close request it is a declined prompt, which Retry can repeat.
    let value =
      if matches!(kind, 5 | 6) && value == USER_EXIT && self.elevation_failed && !self.canceling {
        DECLINED
      } else {
        value
      };
    match kind {
      1 => {
        self.installed = value == 1;
        self.upgrade = value == 2;
        self.phase = Phase::Ready;
      },
      2 => {
        self.phase = Phase::Planning;
        self.operation = value;
      },
      3 => self.phase = Phase::Applying,
      4 => self.progress = value.clamp(0, 100),
      5 => {
        let stopped = self.stopped(value);
        self.status = value;
        self.restart |= detail != 0;
        self.canceling = false;
        self.awaiting_permission = false;
        self.phase = if stopped {
          Phase::Cancelled
        } else if value < 0 {
          Phase::Failed
        } else {
          Phase::Complete
        };
        if value >= 0 {
          self.progress = 100;
          if self.operation == 6 && !self.installed && !self.updating() {
            self.optional_step = true;
          }
          if self.operation == 7 {
            self.optional_step = false;
            self.shortcuts_applied = true;
          }
        }
      },
      6 => {
        let stopped = self.stopped(value);
        self.status = value;
        self.canceling = false;
        self.awaiting_permission = false;
        self.phase = if stopped {
          Phase::Cancelled
        } else {
          Phase::Failed
        };
      },
      7 => self.phase = Phase::Closed,
      8 => self.display = value >= 4,
      9 => self.stage = value,
      10 => self.existing_scope = value,
      11 => {
        self.awaiting_permission = false;
        self.elevation_failed = value < 0;
        self.activation_requested |= self.display;
      },
      12 => self.awaiting_permission = true,
      13 => {
        let index = usize::try_from(value)
          .ok()
          .filter(|index| *index < LANGUAGES.len())
          .ok_or_else(|| format!("Unknown saved installer language {value}"))?;
        self.saved_language = Some(index);
      },
      14 => self.installed_version = unpack_version(value),
      _ => return Err(format!("Unknown Burn presentation event {kind}")),
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn finish_waits_for_shortcuts_and_consumes_launch_once() {
    for shortcuts in [false, true] {
      for launch in [false, true] {
        let mut state = State {
          phase: Phase::Complete,
          optional_step: true,
          ..Default::default()
        };
        assert_eq!(
          state.finish(shortcuts, launch).expect("finish"),
          shortcuts.then_some(7)
        );
        if shortcuts {
          assert_eq!(state.take_finish_action(), None);
          state.apply_event(5, -1, 0).expect("shortcut failure");
          assert_eq!(state.take_finish_action(), None);
          state.finish(true, launch).expect("retry shortcuts");
          state.apply_event(5, 0, 0).expect("shortcuts complete");
        }
        assert_eq!(state.take_finish_action(), Some(launch));
        assert_eq!(
          state.take_finish_action(),
          None,
          "coalesced callbacks must not launch twice"
        );
        if launch {
          state.launch_failed("access denied".into());
          assert!(state.optional_step);
          assert_eq!(state.launch_error.as_deref(), Some("access denied"));
          state.finish(false, false).expect("close without launching");
          assert!(state.launch_error.is_none());
          assert_eq!(state.take_finish_action(), Some(false));
        }
      }
    }
    let mut restart = State {
      phase: Phase::Complete,
      optional_step: true,
      restart: true,
      ..Default::default()
    };
    restart.finish(false, true).expect("acknowledge restart");
    assert_eq!(restart.take_finish_action(), Some(false));
    assert!(State::default().finish(false, true).is_err());
  }

  #[test]
  fn cancellation_waits_for_terminal_callback_and_never_masks_committed_success() {
    for phase in [Phase::Detecting, Phase::Planning, Phase::Applying] {
      for event in [5, 6] {
        let mut state = State {
          phase,
          operation: 6,
          ..Default::default()
        };
        assert_eq!(state.command(9).expect("cancel"), Some(9));
        assert!(state.busy(), "wait for Burn's terminal callback");
        assert!(state.close_after_cancel);
        state
          .apply_event(4, 40, 0)
          .expect("progress while stopping");
        assert!(state.canceling);
        state
          .apply_event(event, -2147023294, 0)
          .expect("rollback completed");
        assert_eq!(state.phase, Phase::Cancelled);
        assert!(!state.busy());
        assert!(!state.canceling);
        assert!(!state.optional_step);
        assert_eq!(state.command(0).expect("close after rollback"), Some(0));
        state.setup_step = true;
        assert_eq!(state.command(6).expect("retry install"), Some(6));
        assert!(!state.close_after_cancel);
        assert!(!state.canceling);
      }
    }
    let mut committed = State {
      phase: Phase::Applying,
      operation: 6,
      ..Default::default()
    };
    committed.command(9).expect("late cancel request");
    committed.apply_event(5, 0, 0).expect("already committed");
    assert_eq!(
      committed.phase,
      Phase::Complete,
      "report the actual transaction result"
    );
    assert!(committed.optional_step);
    for event in [5, 6] {
      let mut declined = State {
        phase: Phase::Applying,
        operation: 6,
        ..Default::default()
      };
      declined
        .apply_event(event, DECLINED, 0)
        .expect("UAC declined");
      assert_eq!(
        declined.phase,
        Phase::Failed,
        "declining is a failure Retry repeats"
      );
      assert!(declined.retryable());
      assert!(!declined.close_after_cancel);
      let mut closing = State {
        phase: Phase::Applying,
        operation: 6,
        ..Default::default()
      };
      closing.command(9).expect("close while the prompt is open");
      closing
        .apply_event(event, DECLINED, 0)
        .expect("prompt dismissed");
      assert_eq!(closing.phase, Phase::Cancelled);
      assert!(closing.close_after_cancel);
      // Burn reports the declined prompt as a user exit after a failed elevation.
      let mut refused = State {
        phase: Phase::Applying,
        operation: 6,
        ..Default::default()
      };
      refused
        .apply_event(11, USER_EXIT, 0)
        .expect("elevation failed");
      refused
        .apply_event(event, USER_EXIT, 0)
        .expect("apply ended");
      assert_eq!(
        refused.phase,
        Phase::Failed,
        "a refused prompt offers Retry"
      );
      assert_eq!(refused.status, DECLINED);
      assert!(refused.retryable());
      let mut stopped = State {
        phase: Phase::Applying,
        operation: 6,
        ..Default::default()
      };
      stopped.command(9).expect("cancel while the prompt is open");
      stopped
        .apply_event(11, USER_EXIT, 0)
        .expect("elevation failed");
      stopped
        .apply_event(event, USER_EXIT, 0)
        .expect("apply ended");
      assert_eq!(stopped.phase, Phase::Cancelled);
      let mut rolled_back = State {
        phase: Phase::Applying,
        operation: 6,
        ..Default::default()
      };
      rolled_back.apply_event(11, 0, 0).expect("elevated");
      rolled_back
        .apply_event(event, USER_EXIT, 0)
        .expect("apply ended");
      assert_eq!(
        rolled_back.phase,
        Phase::Cancelled,
        "an elevated user exit stays a cancel"
      );
    }
  }

  #[test]
  fn elevation_completion_survives_coalesced_progress_and_activates_once() {
    for status in [0, -2147023673, -2147467259] {
      let mut state = State {
        phase: Phase::Applying,
        display: true,
        ..Default::default()
      };
      state
        .apply_event(11, status, 0)
        .expect("elevation completed");
      state.apply_event(4, 25, 0).expect("coalesced progress");
      assert_eq!(state.phase, Phase::Applying);
      assert_eq!(state.status, 0, "Apply owns the transaction result");
      assert!(state.take_activation_request());
      assert!(!state.take_activation_request());
      state.apply_event(4, 50, 0).expect("later progress");
      assert!(!state.take_activation_request());
      state.apply_event(11, 0, 0).expect("another elevation");
      assert!(state.take_activation_request());
    }
    let mut hidden = State::default();
    hidden.apply_event(11, 0, 0).expect("silent elevation");
    assert!(!hidden.take_activation_request());
  }

  #[test]
  fn fresh_steps_are_ordered_and_shortcuts_follow_success_only() {
    let mut state = State {
      phase: Phase::Ready,
      ..Default::default()
    };
    assert!(state.command(7).is_err());
    assert!(state.command(6).is_err());
    assert_eq!(state.command(11).expect("next"), None);
    assert!(state.setup_step);
    assert_eq!(state.command(0).expect("back"), None);
    assert!(!state.setup_step);
    state.command(11).expect("next again");
    assert_eq!(state.command(6).expect("install"), Some(6));
    state.apply_event(5, -1, 0).expect("failed install");
    assert!(!state.optional_step);
    state.apply_event(5, 0, 1).expect("successful install");
    assert!(state.optional_step);
    assert_eq!(state.command(7).expect("add shortcuts"), Some(7));
    state
      .apply_event(5, -2147023294, 0)
      .expect("decline shortcut elevation");
    assert!(state.optional_step);
    assert!(state.restart);
    assert_eq!(state.command(7).expect("retry shortcuts"), Some(7));
    state.apply_event(5, 0, 0).expect("shortcuts added");
    assert!(!state.optional_step);
    assert!(state.restart);
    let mut maintenance = State {
      phase: Phase::Ready,
      installed: true,
      ..Default::default()
    };
    maintenance.command(8).expect("repair");
    maintenance.apply_event(5, 0, 0).expect("repair complete");
    assert!(!maintenance.optional_step);
  }

  #[test]
  fn known_detection_failures_have_their_own_copy() {
    assert_eq!(failure_copy(-2147023258), Some("newer_installed"));
    assert_eq!(failure_copy(-2147024713), Some("scope_conflict"));
    assert_eq!(failure_copy(-2147023293), None);
    assert_eq!(failure_copy(-1), None);
    let catalogs: serde_json::Value =
      serde_json::from_str(include_str!("../../../messages/installer-ui.json")).expect("catalog");
    for status in [NEWER_INSTALLED, SCOPE_CONFLICT] {
      let key = failure_copy(status).expect("known failure");
      for locale in ["en", "fr", "de", "es", "it"] {
        assert!(
          catalogs[locale][key]
            .as_str()
            .is_some_and(|copy| !copy.is_empty())
        );
      }
    }
  }

  #[test]
  fn repair_failure_and_reboot_remain_explicit() {
    let mut state = State::default();
    assert!(state.busy());
    state.apply_event(1, 1, 0).expect("detect");
    assert!(state.installed);
    assert!(!state.busy());
    state.apply_event(2, 8, 0).expect("repair plan");
    state.apply_event(3, 0, 0).expect("apply");
    state.apply_event(4, 200, 0).expect("progress");
    assert_eq!(state.progress, 100);
    state.apply_event(5, -2147023293, 0).expect("failure");
    assert_eq!(state.phase, Phase::Failed);
    assert!(!state.busy());
    state.apply_event(5, 0, 1).expect("restart");
    assert!(state.restart);
    assert_eq!(state.phase, Phase::Complete);
    assert!(state.apply_event(99, 0, 0).is_err());
  }

  #[test]
  fn every_state_maps_to_its_screen() {
    let ready = State {
      phase: Phase::Ready,
      ..Default::default()
    };
    assert_eq!(State::default().screen(), Some(Screen::Detecting));
    assert_eq!(ready.screen(), Some(Screen::Language));
    let mut fresh = ready.clone();
    fresh.command(11).expect("continue");
    assert_eq!(fresh.screen(), Some(Screen::Setup));
    fresh.command(0).expect("back");
    assert_eq!(fresh.screen(), Some(Screen::Language));
    // A saved language never skips the Language screen of a fresh install, so Back on Setup
    // always has somewhere to go.
    let mut saved = ready.clone();
    saved.apply_event(13, 2, 0).expect("saved language");
    assert_eq!(saved.screen(), Some(Screen::Language));
    saved.command(11).expect("continue");
    assert_eq!(saved.command(0).expect("back"), None);
    assert_eq!(saved.screen(), Some(Screen::Language));
    let manage = State {
      installed: true,
      ..ready.clone()
    };
    assert_eq!(manage.screen(), Some(Screen::Manage));
    let mut confirm = manage.clone();
    confirm.command(4).expect("ask");
    assert_eq!(confirm.screen(), Some(Screen::Uninstall));
    let update = State {
      upgrade: true,
      ..ready.clone()
    };
    assert_eq!(update.screen(), Some(Screen::Update));
    let mut install = State {
      setup_step: true,
      ..ready.clone()
    };
    install.command(6).expect("install");
    assert_eq!(install.screen(), Some(Screen::Installing));
    install.apply_event(3, 0, 0).expect("apply");
    assert_eq!(install.screen(), Some(Screen::Installing));
    install.command(9).expect("cancel");
    assert_eq!(install.screen(), Some(Screen::Cancelling));
    install.apply_event(5, -2147023294, 0).expect("rolled back");
    assert_eq!(install.screen(), Some(Screen::Cancelled));
    install.setup_step = true;
    install.command(6).expect("again");
    install.apply_event(5, -1, 0).expect("failed");
    assert_eq!(install.screen(), Some(Screen::Failed));
    install.command(6).expect("retry");
    install.apply_event(5, 0, 1).expect("done");
    assert_eq!(install.screen(), Some(Screen::Done));
    install.command(7).expect("shortcuts");
    assert_eq!(install.screen(), Some(Screen::Done));
    install.apply_event(5, -1, 0).expect("shortcuts failed");
    assert_eq!(install.screen(), Some(Screen::Done));
    let mut repair = manage.clone();
    repair.command(8).expect("repair");
    assert_eq!(repair.screen(), Some(Screen::Progress));
    repair.apply_event(5, 0, 0).expect("repaired");
    assert_eq!(repair.screen(), Some(Screen::Result));
    let mut updated = update.clone();
    updated.command(6).expect("update");
    assert_eq!(updated.screen(), Some(Screen::Installing));
    updated.apply_event(5, 0, 0).expect("updated");
    assert_eq!(updated.screen(), Some(Screen::Result));
    updated.apply_event(7, 0, 0).expect("closed");
    assert_eq!(updated.screen(), None);
  }

  #[test]
  fn progress_names_the_current_stage() {
    let mut state = State {
      phase: Phase::Planning,
      ..Default::default()
    };
    let checking = state.progress();
    assert_eq!(checking.label, "checking");
    assert_eq!(checking.chips, ["st_checking", "st_app", "st_finish"]);
    assert_eq!(checking.current, 0);
    state.phase = Phase::Applying;
    assert_eq!(state.progress().label, "checking", "no stage reported yet");
    state.apply_event(9, STAGE_FILES, 0).expect("files");
    let files = state.progress();
    assert_eq!(
      (files.label, files.note, files.current),
      ("copying", None, 1)
    );
    state
      .apply_event(9, STAGE_REGISTERING, 0)
      .expect("registering");
    let registering = state.progress();
    assert_eq!((registering.label, registering.current), ("registering", 1));
    state.progress = 100;
    let finishing = state.progress();
    assert_eq!((finishing.label, finishing.current), ("finishing", 2));
    assert_eq!(finishing.chips, ["st_checking", "st_app", "st_finish"]);
  }

  #[test]
  fn fresh_installs_defer_shortcuts_to_done() {
    let fresh = State::default();
    assert_eq!(fresh.shortcut_request(6, true, true), (false, false));
    assert_eq!(fresh.shortcut_request(7, true, false), (true, false));
    let upgrade = State {
      upgrade: true,
      ..Default::default()
    };
    assert_eq!(upgrade.shortcut_request(6, true, true), (true, true));
    let installed = State {
      installed: true,
      ..Default::default()
    };
    for operation in [4, 8] {
      assert_eq!(
        installed.shortcut_request(operation, false, true),
        (false, true)
      );
    }
  }

  #[test]
  fn the_permission_prompt_shows_until_elevation_or_the_operation_ends() {
    let mut state = State::default();
    for (kind, value) in [(11, 0), (5, 0), (6, -1)] {
      state.apply_event(12, 0, 0).expect("prompt opened");
      assert!(state.awaiting_permission);
      state.apply_event(kind, value, 0).expect("event");
      assert!(!state.awaiting_permission, "event {kind}");
    }
  }

  #[test]
  fn restart_now_finishes_without_launching_and_records_the_request() {
    let mut pending = State {
      phase: Phase::Complete,
      optional_step: true,
      restart: true,
      ..Default::default()
    };
    assert_eq!(pending.restart_now(false).expect("restart now"), None);
    assert!(pending.restart_requested);
    assert_eq!(pending.take_finish_action(), Some(false));
    let mut none = State {
      phase: Phase::Complete,
      optional_step: true,
      ..Default::default()
    };
    assert!(none.restart_now(false).is_err());
    assert!(!none.restart_requested);
  }

  #[test]
  fn failures_explain_themselves_or_fall_back_to_the_generic_fix() {
    assert_eq!(failure_lines(NEWER_INSTALLED), ("newer_installed", None));
    assert_eq!(failure_lines(SCOPE_CONFLICT), ("scope_conflict", None));
    assert_eq!(
      failure_lines(-2147023293),
      ("f_generic", Some("f_generic_fix"))
    );
    assert_eq!(
      failure_lines(0x8007_0652_u32 as i32),
      ("f_busy", Some("f_busy_fix"))
    );
    assert_eq!(
      failure_lines(0x8007_0070_u32 as i32),
      ("f_disk", Some("f_disk_fix"))
    );
    assert_eq!(
      failure_lines(0x8007_04C7_u32 as i32),
      ("f_denied", Some("f_denied_fix"))
    );
    assert_eq!(
      failure_lines(0x8007_0641_u32 as i32),
      ("f_service", Some("f_service_fix"))
    );
    let catalogs: serde_json::Value =
      serde_json::from_str(include_str!("../../../messages/installer-ui.json")).expect("catalog");
    for status in [INSTALL_BUSY, DISK_FULL, DECLINED, INSTALLER_SERVICE, -1] {
      let (reason, fix) = failure_lines(status);
      for locale in LANGUAGES {
        for key in [Some(reason), fix].into_iter().flatten() {
          assert!(
            catalogs[locale][key]
              .as_str()
              .is_some_and(|copy| !copy.is_empty()),
            "{locale}/{key}"
          );
        }
      }
    }
  }

  #[test]
  fn retry_repeats_the_failed_operation_without_asking_again() {
    for (operation, installed) in [(6, false), (8, true), (4, true)] {
      let mut state = State {
        phase: Phase::Failed,
        operation,
        installed,
        status: -1,
        log_tail: vec!["e000: Error 0x80070643".into()],
        ..Default::default()
      };
      assert!(state.retryable());
      assert_eq!(state.retry().expect("retry"), Some(operation));
      assert_eq!(state.phase, Phase::Planning);
      assert!(!state.removal_confirmation);
      assert!(
        state.log_tail.is_empty(),
        "the old details go with the old failure"
      );
      assert!(state.retry().is_err(), "busy");
    }
    for (operation, optional) in [(0, false), (7, true), (6, true)] {
      let mut state = State {
        phase: Phase::Failed,
        operation,
        optional_step: optional,
        ..Default::default()
      };
      assert!(!state.retryable(), "operation {operation}");
      assert!(state.retry().is_err());
    }
  }

  #[test]
  fn log_tails_keep_three_bounded_error_lines() {
    let log = "[0D44:2B2C][2026-11-30T10:00:00]i001: Burn x64 v7.0.0\n\
      [0D44:2B2C][2026-11-30T10:00:01]e000: Error 0x80070643: Failed to install MSI package.\n\
      \n\
      [0D44:2B2C][2026-11-30T10:00:02]e000: Error 0x80070643: Failed to execute MSI package.\n\
      [0D44:2B2C][2026-11-30T10:00:03]e350: Failed to commit.\n\
      [0D44:2B2C][2026-11-30T10:00:04]e000: Error 0x80070643: Apply failed.\n\
      [0D44:2B2C][2026-11-30T10:00:05]i399: Apply complete, result: 0x80070643\n";
    assert_eq!(
      log_tail(log),
      [
        "e000: Error 0x80070643: Failed to execute MSI package.",
        "e350: Failed to commit.",
        "e000: Error 0x80070643: Apply failed.",
      ]
    );
    assert_eq!(
      log_tail("[1:2][t]i001: one\r\n[1:2][t]i002: two\r\n"),
      ["i001: one", "i002: two"],
      "without error lines the last lines stay"
    );
    assert!(log_tail("").is_empty());
    let long = format!("e000: {}", "x".repeat(400));
    let tail = log_tail(&long);
    assert_eq!(tail[0].chars().count(), 160);
    assert!(tail[0].ends_with('…'));
    let path =
      std::env::temp_dir().join(format!("flinch-installer-log-{}.log", std::process::id()));
    let mut text = "i000: filler line\n".repeat(8000);
    text.push_str("[1:2][t]e000: Error 0x80070652: Another install.\n");
    std::fs::write(&path, text).expect("write log");
    let read = read_log_tail(&path);
    std::fs::remove_file(&path).expect("remove log");
    assert_eq!(
      read.expect("read log"),
      ["e000: Error 0x80070652: Another install."]
    );
  }

  #[test]
  fn engine_values_reach_the_ui_checked() {
    let mut state = State::default();
    state
      .apply_event(14, (1 << 20) | (2 << 10) | 1, 0)
      .expect("version");
    assert_eq!(state.installed_version, "1.2.1");
    state.apply_event(14, -1, 0).expect("unknown version");
    assert_eq!(state.installed_version, "");
    state.apply_event(13, 4, 0).expect("saved language");
    assert_eq!(state.saved_language, Some(4));
    assert!(state.apply_event(13, 5, 0).is_err());
    assert!(state.apply_event(13, -1, 0).is_err());
    assert_eq!(state.saved_language, Some(4));
  }

  #[test]
  fn the_language_is_recorded_only_when_it_differs_from_windows() {
    assert_eq!(language_record(0, 0), None);
    assert_eq!(language_record(1, 0), Some("fr"));
    assert_eq!(language_record(0, 2), Some("en"));
    assert_eq!(language_record(4, 4), None);
    assert_eq!(language_record(9, 0), None);
  }

  #[test]
  fn data_is_removed_once_after_a_successful_uninstall_that_asked() {
    let mut state = State {
      phase: Phase::Ready,
      installed: true,
      remove_data: true,
      ..Default::default()
    };
    state.removal_confirmation = true;
    state.command(4).expect("uninstall");
    assert!(
      !state.data_removal_due(),
      "not before the uninstall finished"
    );
    state.apply_event(5, -1, 0).expect("failed");
    assert!(!state.data_removal_due(), "never after a failed uninstall");
    state.retry().expect("retry");
    state.apply_event(5, 0, 0).expect("uninstalled");
    assert!(state.data_removal_due());
    state.data_removed = Some(true);
    assert!(!state.data_removal_due());
    let mut kept = State {
      phase: Phase::Complete,
      operation: 4,
      ..Default::default()
    };
    assert!(!kept.data_removal_due());
    kept.remove_data = true;
    kept.operation = 8;
    assert!(!kept.data_removal_due(), "repair never removes data");
  }

  #[test]
  fn a_failed_restart_keeps_restart_now_without_repeating_shortcuts() {
    let mut state = State {
      phase: Phase::Complete,
      operation: 6,
      optional_step: true,
      restart: true,
      ..Default::default()
    };
    assert_eq!(state.restart_now(true).expect("restart now"), Some(7));
    state.apply_event(5, 0, 1).expect("shortcuts added");
    assert!(state.shortcuts_applied);
    assert_eq!(state.take_finish_action(), Some(false));
    assert!(state.restart_requested);
    state.restart_failed();
    assert!(state.restart_error && state.optional_step && !state.restart_requested);
    assert_eq!(state.screen(), Some(Screen::Done));
    assert_eq!(
      state.restart_now(true).expect("again"),
      None,
      "shortcuts already exist"
    );
    assert!(!state.restart_error);
    assert_eq!(state.take_finish_action(), Some(false));
    assert!(state.restart_requested);
  }

  #[test]
  fn a_stale_older_entry_runs_as_a_fresh_install() {
    let stale = State {
      phase: Phase::Ready,
      upgrade: true,
      nothing_installed: true,
      ..Default::default()
    };
    assert_eq!(stale.screen(), Some(Screen::Language));
    assert_eq!(
      stale.shortcut_request(6, true, true),
      (false, false),
      "Done offers shortcuts"
    );
    let real = State {
      phase: Phase::Ready,
      upgrade: true,
      ..Default::default()
    };
    assert_eq!(real.screen(), Some(Screen::Update));
  }

  #[test]
  fn only_a_finished_update_offers_to_start_flinch() {
    let updated = State {
      phase: Phase::Complete,
      operation: 6,
      upgrade: true,
      ..Default::default()
    };
    assert!(updated.offers_launch());
    assert!(
      !State {
        restart: true,
        ..updated.clone()
      }
      .offers_launch()
    );
    assert!(
      !State {
        operation: 8,
        ..updated.clone()
      }
      .offers_launch()
    );
    assert!(
      !State {
        upgrade: false,
        ..updated
      }
      .offers_launch()
    );
  }

  #[test]
  fn restart_later_after_failed_shortcuts_never_restarts() {
    let mut state = State {
      phase: Phase::Complete,
      operation: 6,
      optional_step: true,
      restart: true,
      ..Default::default()
    };
    assert_eq!(state.restart_now(true).expect("restart now"), Some(7));
    state.apply_event(5, -1, 0).expect("shortcut failure");
    assert_eq!(state.take_finish_action(), None);
    assert_eq!(state.finish(false, false).expect("restart later"), None);
    assert_eq!(state.take_finish_action(), Some(false));
    assert!(
      !state.restart_requested,
      "Restart Later must not restart the computer"
    );
  }

  #[test]
  fn removal_requires_confirmation_and_commands_reserve_before_callbacks() {
    let mut state = State {
      phase: Phase::Ready,
      installed: true,
      ..Default::default()
    };
    assert_eq!(state.command(4).expect("request removal"), None);
    assert!(state.removal_confirmation);
    assert_eq!(state.command(0).expect("back"), None);
    assert!(!state.removal_confirmation);
    assert_eq!(state.command(4).expect("request again"), None);
    assert_eq!(state.command(4).expect("confirm"), Some(4));
    assert_eq!(state.phase, Phase::Planning);
    assert!(state.command(8).is_err());
    assert_eq!(state.command(9).expect("cancel"), Some(9));
    state
      .apply_event(5, -2147023294, 0)
      .expect("cancel complete");
    assert_eq!(state.phase, Phase::Cancelled);
    assert!(!state.canceling);
    let mut fresh = State {
      phase: Phase::Ready,
      ..Default::default()
    };
    assert!(fresh.command(4).is_err());
    assert!(fresh.command(8).is_err());
  }
}
