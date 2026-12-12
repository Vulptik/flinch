//! Store packages use a package-owned task, never a versioned WindowsApps Run path.

#[cfg(feature = "msix")]
pub const TASK_ID: &str = "FlinchStartup";

#[cfg(feature = "msix")]
async fn task() -> anyhow::Result<windows::ApplicationModel::StartupTask> {
  use std::future::IntoFuture;
  let operation = windows::ApplicationModel::StartupTask::GetAsync(&TASK_ID.into())?;
  match tokio::time::timeout(
    std::time::Duration::from_secs(10),
    operation.clone().into_future(),
  )
  .await
  {
    Ok(result) => Ok(result?),
    Err(error) => {
      if let Err(cancel_error) = operation.Cancel() {
        tracing::warn!(%cancel_error, "Failed to cancel startup task lookup");
      }
      Err(error.into())
    },
  }
}

#[cfg(feature = "msix")]
fn enabled(state: windows::ApplicationModel::StartupTaskState) -> bool {
  use windows::ApplicationModel::StartupTaskState as State;
  matches!(state, State::Enabled | State::EnabledByPolicy)
}

#[cfg(feature = "msix")]
pub async fn is_enabled() -> anyhow::Result<bool> {
  Ok(enabled(task().await?.State()?))
}

pub async fn set_enabled(app: &crate::app::context::AppHandle, enable: bool) -> anyhow::Result<()> {
  #[cfg(not(feature = "msix"))]
  {
    let blocked = crate::i18n::autostart_blocked(&crate::i18n::get_lang(app));
    #[cfg(target_os = "linux")]
    if crate::app::desktop_entry::sandboxed() {
      return request_background(enable, blocked).await;
    }
    tokio::task::spawn_blocking(move || set_unpacked_startup(enable, blocked)).await??;
    Ok(())
  }
  #[cfg(feature = "msix")]
  {
    use std::future::IntoFuture;
    let task = task().await?;
    if enable && !enabled(task.State()?) {
      let operation = task.RequestEnableAsync()?;
      match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        operation.clone().into_future(),
      )
      .await
      {
        Ok(result) => {
          result?;
        },
        Err(error) => {
          if let Err(cancel_error) = operation.Cancel() {
            tracing::warn!(%cancel_error, "Failed to cancel startup enable request");
          }
          return Err(error.into());
        },
      }
    } else if !enable {
      task.Disable()?;
    }
    if enabled(task.State()?) != enable {
      anyhow::bail!(crate::i18n::autostart_blocked(&crate::i18n::get_lang(app)));
    }
    Ok(())
  }
}

#[cfg(all(windows, not(feature = "msix")))]
fn set_unpacked_startup(enable: bool, blocked: &str) -> anyhow::Result<()> {
  use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE},
  };
  const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
  const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
  // Preserve the registry value used by the former host plugin on upgrades.
  const NAME: &str = "flinch";
  let user = RegKey::predef(HKEY_CURRENT_USER);
  if enable {
    // Settings > Apps > Startup lists only entries that are in Run, so its switch can undo a
    // block only while Flinch's entry is there. Without one, the approval value is a leftover
    // that nothing would show the user: it goes, and the entry below is enabled.
    let registered = match user.open_subkey_with_flags(RUN, KEY_READ) {
      Ok(key) => match key.get_raw_value(NAME) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
      },
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
      Err(error) => return Err(error.into()),
    };
    match user.open_subkey_with_flags(APPROVED, KEY_READ | KEY_SET_VALUE) {
      Ok(key) => match key.get_raw_value(NAME) {
        Ok(value) => match approval(&value.bytes, registered) {
          Approval::Allowed => {},
          Approval::Blocked => anyhow::bail!("{blocked}"),
          Approval::Incomplete => anyhow::bail!("Windows startup approval data is incomplete"),
          Approval::Leftover => match key.delete_value(NAME) {
            Ok(()) => tracing::info!("Cleared a leftover Windows startup block"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
          },
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
        Err(error) => return Err(error.into()),
      },
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
      Err(error) => return Err(error.into()),
    }
    let executable = std::env::current_exe()?;
    let command = startup_command(&executable)?;
    let (key, _) = user.create_subkey(RUN)?;
    key.set_value(NAME, &command)?;
    anyhow::ensure!(
      key.get_value::<String, _>(NAME)? == command,
      "Windows did not retain the startup registration"
    );
  } else {
    match user.open_subkey_with_flags(RUN, KEY_SET_VALUE) {
      Ok(key) => match key.delete_value(NAME) {
        Ok(()) => {},
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
        Err(error) => return Err(error.into()),
      },
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
      Err(error) => return Err(error.into()),
    }
  }
  Ok(())
}

/// Inside Flatpak the app cannot write the host's autostart folder: the Background portal
/// writes the entry, which runs the sandboxed app with `--background`. The desktop may ask the
/// user first, so the wait is bounded generously.
#[cfg(target_os = "linux")]
async fn request_background(enable: bool, blocked: &str) -> anyhow::Result<()> {
  use ashpd::desktop::background::Background;
  let request = Background::request()
    .auto_start(enable)
    .command(["flinch", crate::app::instance::BACKGROUND_SWITCH])
    .dbus_activatable(false);
  let answer = tokio::time::timeout(std::time::Duration::from_secs(60), async {
    request.send().await?.response()
  })
  .await
  .map_err(|_| anyhow::anyhow!("The Background portal did not answer"))?;
  match answer {
    Ok(background) if background.auto_start() == enable => Ok(()),
    Ok(_) | Err(ashpd::Error::Response(_)) => Err(anyhow::anyhow!("{blocked}")),
    Err(error) => Err(error.into()),
  }
}

/// Linux: an XDG autostart entry in the user's config directory. Removing a missing entry is
/// already the requested state.
#[cfg(target_os = "linux")]
fn set_unpacked_startup(enable: bool, _blocked: &str) -> anyhow::Result<()> {
  use anyhow::Context;
  let directory = dirs::config_dir()
    .context("No user config directory for the autostart entry")?
    .join("autostart");
  let entry = directory.join("flinch.desktop");
  if !enable {
    return match std::fs::remove_file(&entry) {
      Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
        Err(error).with_context(|| format!("Remove {}", entry.display()))
      },
      _ => Ok(()),
    };
  }
  let executable = std::env::current_exe().context("Locate the Flinch executable")?;
  let exec = desktop_exec(&executable)?;
  std::fs::create_dir_all(&directory).with_context(|| format!("Create {}", directory.display()))?;
  std::fs::write(
    &entry,
    format!(
      "[Desktop Entry]\nType=Application\nName=Flinch\nExec={exec} {}\nIcon={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
      crate::app::instance::BACKGROUND_SWITCH,
      crate::app::desktop_entry::APP_ID
    ),
  )
  .with_context(|| format!("Write {}", entry.display()))
}

/// macOS: a LaunchAgent in the user's `~/Library/LaunchAgents`, which launchd runs at login.
/// Removing a missing agent is already the requested state.
#[cfg(target_os = "macos")]
fn set_unpacked_startup(enable: bool, _blocked: &str) -> anyhow::Result<()> {
  use anyhow::Context;
  const LABEL: &str = "dev.vulptik.Flinch";
  let directory = dirs::home_dir()
    .context("No home directory for the login agent")?
    .join("Library")
    .join("LaunchAgents");
  let agent = directory.join(format!("{LABEL}.plist"));
  if !enable {
    return match std::fs::remove_file(&agent) {
      Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
        Err(error).with_context(|| format!("Remove {}", agent.display()))
      },
      _ => Ok(()),
    };
  }
  let executable = std::env::current_exe().context("Locate the Flinch executable")?;
  std::fs::create_dir_all(&directory).with_context(|| format!("Create {}", directory.display()))?;
  std::fs::write(&agent, launch_agent(LABEL, &executable)?)
    .with_context(|| format!("Write {}", agent.display()))
}

/// A LaunchAgent property list that starts `executable` at login as an interactive app.
#[cfg(target_os = "macos")]
fn launch_agent(label: &str, executable: &std::path::Path) -> anyhow::Result<String> {
  let path = executable
    .to_str()
    .ok_or_else(|| anyhow::anyhow!("Startup executable path is not valid Unicode"))?;
  anyhow::ensure!(
    executable.is_absolute() && !path.contains('\0'),
    "Startup executable path is invalid"
  );
  Ok(format!(
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
     <plist version=\"1.0\">\n<dict>\n\
     \t<key>Label</key>\n\t<string>{}</string>\n\
     \t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t</array>\n\
     \t<key>RunAtLoad</key>\n\t<true/>\n\
     \t<key>ProcessType</key>\n\t<string>Interactive</string>\n\
     </dict>\n</plist>\n",
    xml_text(label),
    xml_text(path)
  ))
}

/// `text` with the characters XML reserves escaped.
#[cfg(target_os = "macos")]
fn xml_text(text: &str) -> String {
  let mut escaped = String::with_capacity(text.len());
  for character in text.chars() {
    match character {
      '&' => escaped.push_str("&amp;"),
      '<' => escaped.push_str("&lt;"),
      '>' => escaped.push_str("&gt;"),
      '"' => escaped.push_str("&quot;"),
      '\'' => escaped.push_str("&apos;"),
      other => escaped.push(other),
    }
  }
  escaped
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
  use super::*;
  #[test]
  fn launch_agent_escapes_the_path_and_rejects_bad_ones() {
    let agent = launch_agent(
      "dev.vulptik.Flinch",
      std::path::Path::new("/Applications/A & <B>/flinch"),
    )
    .expect("absolute path");
    assert!(agent.contains("<string>/Applications/A &amp; &lt;B&gt;/flinch</string>"));
    assert!(agent.contains("<key>RunAtLoad</key>\n\t<true/>"));
    assert!(
      launch_agent(
        "dev.vulptik.Flinch",
        std::path::Path::new("relative/flinch")
      )
      .is_err()
    );
  }
}

/// Quote an absolute path for a desktop entry's `Exec` key, escaping the characters the
/// Desktop Entry specification reserves inside quotes.
#[cfg(target_os = "linux")]
pub(crate) fn desktop_exec(executable: &std::path::Path) -> anyhow::Result<String> {
  let path = executable
    .to_str()
    .ok_or_else(|| anyhow::anyhow!("Startup executable path is not valid Unicode"))?;
  anyhow::ensure!(
    executable.is_absolute() && !path.contains(['\0', '\r', '\n']),
    "Startup executable path is invalid"
  );
  let mut quoted = String::with_capacity(path.len() + 2);
  quoted.push('"');
  for character in path.chars() {
    if matches!(character, '"' | '`' | '$' | '\\') {
      quoted.push('\\');
    }
    quoted.push(character);
  }
  quoted.push('"');
  Ok(quoted)
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
  use super::*;
  #[test]
  fn desktop_exec_quotes_reserved_characters_and_rejects_bad_paths() {
    assert_eq!(
      desktop_exec(std::path::Path::new("/opt/My $App/flinch")).expect("absolute path"),
      r#""/opt/My \$App/flinch""#
    );
    assert!(desktop_exec(std::path::Path::new("relative/flinch")).is_err());
    assert!(desktop_exec(std::path::Path::new("/opt/flinch\n--other")).is_err());
  }
}

/// What Windows' startup approval value means for an enable request.
#[cfg(all(windows, not(feature = "msix")))]
#[derive(Debug, PartialEq, Eq)]
enum Approval {
  Allowed,
  /// Disabled in Task Manager or Settings while the entry is listed there; only the user undoes it.
  Blocked,
  /// Disabled, or unreadable, with no entry left for Windows to list.
  Leftover,
  /// Too short to read while the entry is listed.
  Incomplete,
}

/// `bytes` is the approval value: a little-endian status (2 or 6 enabled, other values disabled)
/// and the time it changed. `registered` is whether Flinch's Run entry exists.
#[cfg(all(windows, not(feature = "msix")))]
fn approval(bytes: &[u8], registered: bool) -> Approval {
  let status = match bytes.first_chunk::<4>() {
    Some(status) => u32::from_le_bytes(*status),
    None if registered => return Approval::Incomplete,
    None => return Approval::Leftover,
  };
  match (matches!(status, 2 | 6), registered) {
    (true, _) => Approval::Allowed,
    (false, true) => Approval::Blocked,
    (false, false) => Approval::Leftover,
  }
}

#[cfg(all(windows, not(feature = "msix")))]
fn startup_command(executable: &std::path::Path) -> anyhow::Result<String> {
  let path = executable
    .to_str()
    .ok_or_else(|| anyhow::anyhow!("Startup executable path is not valid Unicode"))?;
  anyhow::ensure!(
    executable.is_absolute() && !path.contains(['"', '\0', '\r', '\n']),
    "Startup executable path is invalid"
  );
  Ok(format!("\"{path}\""))
}

#[cfg(all(test, windows, not(feature = "msix")))]
mod unpacked_tests {
  use super::*;
  #[test]
  fn startup_quotes_spaces_and_rejects_injected_arguments() {
    assert_eq!(
      startup_command(std::path::Path::new(r"C:\Program Files\Flinch\flinch.exe"))
        .expect("absolute path"),
      r#""C:\Program Files\Flinch\flinch.exe""#
    );
    for path in [
      "relative.exe",
      "C:\\flinch.exe\" --other",
      "C:\\flinch.exe\n",
    ] {
      assert!(startup_command(std::path::Path::new(path)).is_err());
    }
  }

  #[test]
  fn only_a_listed_entry_keeps_a_startup_block() {
    let enabled = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let disabled = [3, 0, 0, 0, 0x39, 0x31, 0x31, 0xa6, 0xdb, 0x6d, 0xdd, 0x01];
    assert_eq!(approval(&enabled, true), Approval::Allowed);
    assert_eq!(approval(&[6, 0, 0, 0], false), Approval::Allowed);
    assert_eq!(approval(&disabled, true), Approval::Blocked);
    assert_eq!(approval(&disabled, false), Approval::Leftover);
    assert_eq!(approval(&[3, 0], true), Approval::Incomplete);
    assert_eq!(approval(&[], false), Approval::Leftover);
  }
}

#[cfg(all(test, feature = "msix"))]
mod tests {
  use super::*;
  use windows::ApplicationModel::StartupTaskState as State;

  #[test]
  fn windows_startup_states_are_authoritative() {
    assert!(enabled(State::Enabled));
    assert!(enabled(State::EnabledByPolicy));
    for state in [
      State::Disabled,
      State::DisabledByUser,
      State::DisabledByPolicy,
      State(99),
    ] {
      assert!(!enabled(state));
    }
  }
}
