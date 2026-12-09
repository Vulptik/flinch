//! The microphones the settings picker offers: Windows' capture endpoints or PipeWire's inputs.
#[cfg(target_os = "linux")]
pub use crate::linux::audio::microphones;
#[cfg(target_os = "macos")]
pub use crate::macos::audio::microphones;
#[cfg(windows)]
pub use crate::windows::audio::devices::microphones;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Microphone {
  /// The endpoint id a recording opens.
  pub id: String,
  /// Its name in the system's sound settings, such as "Microphone (USB Audio)".
  pub name: String,
}

/// The default microphone first, the rest by name (then id, so equal names keep one order).
pub(crate) fn ordered(mut found: Vec<Microphone>, default: Option<&str>) -> Vec<Microphone> {
  found.sort_by(|a, b| {
    let first = |mic: &Microphone| Some(mic.id.as_str()) != default;
    (first(a), a.name.to_lowercase(), &a.id).cmp(&(first(b), b.name.to_lowercase(), &b.id))
  });
  found
}

#[cfg(test)]
mod tests {
  use super::*;

  fn mic(id: &str, name: &str) -> Microphone {
    Microphone {
      id: id.into(),
      name: name.into(),
    }
  }

  #[test]
  fn the_default_microphone_comes_first_and_the_rest_by_name() {
    let list = ordered(
      vec![
        mic("c", "Zeta"),
        mic("a", "alpha"),
        mic("d", "Headset"),
        mic("b", "Beta"),
      ],
      Some("d"),
    );
    let names: Vec<_> = list.iter().map(|mic| mic.name.as_str()).collect();
    assert_eq!(names, ["Headset", "alpha", "Beta", "Zeta"]);
    let none = ordered(vec![mic("b", "Same"), mic("a", "Same")], None);
    assert_eq!(none[0].id, "a", "equal names keep a stable order");
  }

  /// Reads this machine's microphones, so what it reaches depends on what is plugged in: kept
  /// out of quiet runs, where coverage must match on every machine.
  #[test]
  #[ignore = "Explicit read of this machine's microphone list; no audio capture"]
  #[allow(clippy::expect_used)]
  fn listing_microphones_never_fails_on_this_machine() {
    // A machine without a microphone lists none; every listed one has a name and an id.
    let list = microphones().expect("list");
    assert!(
      list
        .iter()
        .all(|mic| !mic.id.is_empty() && !mic.name.is_empty())
    );
  }
}
