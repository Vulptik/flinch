//! Support diagnostics on Linux: the distribution and kernel, and each graphics card the kernel
//! drives, as its Vulkan driver reports it or else read from files; nothing is spawned.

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

/// Each card under /sys/class/drm (connectors such as card1-HDMI-A-1 are skipped), named and
/// versioned as its Vulkan driver reports it, as DXGI does on Windows ("AMD Radeon RX 9070 XT",
/// "Mesa 26.2.8"). A card no driver reports (no Vulkan, as in many VMs) is named from files: an
/// AMD card from libdrm's product list, others shortened from the PCI id list, with the kernel
/// driver and its version if the module reports one. Display outputs are not read: HDR state has
/// no common source on Linux.
pub(super) fn graphics() -> serde_json::Value {
  let reported = driver_cards();
  let ids = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
    .iter()
    .find_map(|path| std::fs::read_to_string(path).ok())
    .unwrap_or_default();
  // Inside Flatpak, libdrm's list comes with the runtime's GL extension.
  let amdgpu_ids = [
    "/usr/share/libdrm/amdgpu.ids".to_owned(),
    format!(
      "/usr/lib/{}-linux-gnu/GL/default/share/libdrm/amdgpu.ids",
      std::env::consts::ARCH
    ),
  ]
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
    .map(|card| gpu(&card.join("device"), &ids, &amdgpu_ids, &reported))
    .collect();
  serde_json::json!({ "gpus": gpus, "outputs": [] })
}

/// A graphics card as its Vulkan driver reports it.
struct DriverCard {
  /// "0000:03:00.0", the card's PCI address, as sysfs names its device; empty when unknown.
  bus: String,
  vendor: u32,
  device: u32,
  name: String,
  driver: String,
}

/// The cards the Vulkan drivers report, software renderers left out; none without Vulkan.
fn driver_cards() -> Vec<DriverCard> {
  let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
    backends: wgpu::Backends::VULKAN,
    flags: wgpu::InstanceFlags::empty(),
    ..wgpu::InstanceDescriptor::new_without_display_handle()
  });
  // Native enumeration does its work at once; a future still pending is taken as no cards.
  let mut adapters = std::pin::pin!(instance.enumerate_adapters(wgpu::Backends::VULKAN));
  let std::task::Poll::Ready(adapters) = adapters
    .as_mut()
    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
  else {
    tracing::debug!("Vulkan adapters were not listed at once; naming cards from files");
    return Vec::new();
  };
  adapters
    .iter()
    .map(wgpu::Adapter::get_info)
    .filter(|info| info.device_type != wgpu::DeviceType::Cpu)
    .map(|info| DriverCard {
      bus: info.device_pci_bus_id.to_ascii_lowercase(),
      vendor: info.vendor,
      device: info.device,
      name: product_name(&info.name).to_owned(),
      driver: driver_version(&info.driver, &info.driver_info),
    })
    .collect()
}

/// The product name without the chip Mesa adds: "AMD Radeon RX 9070 XT (RADV GFX1201)" and
/// "Intel(R) UHD Graphics 770 (ADL-S GT1)" lose their last parenthesis, as Windows names them.
fn product_name(name: &str) -> &str {
  name
    .trim()
    .rsplit_once(" (")
    .filter(|(head, chip)| chip.ends_with(')') && !head.is_empty())
    .map_or(name.trim(), |(head, _)| head.trim_end())
}

/// "Mesa 26.2.8" for Mesa drivers, whose version names the stack; "NVIDIA 580.95.05" when the
/// version is a bare number; the driver's name alone without a version.
fn driver_version(driver: &str, info: &str) -> String {
  let (driver, info) = (driver.trim(), info.trim());
  match info.chars().next() {
    None => driver.to_owned(),
    Some(first) if first.is_alphabetic() || driver.is_empty() => info.to_owned(),
    Some(_) => format!("{driver} {info}"),
  }
}

fn gpu(device: &Path, ids: &str, amdgpu_ids: &str, reported: &[DriverCard]) -> serde_json::Value {
  // The kernel writes ids as "0x1002", and short ones unpadded ("0x6").
  let read = |file: &str| {
    std::fs::read_to_string(device.join(file))
      .ok()
      .and_then(|value| u32::from_str_radix(value.trim().trim_start_matches("0x"), 16).ok())
  };
  // The card's PCI address is the name its device link resolves to; without one, the first card
  // of the same model stands in.
  let bus = std::fs::canonicalize(device).ok().and_then(|path| {
    path
      .file_name()
      .map(|name| name.to_string_lossy().to_ascii_lowercase())
  });
  let (vendor, model) = (read("vendor"), read("device"));
  if let Some(card) = reported
    .iter()
    .find(|card| !card.bus.is_empty() && bus.as_deref() == Some(card.bus.as_str()))
    .or_else(|| {
      reported
        .iter()
        .find(|card| Some(card.vendor) == vendor && Some(card.device) == model)
    })
  {
    return serde_json::json!({ "name": card.name, "driver": card.driver });
  }
  let name = match (vendor, model) {
    (Some(vendor), Some(model)) => {
      // pci.ids pads ids to four digits, libdrm's list revisions to two.
      let (vendor, model) = (format!("{vendor:04x}"), format!("{model:04x}"));
      read("revision")
        .filter(|_| vendor == AMD)
        .and_then(|revision| amdgpu_name(amdgpu_ids, &model, &format!("{revision:02x}")))
        .or_else(|| pci_name(ids, &vendor, &model))
        .unwrap_or_else(|| format!("{vendor}:{model}"))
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

/// AMD's PCI vendor id.
const AMD: &str = "1002";

/// The product name in libdrm's `amdgpu.ids`: "7550,\tC0,\tAMD Radeon RX 9070 XT" lines, one per
/// device and revision.
fn amdgpu_name(ids: &str, model: &str, revision: &str) -> Option<String> {
  ids.lines().find_map(|line| {
    let mut fields = line.splitn(3, ',').map(str::trim);
    let (device, rev, name) = (fields.next()?, fields.next()?, fields.next()?);
    (device.eq_ignore_ascii_case(model) && rev.eq_ignore_ascii_case(revision) && !name.is_empty())
      .then(|| name.to_owned())
  })
}

/// The last `[...]` of a pci.ids name: the product name in "Navi 48 [Radeon RX 9070]", the short
/// vendor in "Advanced Micro Devices, Inc. [AMD/ATI]".
fn bracketed(name: &str) -> Option<&str> {
  let start = name.rfind('[')?;
  let end = start + name[start..].find(']')?;
  let inner = name[start + 1..end].trim();
  (!inner.is_empty()).then_some(inner)
}

/// "AMD" for "Advanced Micro Devices, Inc. [AMD/ATI]", "NVIDIA" for "NVIDIA Corporation".
fn short_vendor(name: &str) -> &str {
  if let Some(tag) = bracketed(name) {
    return tag.split('/').next().unwrap_or(tag).trim();
  }
  [" Corporation", ", Inc.", " Inc.", " Co., Ltd.", " Ltd."]
    .iter()
    .find_map(|suffix| name.strip_suffix(suffix))
    .unwrap_or(name)
}

/// "Vendor Device" from the pci.ids format, shortened as Windows names cards ("AMD Radeon RX
/// 6800/6800 XT / 6900 XT"): a vendor line "1002  Advanced Micro Devices, Inc. [AMD/ATI]", then
/// its devices indented by one tab ("\t73bf  Navi 21 [Radeon RX 6800]"); subsystems use two tabs
/// and are skipped.
fn pci_name(ids: &str, vendor: &str, model: &str) -> Option<String> {
  let starts_entry = |line: &str, id: &str| {
    line
      .strip_prefix(id)
      .is_some_and(|rest| rest.starts_with(char::is_whitespace))
  };
  let mut lines = ids.lines().skip_while(|line| !starts_entry(line, vendor));
  let vendor_name = short_vendor(lines.next()?.get(vendor.len()..)?.trim()).to_owned();
  let device_name = lines
    .take_while(|line| line.starts_with('\t') || line.starts_with('#') || line.is_empty())
    .find_map(|line| {
      let line = line.strip_prefix('\t')?;
      starts_entry(line, model).then(|| {
        let device = line[model.len()..].trim();
        bracketed(device).unwrap_or(device).to_owned()
      })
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
      Some("AMD Radeon RX 6800/6800 XT / 6900 XT")
    );
    assert_eq!(pci_name(ids, "1002", "0e3a").as_deref(), Some("AMD"));
    assert_eq!(
      pci_name(ids, "10de", "2684").as_deref(),
      Some("NVIDIA GeForce RTX 4090")
    );
    assert_eq!(pci_name(ids, "8086", "1234"), None);
    assert_eq!(short_vendor("Intel Corporation"), "Intel");
    assert_eq!(short_vendor("Red Hat, Inc."), "Red Hat");
    assert_eq!(
      short_vendor("Matrox Electronics Systems Ltd."),
      "Matrox Electronics Systems"
    );
    assert_eq!(bracketed("Raphael"), None);
  }

  #[test]
  fn driver_names_and_versions_read_as_windows_shows_them() {
    assert_eq!(
      product_name("AMD Radeon RX 9070 XT (RADV GFX1201)"),
      "AMD Radeon RX 9070 XT"
    );
    assert_eq!(
      product_name("Intel(R) UHD Graphics 770 (ADL-S GT1)"),
      "Intel(R) UHD Graphics 770"
    );
    assert_eq!(
      product_name("NVIDIA GeForce RTX 4090"),
      "NVIDIA GeForce RTX 4090"
    );
    assert_eq!(
      product_name("Intel(R) Arc(tm) A770"),
      "Intel(R) Arc(tm) A770"
    );
    assert_eq!(product_name("(RADV GFX1201)"), "(RADV GFX1201)");
    assert_eq!(driver_version("radv", "Mesa 26.2.8"), "Mesa 26.2.8");
    assert_eq!(driver_version("NVIDIA", "580.95.05"), "NVIDIA 580.95.05");
    assert_eq!(driver_version("radv", ""), "radv");
    assert_eq!(driver_version("", "580.95.05"), "580.95.05");
  }

  #[test]
  fn amd_cards_take_libdrm_product_names_by_revision() {
    let ids = "# List of AMDGPU IDs\n#\n\n1.0.0\n7550,\tC0,\tAMD Radeon RX 9070 XT\n7550,\tC2,\tAMD Radeon RX 9070 GRE\n7550,\tC3,\tAMD Radeon RX 9070\n";
    assert_eq!(
      amdgpu_name(ids, "7550", "c0").as_deref(),
      Some("AMD Radeon RX 9070 XT")
    );
    assert_eq!(
      amdgpu_name(ids, "7550", "c3").as_deref(),
      Some("AMD Radeon RX 9070")
    );
    assert_eq!(amdgpu_name(ids, "7550", "c1"), None);
    assert_eq!(amdgpu_name(ids, "73bf", "c0"), None);
    assert_eq!(amdgpu_name("", "7550", "c0"), None);
  }
}
