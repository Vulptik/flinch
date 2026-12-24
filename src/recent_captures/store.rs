//! The file behind History: one JSON line per capture, oldest first. Saving a capture only adds a
//! line, however long the list is, and a damaged line costs that line alone. Removing captures
//! rewrites the file in one step.

use super::RecentCapture;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(super) const FILE: &str = "history.jsonl";
/// The list before 1.3: one JSON array of at most 100 captures, newest first.
const OLD_FILE: &str = "recent-captures.json";
/// How much of the file's end `newest` reads: hundreds of captures.
const TAIL: u64 = 64 * 1024;

/// A line that is not a capture: the offer to add older captures was answered.
#[derive(Debug, Serialize, Deserialize)]
struct Answer {
  older_captures_answered: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Library {
  /// Newest first, each file once.
  pub captures: Vec<RecentCapture>,
  /// Whether the offer to add older captures was answered.
  pub answered: bool,
}

/// Moves a list from before 1.3 into the new file. On failure the old one stays, and nothing may
/// be added yet: a new file would hide it for good.
pub(super) fn migrate(store: &Path) -> Result<()> {
  if store.try_exists().context("Cannot look for the history")? {
    return Ok(());
  }
  let old = store.with_file_name(OLD_FILE);
  let bytes = match std::fs::read(&old) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(error).context("Cannot read the earlier recent captures"),
  };
  let entries: Vec<serde_json::Value> = match serde_json::from_slice(&bytes) {
    Ok(entries) => entries,
    Err(error) => {
      tracing::warn!(%error, "Earlier recent captures are unreadable; starting a new history");
      return Ok(());
    },
  };
  let mut lines = Vec::new();
  for entry in entries.into_iter().rev() {
    match serde_json::from_value::<RecentCapture>(entry) {
      Ok(entry) => push(&mut lines, &entry)?,
      Err(error) => tracing::warn!(%error, "Skipped a damaged earlier capture"),
    }
  }
  replace(store, &lines)?;
  if let Err(error) = std::fs::remove_file(&old) {
    tracing::warn!(%error, "Cannot remove the earlier recent captures list");
  }
  Ok(())
}

/// Everything kept. A missing file is an empty history.
pub(super) fn load(store: &Path) -> Result<Library> {
  let bytes = read(store)?;
  let mut library = Library::default();
  let mut seen = HashSet::new();
  let mut damaged = 0usize;
  for line in lines(&bytes).rev() {
    if let Ok(capture) = serde_json::from_slice::<RecentCapture>(line) {
      if seen.insert(capture.path.clone()) {
        library.captures.push(capture);
      }
    } else if let Ok(answer) = serde_json::from_slice::<Answer>(line) {
      library.answered |= answer.older_captures_answered;
    } else {
      damaged += 1;
    }
  }
  if damaged > 0 {
    tracing::warn!(damaged, "Skipped damaged lines in the history");
  }
  // Stable: captures of the same second stay in the order they were saved.
  library
    .captures
    .sort_by_key(|capture| std::cmp::Reverse(capture.saved_at));
  Ok(library)
}

/// The captures saved last, newest first, from the end of the file only.
pub(super) fn newest(store: &Path, count: usize) -> Result<Vec<RecentCapture>> {
  let mut file = match std::fs::File::open(store) {
    Ok(file) => file,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).context("Cannot open the history"),
  };
  let length = file.metadata().context("Cannot measure the history")?.len();
  let start = length.saturating_sub(TAIL);
  file
    .seek(SeekFrom::Start(start))
    .context("Cannot read the end of the history")?;
  let mut bytes = Vec::new();
  file
    .take(TAIL)
    .read_to_end(&mut bytes)
    .context("Cannot read the end of the history")?;
  let mut seen = HashSet::new();
  // A line cut in half by the start reads as damaged and is passed over.
  Ok(
    lines(&bytes)
      .rev()
      .filter_map(|line| serde_json::from_slice::<RecentCapture>(line).ok())
      .filter(|capture| seen.insert(capture.path.clone()))
      .take(count)
      .collect(),
  )
}

/// Adds a capture just saved.
pub(super) fn add(store: &Path, capture: &RecentCapture) -> Result<()> {
  append(store, capture)
}

/// Remembers that the offer to add older captures was answered.
pub(super) fn answer(store: &Path) -> Result<()> {
  append(
    store,
    &Answer {
      older_captures_answered: true,
    },
  )
}

/// Adds captures found in the save folders, each at its place in time.
pub(super) fn merge(store: &Path, found: Vec<RecentCapture>) -> Result<()> {
  let Library {
    mut captures,
    answered: _,
  } = load(store)?;
  let known: HashSet<_> = captures
    .iter()
    .map(|capture| identity(&capture.path))
    .collect();
  captures.extend(
    found
      .into_iter()
      .filter(|capture| !known.contains(&identity(&capture.path))),
  );
  captures.sort_by_key(|capture| std::cmp::Reverse(capture.saved_at));
  let mut kept = Vec::new();
  // Lines this version cannot read stay, ahead of the captures.
  for line in lines(&read(store)?) {
    if serde_json::from_slice::<RecentCapture>(line).is_err() {
      kept.extend_from_slice(line);
      kept.push(b'\n');
    }
  }
  for capture in captures.iter().rev() {
    push(&mut kept, capture)?;
  }
  replace(store, &kept)
}

/// Takes captures off the list and returns the entries that left.
pub(super) fn remove(store: &Path, gone: &HashSet<PathBuf>) -> Result<Vec<RecentCapture>> {
  let bytes = read(store)?;
  let mut kept = Vec::with_capacity(bytes.len());
  let mut removed = Vec::new();
  for line in lines(&bytes) {
    match serde_json::from_slice::<RecentCapture>(line) {
      Ok(capture) if gone.contains(&capture.path) => removed.push(capture),
      _ => {
        kept.extend_from_slice(line);
        kept.push(b'\n');
      },
    }
  }
  if !removed.is_empty() {
    replace(store, &kept)?;
  }
  Ok(removed)
}

/// A path as the file system compares it: Windows ignores case.
pub(super) fn identity(path: &Path) -> PathBuf {
  if cfg!(windows) {
    PathBuf::from(path.to_string_lossy().to_lowercase())
  } else {
    path.to_path_buf()
  }
}

fn lines(bytes: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
  bytes
    .split(|byte| *byte == b'\n')
    .map(<[u8]>::trim_ascii)
    .filter(|line| !line.is_empty())
}

fn read(store: &Path) -> Result<Vec<u8>> {
  match std::fs::read(store) {
    Ok(bytes) => Ok(bytes),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error).context("Cannot read the history"),
  }
}

fn push(lines: &mut Vec<u8>, entry: &impl Serialize) -> Result<()> {
  serde_json::to_writer(&mut *lines, entry).context("Cannot write a history line")?;
  lines.push(b'\n');
  Ok(())
}

fn append(store: &Path, entry: &impl Serialize) -> Result<()> {
  let directory = store.parent().context("The history has no folder")?;
  std::fs::create_dir_all(directory).context("Failed to create settings folder")?;
  let mut file = std::fs::OpenOptions::new()
    .read(true)
    .append(true)
    .create(true)
    .open(store)
    .context("Cannot open the history")?;
  let mut line = Vec::new();
  // A line cut short by a crash or a full disk must not swallow this one.
  if file.metadata().context("Cannot measure the history")?.len() > 0 {
    let mut last = [0u8];
    file
      .seek(SeekFrom::End(-1))
      .and_then(|_| file.read_exact(&mut last))
      .context("Cannot read the end of the history")?;
    if last != *b"\n" {
      line.push(b'\n');
    }
  }
  push(&mut line, entry)?;
  file.write_all(&line).context("Cannot add to the history")
}

fn replace(store: &Path, lines: &[u8]) -> Result<()> {
  let directory = store.parent().context("The history has no folder")?;
  std::fs::create_dir_all(directory).context("Failed to create settings folder")?;
  let mut file =
    tempfile::NamedTempFile::new_in(directory).context("Cannot create a history file")?;
  file.write_all(lines).context("Cannot write the history")?;
  // The rename must never reach the disk before what it names.
  file
    .as_file()
    .sync_all()
    .context("Cannot finish writing the history")?;
  file.persist(store).context("Cannot replace the history")?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::super::CaptureKind;
  use super::*;

  fn entry(name: &str, saved_at: i64) -> RecentCapture {
    RecentCapture {
      path: PathBuf::from(name),
      kind: CaptureKind::Screenshot,
      saved_at,
    }
  }

  fn names(captures: &[RecentCapture]) -> Vec<String> {
    captures
      .iter()
      .map(|capture| capture.path.display().to_string())
      .collect()
  }

  #[test]
  fn every_capture_is_kept_newest_first_and_once() {
    let folder = tempfile::tempdir().unwrap();
    let store = folder.path().join(FILE);
    for index in 0..250 {
      add(&store, &entry(&format!("{index}.png"), index)).unwrap();
    }
    add(&store, &entry("4.png", 250)).unwrap();
    let captures = load(&store).unwrap().captures;
    assert_eq!(captures.len(), 250);
    assert_eq!(
      names(&captures[..3]),
      ["4.png", "249.png", "248.png"],
      "saved again, it moves to the front instead of appearing twice"
    );
    assert_eq!(names(&newest(&store, 2).unwrap()), ["4.png", "249.png"]);
  }

  #[test]
  fn the_newest_come_from_the_end_of_a_long_history() {
    let folder = tempfile::tempdir().unwrap();
    let store = folder.path().join(FILE);
    let mut lines = Vec::new();
    for index in 0..5000 {
      push(&mut lines, &entry(&format!("{index}.png"), index)).unwrap();
    }
    std::fs::write(&store, &lines).unwrap();
    assert!(lines.len() as u64 > 2 * TAIL);
    let last = newest(&store, 5).unwrap();
    assert_eq!(names(&last)[0], "4999.png");
    assert_eq!(last.len(), 5);
    assert_eq!(load(&store).unwrap().captures[..5], last[..]);
  }

  #[test]
  fn a_damaged_or_unfinished_line_costs_only_itself() {
    let folder = tempfile::tempdir().unwrap();
    let store = folder.path().join(FILE);
    assert_eq!(load(&store).unwrap(), Library::default());
    add(&store, &entry("a.png", 1)).unwrap();
    let mut bytes = std::fs::read(&store).unwrap();
    bytes.extend_from_slice(b"\0\0\xff\n{\"path\":\"cut");
    std::fs::write(&store, bytes).unwrap();
    add(&store, &entry("b.png", 2)).unwrap();
    assert_eq!(
      names(&load(&store).unwrap().captures),
      ["b.png", "a.png"],
      "the next capture starts its own line"
    );
    // Removing one keeps what this version cannot read.
    remove(&store, &HashSet::from([PathBuf::from("a.png")])).unwrap();
    assert_eq!(names(&load(&store).unwrap().captures), ["b.png"]);
    let kept = std::fs::read(&store).unwrap();
    assert!(kept.windows(5).any(|bytes| bytes == b"\"cut\n"));
  }

  #[test]
  fn an_earlier_list_moves_over_once() {
    let folder = tempfile::tempdir().unwrap();
    let store = folder.path().join(FILE);
    let old = folder.path().join(OLD_FILE);
    std::fs::write(
      &old,
      r#"[{"path":"new.gif","kind":"gif","saved_at":9},{"path":7},{"path":"old.png","kind":"screenshot","saved_at":3}]"#,
    )
    .unwrap();
    migrate(&store).unwrap();
    assert!(!old.exists());
    let captures = load(&store).unwrap().captures;
    assert_eq!(names(&captures), ["new.gif", "old.png"]);
    assert_eq!(captures[0].kind, CaptureKind::Gif);
    // The new file wins from then on.
    std::fs::write(&old, "[]").unwrap();
    migrate(&store).unwrap();
    assert_eq!(load(&store).unwrap().captures.len(), 2);
  }

  #[test]
  fn an_unreadable_earlier_list_starts_over_and_a_locked_one_waits() {
    let folder = tempfile::tempdir().unwrap();
    let store = folder.path().join(FILE);
    let old = folder.path().join(OLD_FILE);
    std::fs::write(&old, b"{not json").unwrap();
    migrate(&store).unwrap();
    assert!(old.exists(), "what cannot be read is not deleted");
    add(&store, &entry("a.png", 1)).unwrap();
    assert_eq!(load(&store).unwrap().captures.len(), 1);
    // A folder in its place fails to read as a locked file would.
    let blocked = tempfile::tempdir().unwrap();
    std::fs::create_dir(blocked.path().join(OLD_FILE)).unwrap();
    assert!(migrate(&blocked.path().join(FILE)).is_err());
  }

  #[test]
  fn found_captures_join_at_their_place_and_the_answer_is_kept() {
    let folder = tempfile::tempdir().unwrap();
    let store = folder.path().join(FILE);
    add(&store, &entry("b.png", 20)).unwrap();
    add(&store, &entry("d.png", 40)).unwrap();
    assert!(!load(&store).unwrap().answered);
    answer(&store).unwrap();
    merge(
      &store,
      vec![entry("c.png", 30), entry("a.png", 10), entry("b.png", 99)],
    )
    .unwrap();
    let library = load(&store).unwrap();
    assert!(library.answered);
    assert_eq!(
      names(&library.captures),
      ["d.png", "c.png", "b.png", "a.png"]
    );
    assert_eq!(
      names(&newest(&store, 1).unwrap()),
      ["d.png"],
      "the menu's newest stay the newest"
    );
    if cfg!(windows) {
      merge(&store, vec![entry("A.PNG", 10)]).unwrap();
      assert_eq!(load(&store).unwrap().captures.len(), 4);
    }
  }
}
