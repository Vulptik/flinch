//! The DMG window's Finder settings: a `.DS_Store` file and the alias it holds to the background
//! picture, written the way dmgbuild writes them (MIT; this is an independent Rust writer of the
//! same formats).
//!
//! A `.DS_Store` is a buddy-allocated file. Its root block lists the blocks, names the `DSDB`
//! block, and keeps the free lists; `DSDB` points to a B-tree of records, here one leaf. Each
//! record is a file name, a four-letter code, a type and a value. The layout written here is fixed:
//! the header's 32 bytes, `DSDB` at 32, the root block at 2048 and the leaf at 4096, with every
//! other region on the free lists.
use anyhow::{Context, Result, ensure};
use std::{
  os::unix::fs::MetadataExt,
  path::Path,
  time::{SystemTime, UNIX_EPOCH},
};

/// Seconds from 1904-01-01 (the classic Mac epoch) to 1970-01-01.
const MAC_EPOCH_OFFSET: u64 = 2_082_844_800;
const PAGE_SIZE: usize = 4096;
/// Block addresses: the offset with log2 of the size in the low five bits.
const ROOT: u32 = 2048 | 11;
const SUPER: u32 = 32 | 5;
const LEAF: u32 = 4096 | 12;
/// The header's opaque bytes, as Finder and dmgbuild write them.
const HEADER_UNKNOWN: [u8; 16] = [
  0x00, 0x00, 0x10, 0x0c, 0x00, 0x00, 0x00, 0x87, 0x00, 0x00, 0x20, 0x0b, 0x00, 0x00, 0x00, 0x00,
];

/// A record's value.
pub enum Value {
  Long(u32),
  /// A four-letter type code.
  Type([u8; 4]),
  Blob(Vec<u8>),
}

/// One record: the file it describes (`.` for the folder itself), its code and value.
pub struct Record {
  pub file: String,
  pub code: [u8; 4],
  pub value: Value,
}

impl Record {
  /// An icon's position: its center, in points from the window's top-left corner.
  pub fn location(file: &str, (x, y): (u32, u32)) -> Self {
    let mut value = Vec::with_capacity(16);
    for part in [x, y, 0xFFFF_FFFF, 0xFFFF_0000] {
      value.extend_from_slice(&part.to_be_bytes());
    }
    Self {
      file: file.to_owned(),
      code: *b"Iloc",
      value: Value::Blob(value),
    }
  }

  fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
    let name: Vec<u16> = self.file.encode_utf16().collect();
    out.extend_from_slice(&u32::try_from(name.len())?.to_be_bytes());
    for unit in name {
      out.extend_from_slice(&unit.to_be_bytes());
    }
    out.extend_from_slice(&self.code);
    match &self.value {
      Value::Long(value) => {
        out.extend_from_slice(b"long");
        out.extend_from_slice(&value.to_be_bytes());
      },
      Value::Type(code) => {
        out.extend_from_slice(b"type");
        out.extend_from_slice(code);
      },
      Value::Blob(data) => {
        out.extend_from_slice(b"blob");
        out.extend_from_slice(&u32::try_from(data.len())?.to_be_bytes());
        out.extend_from_slice(data);
      },
    }
    Ok(())
  }
}

/// The `.DS_Store` bytes for `records`, which must fit one 4 KiB leaf.
pub fn ds_store(mut records: Vec<Record>) -> Result<Vec<u8>> {
  // Finder looks records up in file-name order (case-insensitively), then by code.
  records.sort_by_key(|record| (record.file.to_lowercase(), record.code));
  let mut leaf = Vec::with_capacity(PAGE_SIZE);
  leaf.extend_from_slice(&0u32.to_be_bytes());
  leaf.extend_from_slice(&u32::try_from(records.len())?.to_be_bytes());
  for record in &records {
    record.encode(&mut leaf)?;
  }
  ensure!(
    leaf.len() <= PAGE_SIZE,
    "The DMG's Finder records exceed one page"
  );

  let mut file = vec![0u8; 4 + 8192];
  let mut header = Vec::with_capacity(36);
  header.extend_from_slice(&1u32.to_be_bytes());
  header.extend_from_slice(b"Bud1");
  for value in [2048u32, 2048, 2048] {
    header.extend_from_slice(&value.to_be_bytes());
  }
  header.extend_from_slice(&HEADER_UNKNOWN);
  file[..36].copy_from_slice(&header);

  // DSDB: the root node (block 2), no internal levels above the leaf, the records, one node,
  // the page size.
  let mut superblock = Vec::with_capacity(20);
  for value in [2u32, 0, u32::try_from(records.len())?, 1, PAGE_SIZE as u32] {
    superblock.extend_from_slice(&value.to_be_bytes());
  }
  put(&mut file, 32, &superblock);
  put(&mut file, 4096, &leaf);
  put(&mut file, 2048, &root_block()?);
  Ok(file)
}

/// Writes `bytes` at a block offset, which counts from the fourth byte of the file.
fn put(file: &mut [u8], offset: usize, bytes: &[u8]) {
  file[4 + offset..4 + offset + bytes.len()].copy_from_slice(bytes);
}

/// The allocator's root block: the block addresses, the `DSDB` entry and the free lists.
fn root_block() -> Result<Vec<u8>> {
  let mut root = Vec::with_capacity(2048);
  let addresses = [ROOT, SUPER, LEAF];
  root.extend_from_slice(&(addresses.len() as u32).to_be_bytes());
  root.extend_from_slice(&0u32.to_be_bytes());
  for slot in 0..256 {
    root.extend_from_slice(&addresses.get(slot).copied().unwrap_or(0).to_be_bytes());
  }
  root.extend_from_slice(&1u32.to_be_bytes());
  root.push(4);
  root.extend_from_slice(b"DSDB");
  root.extend_from_slice(&1u32.to_be_bytes());
  for width in 0..32u32 {
    // In use: the header and DSDB (width 5 at 0 and 32), the root (11 at 2048) and the leaf
    // (12 at 4096); each other width keeps the one free block of its size at 2^width.
    let free: &[u32] = match width {
      6..=10 | 13..=30 => &[1 << width],
      _ => &[],
    };
    root.extend_from_slice(&(free.len() as u32).to_be_bytes());
    for offset in free {
      root.extend_from_slice(&offset.to_be_bytes());
    }
  }
  ensure!(
    root.len() <= 2048,
    "The .DS_Store root block outgrew its block"
  );
  Ok(root)
}

/// Seconds since the Mac epoch, with 16 fraction bits.
fn mac_time(time: SystemTime) -> Result<(u32, u64)> {
  let since = time
    .duration_since(UNIX_EPOCH)
    .context("A file date before 1970")?;
  let seconds = since.as_secs() + MAC_EPOCH_OFFSET;
  let fixed = (seconds << 16) | ((u64::from(since.subsec_nanos()) << 16) / 1_000_000_000);
  Ok((u32::try_from(seconds)?, fixed))
}

/// A Pascal string in a field of `size` bytes.
fn pascal(text: &[u8], size: usize) -> Result<Vec<u8>> {
  ensure!(text.len() < size, "A name is too long for an alias");
  let mut field = vec![0u8; size];
  field[0] = text.len() as u8;
  field[1..=text.len()].copy_from_slice(text);
  Ok(field)
}

/// A tagged alias field, padded to an even length.
fn tag(out: &mut Vec<u8>, tag: i16, data: &[u8]) -> Result<()> {
  out.extend_from_slice(&tag.to_be_bytes());
  out.extend_from_slice(&u16::try_from(data.len())?.to_be_bytes());
  out.extend_from_slice(data);
  if data.len() % 2 == 1 {
    out.push(0);
  }
  Ok(())
}

/// A tagged UTF-16 name: its byte length plus two, its length in units, the units.
fn unicode_tag(out: &mut Vec<u8>, tag: i16, text: &str) -> Result<()> {
  let units: Vec<u16> = text.replace(':', "/").encode_utf16().collect();
  out.extend_from_slice(&tag.to_be_bytes());
  out.extend_from_slice(&u16::try_from(units.len() * 2 + 2)?.to_be_bytes());
  out.extend_from_slice(&u16::try_from(units.len())?.to_be_bytes());
  for unit in units {
    out.extend_from_slice(&unit.to_be_bytes());
  }
  Ok(())
}

/// A version 2 alias to `file`, a file at the root of the HFS+ volume `volume` (named `name`)
/// mounted at `mount`, as Finder resolves a window's background picture.
pub fn alias(file: &Path, mount: &Path, name: &str) -> Result<Vec<u8>> {
  let file_name = file
    .file_name()
    .and_then(|name| name.to_str())
    .context("The background has no name")?;
  ensure!(
    file.parent() == Some(mount),
    "The background must be at the volume root"
  );
  let target = std::fs::metadata(file).with_context(|| format!("Read {}", file.display()))?;
  let volume = std::fs::metadata(mount).with_context(|| format!("Read {}", mount.display()))?;
  let (volume_date, volume_fixed) = mac_time(volume.created()?)?;
  let (file_date, file_fixed) = mac_time(target.created()?)?;
  let folder_name = mount
    .file_name()
    .and_then(|name| name.to_str())
    .context("The mount point has no name")?;
  let carbon = |text: &str| text.replace(':', "/").into_bytes();

  let mut out = Vec::with_capacity(512);
  out.extend_from_slice(&[0, 0, 0, 0]); // application info
  out.extend_from_slice(&0u16.to_be_bytes()); // length, set below
  out.extend_from_slice(&2u16.to_be_bytes()); // version
  out.extend_from_slice(&0u16.to_be_bytes()); // a file
  out.extend_from_slice(&pascal(&carbon(name), 28)?);
  out.extend_from_slice(&volume_date.to_be_bytes());
  out.extend_from_slice(b"H+");
  out.extend_from_slice(&0u16.to_be_bytes()); // a fixed disk
  out.extend_from_slice(&u32::try_from(volume.ino())?.to_be_bytes()); // the folder's CNID
  out.extend_from_slice(&pascal(&carbon(file_name), 64)?);
  out.extend_from_slice(&u32::try_from(target.ino())?.to_be_bytes()); // the file's CNID
  out.extend_from_slice(&file_date.to_be_bytes());
  out.extend_from_slice(&[0; 8]); // creator and type codes
  out.extend_from_slice(&(-1i16).to_be_bytes()); // levels from
  out.extend_from_slice(&(-1i16).to_be_bytes()); // levels to
  out.extend_from_slice(&0u32.to_be_bytes()); // volume attributes
  out.extend_from_slice(&[0; 2]); // file system id
  out.extend_from_slice(&[0; 10]);
  tag(&mut out, 0, &carbon(folder_name))?;
  tag(&mut out, 16, &volume_fixed.to_be_bytes())?;
  tag(&mut out, 17, &file_fixed.to_be_bytes())?;
  tag(&mut out, 2, format!("{name}:{file_name}").as_bytes())?;
  unicode_tag(&mut out, 14, file_name)?;
  unicode_tag(&mut out, 15, name)?;
  tag(&mut out, 18, format!("/{file_name}").as_bytes())?;
  tag(
    &mut out,
    19,
    mount
      .to_str()
      .context("The mount point is not UTF-8")?
      .as_bytes(),
  )?;
  out.extend_from_slice(&(-1i16).to_be_bytes());
  out.extend_from_slice(&0u16.to_be_bytes());
  let length = u16::try_from(out.len())?;
  out[4..6].copy_from_slice(&length.to_be_bytes());
  Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
  use super::*;

  fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("four bytes"))
  }

  #[test]
  fn the_store_holds_its_records_in_one_sorted_leaf() {
    let file = ds_store(vec![
      Record::location("Flinch.app", (160, 190)),
      Record {
        file: ".".into(),
        code: *b"vSrn",
        value: Value::Long(1),
      },
      Record::location("Applications", (480, 190)),
      Record {
        file: ".".into(),
        code: *b"icvl",
        value: Value::Type(*b"icnv"),
      },
    ])
    .expect("store");
    assert_eq!(&file[4..8], b"Bud1");
    assert_eq!(u32_at(&file, 8), 2048, "root block offset");
    let root = &file[4 + 2048..];
    assert_eq!(u32_at(root, 0), 3, "three blocks");
    assert_eq!(u32_at(root, 8), ROOT);
    let toc = 8 + 256 * 4;
    assert_eq!(u32_at(root, toc), 1);
    assert_eq!(&root[toc + 5..toc + 9], b"DSDB");
    assert_eq!(u32_at(root, toc + 9), 1, "DSDB is block 1");
    let superblock = &file[4 + 32..];
    assert_eq!(u32_at(superblock, 0), 2, "the leaf is block 2");
    assert_eq!(
      u32_at(superblock, 4),
      0,
      "a lone leaf has no internal levels"
    );
    assert_eq!(u32_at(superblock, 8), 4, "four records");
    let leaf = &file[4 + 4096..];
    assert_eq!(u32_at(leaf, 0), 0, "a leaf");
    assert_eq!(u32_at(leaf, 4), 4);
    // The folder's records come first, by code; then the files by name.
    assert_eq!(u32_at(leaf, 8), 1);
    assert_eq!(&leaf[12..14], &[0, b'.']);
    assert_eq!(&leaf[14..18], b"icvl");
    let names: Vec<usize> = ["Applications", "Flinch.app", "vSrn"]
      .iter()
      .map(|name| {
        let needle: Vec<u8> = if name.len() == 4 {
          name.as_bytes().to_vec()
        } else {
          name.encode_utf16().flat_map(u16::to_be_bytes).collect()
        };
        leaf
          .windows(needle.len())
          .position(|window| window == needle.as_slice())
          .expect("record present")
      })
      .collect();
    assert!(names[2] < names[0] && names[0] < names[1], "{names:?}");
  }

  #[test]
  fn the_free_lists_cover_everything_not_in_use() {
    let root = root_block().expect("root");
    let mut position = 8 + 256 * 4 + 4 + 9;
    let mut free = 0u64;
    for width in 0..32 {
      let count = u32_at(&root, position) as usize;
      position += 4;
      for _ in 0..count {
        assert_eq!(u32_at(&root, position), 1 << width);
        free += 1 << width;
        position += 4;
      }
    }
    // The header and DSDB (32 bytes each), the root (2048) and the leaf (4096) are the rest
    // of the 2 GiB space.
    assert_eq!(free + 32 + 32 + 2048 + 4096, 1u64 << 31);
  }

  #[test]
  fn an_alias_names_its_file_and_volume() {
    let directory = tempfile::tempdir().expect("temp dir");
    let mount = directory.path().join("Flinch");
    std::fs::create_dir(&mount).expect("mount");
    let file = mount.join(".background.tiff");
    std::fs::write(&file, b"tiff").expect("file");
    let alias = alias(&file, &mount, "Flinch").expect("alias");
    assert_eq!(
      u16::from_be_bytes([alias[4], alias[5]]) as usize,
      alias.len()
    );
    assert_eq!(u16::from_be_bytes([alias[6], alias[7]]), 2);
    assert_eq!(alias[10], 6, "volume name length");
    assert_eq!(&alias[11..17], b"Flinch");
    assert!(alias.ends_with(&[0xFF, 0xFF, 0, 0]));
    let carbon = b"Flinch:.background.tiff";
    assert!(alias.windows(carbon.len()).any(|window| window == carbon));
  }
}
