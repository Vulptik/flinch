//! Support diagnostics on Linux: the distribution and kernel, and each graphics card the kernel
//! drives, read from files so nothing is spawned.

use std::path::Path;

/// "Ubuntu 26.04.1 LTS" over "Linux 7.0.0-44-generic", or whichever half could be read; two
/// lines keep the row short, as a second graphics card does.
pub(super) fn system() -> String {
  // Inside Flatpak, /etc/os-release names the runtime; the host's is mounted under /run/host.
  let name = ["/run/host/os-release", "/etc/os-release"]
    .iter()
    .find_map(|path| std::fs::read_to_string(path).ok())
    .and_then(|release| pretty_name(&release))
    .unwrap_or_else(|| "Linux".to_owned());
  match std::fs::read_to_string("/proc/sys/kernel/osrelease") {
    Ok(kernel) if !kernel.trim().is_empty() => format!("{name}\nLinux {}", kernel.trim()),
    _ => name,
  }
}

fn pretty_name(release: &str) -> Option<String> {
  release.lines().find_map(|line| {
    let value = line.strip_prefix("PRETTY_NAME=")?.trim();
    let value = value
      .strip_prefix('"')
      .and_then(|value| value.strip_suffix('"'))
      .unwrap_or(value);
    (!value.is_empty()).then(|| value.to_owned())
  })
}

/// Each card under /sys/class/drm (connectors such as card1-HDMI-A-1 are skipped), named from
/// the PCI id list when it has the ids, with its kernel driver and that driver's version if the
/// module reports one. Display outputs are not read: HDR state has no common source on Linux.
pub(super) fn graphics() -> serde_json::Value {
  let ids = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
    .iter()
    .find_map(|path| std::fs::read_to_string(path).ok())
    .unwrap_or_default();
  let mut cards: Vec<_> = std::fs::read_dir("/sys/class/drm")
    .map(|entries| {
      entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
          path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("card"))
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect()
    })
    .unwrap_or_default();
  cards.sort();
  let gpus: Vec<_> = cards
    .iter()
    .map(|card| gpu(&card.join("device"), &ids))
    .collect();
  serde_json::json!({ "gpus": gpus, "outputs": [] })
}

fn gpu(device: &Path, ids: &str) -> serde_json::Value {
  // The kernel writes ids as "0x1002", and short ones unpadded ("0x6"); pci.ids pads to four.
  let read = |file: &str| {
    std::fs::read_to_string(device.join(file))
      .ok()
      .and_then(|value| u32::from_str_radix(value.trim().trim_start_matches("0x"), 16).ok())
      .map(|id| format!("{id:04x}"))
  };
  let name = match (read("vendor"), read("device")) {
    (Some(vendor), Some(model)) => {
      pci_name(ids, &vendor, &model).unwrap_or_else(|| format!("{vendor}:{model}"))
    },
    _ => "Unknown".to_owned(),
  };
  let driver = std::fs::read_link(device.join("driver"))
    .ok()
    .and_then(|link| {
      link
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    });
  match driver {
    Some(driver) => {
      let version = std::fs::read_to_string(format!("/sys/module/{driver}/version"))
        .ok()
        .map(|version| version.trim().to_owned())
        .filter(|version| !version.is_empty());
      let driver = match version {
        Some(version) => format!("{driver} {version}"),
        None => driver,
      };
      serde_json::json!({ "name": name, "driver": driver })
    },
    None => serde_json::json!({ "name": name, "driverError": "No driver bound" }),
  }
}

/// "Vendor Device" from the pci.ids format: a vendor line "1002  AMD", then its devices
/// indented by one tab ("\t73bf  Navi 21"); subsystems use two tabs and are skipped.
fn pci_name(ids: &str, vendor: &str, model: &str) -> Option<String> {
  let starts_entry = |line: &str, id: &str| {
    line
      .strip_prefix(id)
      .is_some_and(|rest| rest.starts_with(char::is_whitespace))
  };
  let mut lines = ids.lines().skip_while(|line| !starts_entry(line, vendor));
  let vendor_name = lines.next()?.get(vendor.len()..)?.trim().to_owned();
  let device_name = lines
    .take_while(|line| line.starts_with('\t') || line.starts_with('#') || line.is_empty())
    .find_map(|line| {
      let line = line.strip_prefix('\t')?;
      starts_entry(line, model).then(|| line[model.len()..].trim().to_owned())
    });
  Some(match device_name {
    Some(device) => format!("{vendor_name} {device}"),
    None => vendor_name,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn os_release_names_and_pci_ids_resolve() {
    assert_eq!(
      pretty_name("NAME=Ubuntu\nPRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\n").as_deref(),
      Some("Ubuntu 26.04.1 LTS")
    );
    assert_eq!(pretty_name("PRETTY_NAME=Arch\n").as_deref(), Some("Arch"));
    assert_eq!(pretty_name("PRETTY_NAME=\"\"\n"), None);
    let ids = "# comment\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t73bf  Navi 21 [Radeon RX 6800/6800 XT / 6900 XT]\n\t\t1002 0e3a  Radeon RX 6900 XT\n10de  NVIDIA Corporation\n\t2684  AD102 [GeForce RTX 4090]\n";
    assert_eq!(
      pci_name(ids, "1002", "73bf").as_deref(),
      Some("Advanced Micro Devices, Inc. [AMD/ATI] Navi 21 [Radeon RX 6800/6800 XT / 6900 XT]")
    );
    assert_eq!(
      pci_name(ids, "1002", "0e3a").as_deref(),
      Some("Advanced Micro Devices, Inc. [AMD/ATI]")
    );
    assert_eq!(
      pci_name(ids, "10de", "2684").as_deref(),
      Some("NVIDIA Corporation AD102 [GeForce RTX 4090]")
    );
    assert_eq!(pci_name(ids, "8086", "1234"), None);
  }
}
