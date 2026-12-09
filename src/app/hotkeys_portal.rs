//! Global shortcuts through the XDG GlobalShortcuts portal: the only route inside Flatpak, and the
//! route on Wayland desktops other than GNOME.
//!
//! The portal binds a whole set of shortcuts per session, and the desktop may ask the user to
//! confirm it, so registrations are collected and the set is bound once it has been still for a
//! moment, on the portal's own thread. A changed set is bound in a fresh session; an emptied one
//! (while Settings records a shortcut) keeps its session and only stops presses. A press
//! reaches the same dispatch as a GNOME shortcut's forwarded launch.

use ashpd::desktop::{
  Session,
  global_shortcuts::{ConfigureShortcutsOptions, GlobalShortcuts, NewShortcut},
};
use futures_util::StreamExt;
use global_hotkey::hotkey::{HotKey, Modifiers};
use std::{
  cell::RefCell,
  collections::{BTreeMap, BTreeSet},
  time::Duration,
};
use tokio::sync::mpsc;

/// How long the set must stay unchanged before it is bound, or the desktop would ask once per
/// step: startup registers one shortcut at a time, and a shortcut edit in Settings tests the new
/// key alone, saves, then restores every shortcut, each step waiting for the UI thread.
const SETTLE: Duration = Duration::from_secs(1);
/// How long the portal has to show that it exists.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// The desktop may show a confirmation dialog, so binding waits for the user.
const BIND_TIMEOUT: Duration = Duration::from_secs(120);
/// Shortcut ids in the portal: `flinch-<hotkey id>`.
const ID_PREFIX: &str = "flinch-";

/// The shortcuts Flinch wants, by hotkey id, as portal triggers.
type Wanted = BTreeMap<u32, String>;
/// What each shortcut does, by hotkey id, as the desktop's dialog names it.
static LABELS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<u32, String>>> =
  std::sync::LazyLock::new(Default::default);
/// The app's language, for the notice about shortcuts bound without keys.
static LANGUAGE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Set once that notice has been shown, so it shows at most once per run.
static KEYLESS_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Hotkey ids the desktop holds without keys, or did not take: their shortcut does nothing.
static UNCONFIRMED: std::sync::Mutex<BTreeSet<u32>> = std::sync::Mutex::new(BTreeSet::new());

/// Whether the desktop left hotkey `id` without keys, such as when the user declined it.
pub fn unconfirmed(id: u32) -> bool {
  UNCONFIRMED
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .contains(&id)
}

/// Wakes the portal thread to show the desktop's settings for Flinch's shortcuts.
static CONFIGURE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Asks the desktop to let the user give keys to hotkey `id` when it holds it without any: the
/// same keys entered again bind nothing new, so the desktop would not ask about them otherwise.
pub fn confirm(id: u32) {
  if unconfirmed(id) {
    CONFIGURE.notify_one();
  }
}

/// Wakes the portal thread to hand the desktop's hold on Flinch's keys back.
static RELEASE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Lets go of every key the desktop holds for Flinch until the next shortcut set binds them again.
/// The desktop takes a bound shortcut's keys from every window, Settings' shortcut field included,
/// so Settings releases them while the user records a new shortcut.
pub fn release_keys() {
  RELEASE.notify_one();
}

fn set_unconfirmed(ids: BTreeSet<u32>) {
  {
    let mut unconfirmed = UNCONFIRMED
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *unconfirmed == ids {
      return;
    }
    *unconfirmed = ids;
  }
  #[cfg(feature = "native-settings")]
  crate::settings::native_host::shortcuts_changed();
}

/// Why a set of shortcuts was not bound.
enum Unbound {
  /// The desktop said no: the user declined, or the call failed.
  Refused(ashpd::Error),
  /// No answer in time; a confirmation may still be open.
  Unanswered,
}

/// The app's language, for what Flinch tells the user about its shortcuts.
pub fn set_language(language: String) {
  *LANGUAGE
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner) = language;
}

/// Names the shortcut `hotkey` for the desktop's dialog, such as "Screenshots – Area".
pub fn describe(hotkey: &HotKey, label: String) {
  LABELS
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .insert(hotkey.id(), label);
}

pub struct Shortcuts {
  wanted: RefCell<Wanted>,
  sender: mpsc::UnboundedSender<Wanted>,
}

impl Shortcuts {
  /// Starts the portal thread and waits until the portal is known to exist.
  pub fn start() -> Result<Self, String> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let (ready, probe) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
      .name("flinch-portal-shortcuts".into())
      .spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
          .enable_all()
          .build()
        {
          Ok(runtime) => runtime,
          Err(error) => {
            let _ = ready.send(Err(format!("Cannot start the shortcuts runtime: {error}")));
            return;
          },
        };
        runtime.block_on(run(receiver, ready));
      })
      .map_err(|error| format!("Cannot start the shortcuts thread: {error}"))?;
    probe
      .recv_timeout(PROBE_TIMEOUT)
      .map_err(|_| "The GlobalShortcuts portal did not answer".to_owned())??;
    Ok(Self {
      wanted: RefCell::new(Wanted::new()),
      sender,
    })
  }

  pub fn register(&self, hotkey: HotKey) -> Result<(), String> {
    let trigger = trigger(&hotkey)?;
    self.change(|wanted| {
      wanted.insert(hotkey.id(), trigger);
    })
  }

  pub fn unregister(&self, hotkey: HotKey) -> Result<(), String> {
    self.change(|wanted| {
      wanted.remove(&hotkey.id());
    })
  }

  fn change(&self, edit: impl FnOnce(&mut Wanted)) -> Result<(), String> {
    let mut wanted = self.wanted.borrow_mut();
    edit(&mut wanted);
    tracing::debug!(ids = ?wanted.keys().collect::<Vec<_>>(), "Portal shortcut set changed");
    self
      .sender
      .send(wanted.clone())
      .map_err(|_| "The GlobalShortcuts portal thread has stopped".to_owned())
  }
}

async fn run(
  mut receiver: mpsc::UnboundedReceiver<Wanted>,
  ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
  let portal = match async {
    let connection = crate::app::desktop_entry::portal_connection().await?;
    GlobalShortcuts::with_connection(connection).await
  }
  .await
  {
    Ok(portal) => portal,
    Err(error) => {
      let _ = ready.send(Err(format!("No GlobalShortcuts portal: {error}")));
      return;
    },
  };
  let activations = match portal.receive_activated().await {
    Ok(activations) => activations,
    Err(error) => {
      let _ = ready.send(Err(format!("Cannot follow shortcut presses: {error}")));
      return;
    },
  };
  let changes = match portal.receive_shortcuts_changed().await {
    Ok(changes) => changes,
    Err(error) => {
      let _ = ready.send(Err(format!("Cannot follow shortcut changes: {error}")));
      return;
    },
  };
  let _ = ready.send(Ok(()));
  let mut activations = std::pin::pin!(activations);
  let mut changes = std::pin::pin!(changes);
  // The open session and the set it binds; `active` is what presses may trigger now. While the
  // user records a new shortcut, Settings releases the keys (`release_keys`), which closes the
  // session; the set coming back binds the same shortcuts again, which the desktop does not ask
  // about. Any other pause only empties `active`.
  let mut session: Option<Session<GlobalShortcuts>> = None;
  let mut bound = Wanted::new();
  let mut active = Wanted::new();
  loop {
    tokio::select! {
      wanted = receiver.recv() => {
        let Some(mut wanted) = wanted else { break };
        // Take the newest set once the changes stop. A release is taken at once, so a set already
        // waiting here still binds after it.
        let mut open = true;
        while open {
          tokio::select! {
            newer = tokio::time::timeout(SETTLE, receiver.recv()) => match newer {
              Ok(Some(newer)) => wanted = newer,
              Ok(None) => open = false,
              Err(_) => break,
            },
            () = RELEASE.notified() => {
              close(session.take()).await;
              active.clear();
            },
          }
        }
        if !open {
          break;
        }
        if wanted.is_empty() || (session.is_some() && wanted == bound) {
          active = wanted;
          continue;
        }
        let previous = std::mem::take(&mut bound);
        close(session.take()).await;
        active.clear();
        let unconfirmed = match bind(&portal, &wanted).await {
          Ok((opened, keyless)) => {
            session = Some(opened);
            bound = wanted.clone();
            active = wanted;
            keyless
          },
          Err(Unbound::Unanswered) => wanted.keys().copied().collect(),
          Err(Unbound::Refused(error)) => {
            tracing::warn!(%error, "The desktop did not bind Flinch's shortcuts");
            // A declined change must not stop the shortcuts the desktop already has: they are
            // bound again on their own, which the desktop does not ask about.
            let kept: Wanted = wanted
              .iter()
              .filter(|(id, _)| previous.contains_key(id))
              .map(|(id, trigger)| (*id, trigger.clone()))
              .collect();
            let mut unconfirmed: BTreeSet<u32> =
              wanted.keys().filter(|id| !kept.contains_key(id)).copied().collect();
            if !kept.is_empty() {
              match bind(&portal, &kept).await {
                Ok((opened, keyless)) => {
                  session = Some(opened);
                  bound = kept.clone();
                  active = kept;
                  unconfirmed.extend(keyless);
                },
                Err(why) => {
                  if let Unbound::Refused(error) = why {
                    tracing::warn!(%error, "The desktop did not bind Flinch's other shortcuts");
                  }
                  unconfirmed = wanted.keys().copied().collect();
                },
              }
            }
            unconfirmed
          },
        };
        set_unconfirmed(unconfirmed);
      },
      Some(changed) = changes.next() => {
        // Keys the user set or cleared in the desktop's own shortcut settings.
        let mut unconfirmed = UNCONFIRMED
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner)
          .clone();
        for shortcut in changed.shortcuts() {
          if let Some(id) = hotkey_id(shortcut.id()) {
            if shortcut.trigger_description().is_empty() {
              unconfirmed.insert(id);
            } else {
              unconfirmed.remove(&id);
            }
          }
        }
        set_unconfirmed(unconfirmed);
      },
      () = RELEASE.notified() => {
        close(session.take()).await;
        active.clear();
      },
      () = CONFIGURE.notified() => {
        // The desktop asks only about shortcuts it has not seen, so one it holds without keys is
        // set in its own shortcut settings.
        match &session {
          Some(session) if portal.version() >= 2 => {
            if let Err(error) = portal
              .configure_shortcuts(session, None, ConfigureShortcutsOptions::default())
              .await
            {
              tracing::warn!(%error, "Cannot open the desktop's shortcut settings");
            }
          },
          _ => tracing::debug!("The desktop cannot show its shortcut settings to Flinch"),
        }
      },
      Some(activated) = activations.next() => {
        if let Some(id) = hotkey_id(activated.shortcut_id())
          && active.contains_key(&id)
        {
          super::super::forwarded(id);
        }
      },
    }
  }
  close(session.take()).await;
}

/// Binds `wanted` in a fresh session, with the ids the desktop left without keys.
async fn bind(
  portal: &GlobalShortcuts,
  wanted: &Wanted,
) -> Result<(Session<GlobalShortcuts>, BTreeSet<u32>), Unbound> {
  match tokio::time::timeout(BIND_TIMEOUT, bind_now(portal, wanted)).await {
    Ok(Ok(bound)) => Ok(bound),
    Ok(Err(error)) => Err(Unbound::Refused(error)),
    Err(_) => {
      tracing::warn!("The desktop did not answer the shortcut binding");
      Err(Unbound::Unanswered)
    },
  }
}

async fn bind_now(
  portal: &GlobalShortcuts,
  wanted: &Wanted,
) -> ashpd::Result<(Session<GlobalShortcuts>, BTreeSet<u32>)> {
  let session = portal.create_session(Default::default()).await?;
  let labels = LABELS
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .clone();
  let shortcuts: Vec<_> = wanted
    .iter()
    .map(|(id, trigger)| {
      let label = labels.get(id).map_or("Flinch", String::as_str);
      NewShortcut::new(format!("{ID_PREFIX}{id}"), label).preferred_trigger(trigger.as_str())
    })
    .collect();
  let bound = portal
    .bind_shortcuts(&session, &shortcuts, None, Default::default())
    .await
    .and_then(|request| request.response());
  match bound {
    Ok(bound) => {
      tracing::info!(
        wanted = shortcuts.len(),
        bound = bound.shortcuts().len(),
        "Shortcuts bound through the GlobalShortcuts portal"
      );
      // KDE keeps a shortcut keyless when its confirmation dialog is cancelled, and does not ask
      // again: the keys are then set in the desktop's own shortcut settings.
      let keyless: Vec<_> = bound
        .shortcuts()
        .iter()
        .filter(|shortcut| shortcut.trigger_description().is_empty())
        .collect();
      if !keyless.is_empty() {
        tracing::warn!(
          keyless = ?keyless.iter().map(|shortcut| shortcut.description()).collect::<Vec<_>>(),
          "The desktop bound these shortcuts without keys; set them in its shortcut settings"
        );
        if !KEYLESS_SHOWN.swap(true, std::sync::atomic::Ordering::Relaxed) {
          let language = LANGUAGE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
          let (title, body) = crate::i18n::hotkeys_without_keys(&language);
          if let Err(error) = crate::overlay::notification::show_desktop_text(title, body).await {
            tracing::warn!(%error, "Cannot tell the user about shortcuts without keys");
          }
        }
      }
      let keyless = keyless
        .iter()
        .filter_map(|shortcut| hotkey_id(shortcut.id()))
        .collect();
      Ok((session, keyless))
    },
    Err(error) => {
      close(Some(session)).await;
      Err(error)
    },
  }
}

async fn close(session: Option<Session<GlobalShortcuts>>) {
  if let Some(session) = session
    && let Err(error) = session.close().await
  {
    tracing::warn!(%error, "Cannot close the GlobalShortcuts session");
  }
}

fn hotkey_id(shortcut: &str) -> Option<u32> {
  shortcut.strip_prefix(ID_PREFIX)?.parse().ok()
}

/// The portal's trigger for a Flinch shortcut, in the XDG shortcuts format: `CTRL+SHIFT+a`.
fn trigger(hotkey: &HotKey) -> Result<String, String> {
  let key = super::key_name(hotkey.key)
    .ok_or_else(|| format!("{:?} has no portal key name", hotkey.key))?;
  let mut text = String::new();
  for (modifier, name) in [
    (Modifiers::CONTROL, "CTRL+"),
    (Modifiers::SHIFT, "SHIFT+"),
    (Modifiers::ALT, "ALT+"),
    // `HotKey::new` folds the legacy Super flag into Meta.
    (Modifiers::META, "LOGO+"),
  ] {
    if hotkey.mods.contains(modifier) {
      text.push_str(name);
    }
  }
  text.push_str(&key);
  Ok(text)
}

#[cfg(test)]
mod tests {
  use super::*;
  use global_hotkey::hotkey::Code;

  #[test]
  fn flinch_shortcuts_become_portal_triggers() {
    let hotkey = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyA);
    assert_eq!(trigger(&hotkey).as_deref(), Ok("CTRL+SHIFT+a"));
    let hotkey = HotKey::new(Some(Modifiers::META | Modifiers::ALT), Code::PrintScreen);
    assert_eq!(trigger(&hotkey).as_deref(), Ok("ALT+LOGO+Print"));
  }

  #[test]
  fn only_flinch_ids_are_read_back() {
    assert_eq!(hotkey_id("flinch-42"), Some(42));
    assert_eq!(hotkey_id("flinch-x"), None);
    assert_eq!(hotkey_id("other-42"), None);
  }
}
