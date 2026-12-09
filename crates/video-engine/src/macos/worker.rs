//! The macOS worker process: the shared request loop serving sessions from the display the host
//! named, or from the synthetic source. It ends when its host does (`supervisor`).
use super::session::{Display, PreparedSession, Source};
use crate::{EngineError, Result};

/// Followed by the CoreGraphics display's id, then the picture's width and height.
pub const DISPLAY_ARGUMENT: &str = "--display";
/// Records the synthetic source instead of a display.
pub const SYNTHETIC_ARGUMENT: &str = "--synthetic";

/// Runs a worker with the arguments after the app's worker switch.
pub fn worker(arguments: &[String]) -> Result<()> {
  super::supervisor::follow_parent()?;
  let display = source(arguments)?;
  crate::worker::serve::<super::media::Mac, ()>(
    None,
    || Ok(()),
    move |spec, interrupts, watchdog| {
      let source = match display {
        Some(display) => Source::Stream(display),
        None => Source::Synthetic,
      };
      PreparedSession::prepare(spec, source, interrupts, watchdog)
    },
  )
}

/// The display the arguments name, or none for the synthetic source.
fn source(arguments: &[String]) -> Result<Option<Display>> {
  let number = |value: &str| {
    value
      .parse::<u32>()
      .map_err(|_| EngineError::protocol("Invalid display argument"))
  };
  match arguments {
    [flag] if flag == SYNTHETIC_ARGUMENT => Ok(None),
    [flag, id, width, height] if flag == DISPLAY_ARGUMENT => Ok(Some(Display {
      id: number(id)?,
      size: (number(width)?, number(height)?),
    })),
    _ => Err(EngineError::protocol(
      "The macOS worker needs a display or the synthetic source",
    )),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn worker_arguments_name_one_source() {
    assert!(matches!(source(&[SYNTHETIC_ARGUMENT.into()]), Ok(None)));
    assert_eq!(
      source(&[
        DISPLAY_ARGUMENT.into(),
        "1".into(),
        "2940".into(),
        "1912".into()
      ])
      .ok()
      .flatten(),
      Some(Display {
        id: 1,
        size: (2940, 1912)
      })
    );
    for arguments in [
      vec![],
      vec![DISPLAY_ARGUMENT.to_owned(), "1".to_owned()],
      vec![
        DISPLAY_ARGUMENT.to_owned(),
        "x".to_owned(),
        "1".to_owned(),
        "1".to_owned(),
      ],
      vec!["--other".to_owned()],
    ] {
      assert!(source(&arguments).is_err(), "{arguments:?}");
    }
  }
}
