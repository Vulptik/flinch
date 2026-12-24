//! Recognizes names a filename template produced, so History can find captures saved before it kept
//! them and leave every other file in the folder alone.

use super::{APP_SEPARATORS, template_segments};
use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use std::collections::BTreeMap;

const TYPES: [&str; 3] = ["screenshot", "recording", "gif"];
/// `render_template` cuts app names to this many characters.
const APP_CHARACTERS: usize = 50;

/// What a capture's name says about it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Named {
  pub capture_type: Option<&'static str>,
  /// Unix seconds, when the name holds a full date and time.
  pub taken: Option<i64>,
}

enum Part {
  Text(String),
  Token(String),
}

/// A template turned around: it reads names instead of writing them.
pub struct Pattern {
  /// The parts with an app name, and without one.
  variants: Vec<Vec<Part>>,
}

#[derive(Clone, Copy, Default)]
struct Reading {
  capture_type: Option<&'static str>,
  date: Option<NaiveDate>,
  time: Option<NaiveTime>,
  stamp: Option<i64>,
}

impl Pattern {
  /// None for a template whose names could be anyone's: Flinch's hold a date, and a time or the
  /// type of capture.
  pub fn new(template: &str) -> Option<Self> {
    let has = |token: &str| {
      template_segments(template).any(|(segment, is_token)| is_token && segment == token)
    };
    let stamped = has("%DATETIME%") || has("%TIMESTAMP%");
    let dated = has("%DATE%") || (has("%YEAR%") && has("%MONTH%") && has("%DAY%"));
    let timed = has("%TIME%") || (has("%HOUR%") && has("%MINUTE%"));
    if !stamped && !(dated && (timed || has("%TYPE%"))) {
      return None;
    }
    let mut variants = vec![parts(template, true)];
    if has("%APP%") {
      variants.push(parts(template, false));
    }
    Some(Self { variants })
  }

  /// What `stem` (a file name without its extension) says, or None when the template could not
  /// have written it. " (1)", added to a name already taken, is allowed.
  pub fn read(&self, stem: &str) -> Option<Named> {
    let unnumbered = stem.strip_suffix(')').and_then(|name| {
      let (name, number) = name.rsplit_once(" (")?;
      (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(name)
    });
    [Some(stem), unnumbered]
      .into_iter()
      .flatten()
      .flat_map(|name| self.variants.iter().map(move |parts| read(parts, name)))
      .flatten()
      .next()
  }
}

/// The template's parts; without an app, `%APP%` leaves with one neighboring separator, as
/// `render_template` does it.
fn parts(template: &str, with_app: bool) -> Vec<Part> {
  let mut parts: Vec<Part> = Vec::new();
  let mut skip_separator = false;
  for (segment, is_token) in template_segments(template) {
    let segment = if std::mem::take(&mut skip_separator) {
      segment.strip_prefix(APP_SEPARATORS).unwrap_or(segment)
    } else {
      segment
    };
    if !is_token {
      parts.push(Part::Text(segment.to_owned()));
    } else if segment == "%APP%" && !with_app {
      match parts.last_mut() {
        Some(Part::Text(text)) if text.ends_with(APP_SEPARATORS) => {
          text.pop();
        },
        _ => skip_separator = true,
      }
    } else {
      parts.push(Part::Token(segment.to_owned()));
    }
  }
  if let Some(Part::Text(text)) = parts.last_mut() {
    text.truncate(text.trim_end_matches(' ').len());
  }
  parts
}

/// Follows every way the parts can cover the name at once, one part at a time, so a template with
/// many app names costs no more than its length times the name's.
fn read(parts: &[Part], name: &str) -> Option<Named> {
  let mut ends = BTreeMap::from([(0usize, Reading::default())]);
  for part in parts {
    let mut next = BTreeMap::new();
    for (start, reading) in ends {
      let rest = &name[start..];
      match part {
        Part::Text(text) => {
          if rest.starts_with(text.as_str()) {
            next.entry(start + text.len()).or_insert(reading);
          }
        },
        Part::Token(token) => token_ends(token, rest, reading, |length, reading| {
          next.entry(start + length).or_insert(reading);
        }),
      }
    }
    ends = next;
  }
  let reading = ends.get(&name.len())?;
  let taken = reading.stamp.or_else(|| {
    let local = reading.date?.and_time(reading.time?);
    Some(Local.from_local_datetime(&local).earliest()?.timestamp())
  });
  Some(Named {
    capture_type: reading.capture_type,
    taken,
  })
}

/// Reports each length of `rest` the token could have written.
fn token_ends(token: &str, rest: &str, reading: Reading, mut end: impl FnMut(usize, Reading)) {
  let digits = |length: usize| {
    rest
      .get(..length)
      .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
  };
  match token {
    "%APP%" => {
      for (index, character) in rest.char_indices().take(APP_CHARACTERS) {
        end(index + character.len_utf8(), reading);
      }
    },
    "%TYPE%" => {
      for capture_type in TYPES {
        if rest.starts_with(capture_type) {
          end(
            capture_type.len(),
            Reading {
              capture_type: Some(capture_type),
              ..reading
            },
          );
        }
      }
    },
    "%DATETIME%" => {
      let Some(at) = rest
        .get(..19)
        .and_then(|text| NaiveDateTime::parse_from_str(text, "%Y-%m-%d_%H-%M-%S").ok())
      else {
        return;
      };
      let reading = Reading {
        date: Some(at.date()),
        time: Some(at.time()),
        ..reading
      };
      // Older versions wrote no milliseconds.
      end(19, reading);
      if rest.get(19..23).is_some_and(|text| {
        text.starts_with('-') && text[1..].bytes().all(|byte| byte.is_ascii_digit())
      }) {
        end(23, reading);
      }
    },
    "%DATE%" => {
      if let Some(date) = rest
        .get(..10)
        .and_then(|text| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
      {
        end(
          10,
          Reading {
            date: Some(date),
            ..reading
          },
        );
      }
    },
    "%TIME%" => {
      if let Some(time) = rest
        .get(..8)
        .and_then(|text| NaiveTime::parse_from_str(text, "%H-%M-%S").ok())
      {
        end(
          8,
          Reading {
            time: Some(time),
            ..reading
          },
        );
      }
    },
    "%TIMESTAMP%" => {
      if let Some(stamp) = digits(10).and_then(|text| text.parse().ok()) {
        end(
          10,
          Reading {
            stamp: Some(stamp),
            ..reading
          },
        );
      }
    },
    "%YEAR%" if digits(4).is_some() => end(4, reading),
    "%MONTH%" | "%DAY%" | "%HOUR%" | "%MINUTE%" | "%SECOND%" if digits(2).is_some() => {
      end(2, reading);
    },
    _ => {},
  }
}

#[cfg(test)]
mod tests {
  use super::super::{DEFAULT_TEMPLATE, FilenameContext, render_template};
  use super::*;

  #[test]
  fn every_name_a_template_writes_is_read_back() {
    let now = Local::now();
    for template in [
      DEFAULT_TEMPLATE,
      "%APP%_%TYPE%_%DATETIME%",
      "%DATE% %TIME% %APP%",
      "%APP%%DATETIME%%APP%",
      "Shot %TIMESTAMP%",
      "%YEAR%%MONTH%%DAY%-%HOUR%%MINUTE%%SECOND% ",
      "%DATE%_%TYPE% 100%",
    ] {
      let pattern = Pattern::new(template).expect(template);
      for app_name in [None, Some("chrome"), Some("日本語_my app"), Some("a (2)")] {
        for capture_type in TYPES {
          let name = render_template(
            template,
            &FilenameContext {
              capture_type,
              app_name,
              now,
            },
          );
          for name in [name.clone(), format!("{name} (12)")] {
            let named = pattern
              .read(&name)
              .unwrap_or_else(|| panic!("{template} did not read {name}"));
            if template.contains("%TYPE%") {
              assert_eq!(named.capture_type, Some(capture_type), "{name}");
            }
            if template.contains("%DATETIME%") || template.contains("%TIMESTAMP%") {
              // The hour a clock goes back happens twice; the first is as good.
              let off = named.taken.expect("a time") - now.timestamp();
              assert!(off == 0 || off == -3600, "{name}: {off}");
            }
          }
        }
      }
    }
  }

  #[test]
  fn other_files_are_left_alone() {
    let pattern = Pattern::new(DEFAULT_TEMPLATE).unwrap();
    for name in [
      "holiday",
      "",
      "2026-12-04",
      "2026-13-04_10-00-00-000_chrome_screenshot",
      "2026-12-04_10-00-00-000_chrome",
      "2026-12-04_10-00-00-000_chrome_screenshot-edited",
      "x2026-12-04_10-00-00-000_chrome_screenshot",
      "2026-12-04_10-00-00-000_chrome_screenshot ()",
      "日本語日本語日本語日本語",
    ] {
      assert_eq!(pattern.read(name), None, "{name}");
    }
    let old = pattern
      .read("2026-11-08_14-32-05_Discord_screenshot")
      .unwrap();
    assert!(old.taken.is_some(), "names without milliseconds count too");
  }

  #[test]
  fn templates_anyone_could_have_written_match_nothing() {
    for template in ["%APP%_%TYPE%", "fixed", "%DATE%", "%TIME%", "%APP%"] {
      assert!(Pattern::new(template).is_none(), "{template}");
    }
  }

  #[test]
  fn many_app_names_stay_quick() {
    let pattern = Pattern::new(&format!("{}%DATETIME%", "%APP%".repeat(17))).unwrap();
    let started = std::time::Instant::now();
    assert_eq!(pattern.read(&"a".repeat(200)), None);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
  }
}
