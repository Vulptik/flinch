//! Support diagnostics on macOS: the system version from `sw_vers` and the graphics processors
//! Metal reports.

pub(super) fn system() -> String {
  let version = std::process::Command::new("/usr/bin/sw_vers")
    .arg("-productVersion")
    .output();
  match version {
    Ok(output) if output.status.success() => {
      format!("macOS {}", String::from_utf8_lossy(&output.stdout).trim())
    },
    Ok(output) => {
      tracing::warn!(status = %output.status, "sw_vers reported a failure");
      "macOS".to_owned()
    },
    Err(error) => {
      tracing::warn!(%error, "Cannot run sw_vers");
      "macOS".to_owned()
    },
  }
}

/// Each graphics processor Metal reports, by name, with the newest Metal version it supports in
/// place of a driver: macOS ships its graphics drivers with the system, so Settings shows it without
/// the Driver label. Display outputs are not read, as on Linux.
pub(super) fn graphics() -> serde_json::Value {
  use objc2_metal::{MTLCopyAllDevices, MTLDevice, MTLGPUFamily};

  let gpus: Vec<_> = MTLCopyAllDevices()
    .iter()
    .map(|device| {
      let family = [(MTLGPUFamily::Metal4, 4), (MTLGPUFamily::Metal3, 3)]
        .into_iter()
        .find(|(family, _)| device.supportsFamily(*family))
        .map(|(_, version)| version);
      serde_json::json!({
        "name": device.name().to_string(),
        "driver": metal_version(family),
      })
    })
    .collect();
  serde_json::json!({ "gpus": gpus, "outputs": [] })
}

/// "Metal 4", or plain "Metal" for a processor older than the Metal 3 family.
fn metal_version(family: Option<u32>) -> String {
  match family {
    Some(version) => format!("Metal {version}"),
    None => "Metal".to_owned(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn graphics_lists_this_macs_processors_with_their_metal_version() {
    assert_eq!(metal_version(Some(4)), "Metal 4");
    assert_eq!(metal_version(None), "Metal");
    // Virtual Macs, such as CI runners, may have no Metal device; a real Mac lists one.
    let graphics = graphics();
    let gpus = graphics["gpus"].as_array().expect("gpus");
    for gpu in gpus {
      assert!(!gpu["name"].as_str().expect("name").is_empty());
      assert!(gpu["driver"].as_str().expect("driver").starts_with("Metal"));
    }
  }
}
