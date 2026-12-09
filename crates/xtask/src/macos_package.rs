//! `pack:macos`: `Flinch.app` in a DMG, one for Apple Silicon (`arm64`) and one for Intel
//! (`x86_64`), built on a Mac. Pass an architecture to build only that one.
//!
//! The binary needs no files beside it, so the app is its executable, `Info.plist`
//! (`packaging/macos`) and the icon, drawn from `icons/source/logo-full.svg` on the macOS icon
//! grid. It is signed with the hardened runtime and `packaging/macos/Flinch.entitlements`: with
//! the Developer ID identity in `FLINCH_MACOS_IDENTITY`, or ad hoc without one (macOS then asks
//! before the first open, and keeps no permission across updates). With
//! `FLINCH_NOTARY_PROFILE`, a keychain profile made with `xcrun notarytool store-credentials`,
//! each DMG is notarized and stapled.
use crate::{assets::raster, process, version};
use anyhow::{Context, Result, bail, ensure};
use std::{
  fs,
  path::{Path, PathBuf},
};

const OUTPUT: &str = "artifacts/macos";
const PROFILE: &str = "release-store";
/// The oldest macOS Flinch runs on: ScreenCaptureKit's microphone needs macOS 15.
const MINIMUM_MACOS: &str = "15.0";
const WORK: &str = "target/macos-package";
const ICON_SOURCE: &str = "icons/source/logo-full.svg";
/// The macOS icon grid: the artwork fills 824 of 1024 points, centered, leaving room for the
/// shadow the system draws.
const ICON_ART: u32 = 824;
const ICON_CANVAS: u32 = 1024;

/// One architecture's build.
struct Arch {
  name: &'static str,
  target: &'static str,
}

const ARCHES: [Arch; 2] = [
  Arch {
    name: "arm64",
    target: "aarch64-apple-darwin",
  },
  Arch {
    name: "x86_64",
    target: "x86_64-apple-darwin",
  },
];

pub fn pack(options: &[String]) -> Result<()> {
  let arches: Vec<&Arch> = match options {
    [] => ARCHES.iter().collect(),
    [name] => vec![
      ARCHES
        .iter()
        .find(|arch| arch.name == name)
        .with_context(|| format!("Unknown architecture {name}; use arm64 or x86_64"))?,
    ],
    _ => bail!("Pass at most one architecture: arm64 or x86_64"),
  };
  let identity = std::env::var("FLINCH_MACOS_IDENTITY").ok();
  let notary = std::env::var("FLINCH_NOTARY_PROFILE").ok();
  ensure!(
    notary.is_none() || identity.is_some(),
    "Notarization needs a Developer ID identity in FLINCH_MACOS_IDENTITY"
  );
  let version = version()?;
  let work = PathBuf::from(WORK);
  if work.exists() {
    fs::remove_dir_all(&work).with_context(|| format!("Clear {}", work.display()))?;
  }
  fs::create_dir_all(&work).with_context(|| format!("Create {WORK}"))?;
  let icon = icon(&work)?;
  fs::create_dir_all(OUTPUT).with_context(|| format!("Create {OUTPUT}"))?;
  for arch in arches {
    process::run(
      process::command("cargo")
        .args([
          "build",
          "--locked",
          "--profile",
          PROFILE,
          "-p",
          "flinch",
          "--target",
          arch.target,
        ])
        .env("MACOSX_DEPLOYMENT_TARGET", MINIMUM_MACOS),
      3600,
    )?;
    let app = bundle(&work.join(arch.name), arch, &version, &icon)?;
    sign(&app, identity.as_deref())?;
    let dmg = dmg(&work.join(arch.name), &app, arch, &version, &icon)?;
    if let Some(identity) = &identity {
      process::run(
        process::command("codesign")
          .args(["--force", "--timestamp", "-s", identity])
          .arg(&dmg),
        120,
      )?;
    }
    if let Some(profile) = &notary {
      process::run(
        process::command("xcrun")
          .args(["notarytool", "submit"])
          .arg(&dmg)
          .args(["--keychain-profile", profile, "--wait"]),
        3600,
      )?;
      process::run(
        process::command("xcrun")
          .args(["stapler", "staple"])
          .arg(&dmg),
        300,
      )?;
    }
    println!("Built {}", dmg.display());
  }
  Ok(())
}

/// `Flinch.icns` from the logo, drawn at every size an icon set holds.
fn icon(work: &Path) -> Result<PathBuf> {
  let svg = fs::read(ICON_SOURCE).with_context(|| format!("Read {ICON_SOURCE}"))?;
  let set = work.join("Flinch.iconset");
  fs::create_dir_all(&set).with_context(|| format!("Create {}", set.display()))?;
  for points in [16u32, 32, 128, 256, 512] {
    for scale in [1u32, 2] {
      let size = points * scale;
      let art = (size * ICON_ART).div_ceil(ICON_CANVAS);
      let mut canvas = image::RgbaImage::new(size, size);
      let offset = i64::from((size - art) / 2);
      image::imageops::overlay(&mut canvas, &raster(&svg, art, art)?, offset, offset);
      let name = if scale == 1 {
        format!("icon_{points}x{points}.png")
      } else {
        format!("icon_{points}x{points}@2x.png")
      };
      canvas
        .save(set.join(&name))
        .with_context(|| format!("Write {name}"))?;
    }
  }
  let icns = work.join("Flinch.icns");
  process::run(
    process::command("iconutil")
      .args(["-c", "icns", "-o"])
      .arg(&icns)
      .arg(&set),
    120,
  )?;
  Ok(icns)
}

/// `Flinch.app`: the executable, `Info.plist` with this version, and the icon.
fn bundle(work: &Path, arch: &Arch, version: &str, icon: &Path) -> Result<PathBuf> {
  let app = work.join("Flinch.app");
  let contents = app.join("Contents");
  for folder in ["MacOS", "Resources"] {
    fs::create_dir_all(contents.join(folder)).with_context(|| format!("Create {folder}"))?;
  }
  let executable = PathBuf::from("target")
    .join(arch.target)
    .join(PROFILE)
    .join("flinch");
  fs::copy(&executable, contents.join("MacOS/flinch"))
    .with_context(|| format!("Copy {}", executable.display()))?;
  let plist = fs::read_to_string("packaging/macos/Info.plist").context("Read Info.plist")?;
  ensure!(
    plist.contains("@VERSION@"),
    "Info.plist has no version placeholder"
  );
  fs::write(
    contents.join("Info.plist"),
    plist.replace("@VERSION@", version),
  )
  .context("Write Info.plist")?;
  fs::copy(icon, contents.join("Resources/Flinch.icns")).context("Copy the icon")?;
  Ok(app)
}

/// Signs with the hardened runtime and Flinch's entitlements, then checks the signature.
fn sign(app: &Path, identity: Option<&str>) -> Result<()> {
  let mut command = process::command("codesign");
  command.args([
    "--force",
    "--options",
    "runtime",
    "--entitlements",
    "packaging/macos/Flinch.entitlements",
  ]);
  match identity {
    Some(identity) => command.args(["--timestamp", "-s", identity]),
    None => command.args(["--timestamp=none", "-s", "-"]),
  };
  process::run(command.arg(app), 120)?;
  process::run(
    process::command("codesign")
      .args(["--verify", "--strict", "--verbose=2"])
      .arg(app),
    120,
  )?;
  Ok(())
}

/// The DMG window: its size in points, the icon size, and where the two icons sit (their
/// centers), at the ends of `packaging/macos/dmg-background.svg`'s connector and above its
/// label pills.
const WINDOW: (u32, u32) = (720, 420);
const ICON_SIZE: f64 = 128.0;
const APP_AT: (u32, u32) = (190, 180);
const APPLICATIONS_AT: (u32, u32) = (530, 180);
const VOLUME: &str = "Flinch";

/// A compressed DMG holding the app and a link to Applications to drag it onto, laid out on a
/// background picture. Finder keeps the window's settings in `.DS_Store`, whose reference to the
/// picture names its place on the mounted volume, so the image is built writable, mounted,
/// finished, and then compressed.
fn dmg(work: &Path, app: &Path, arch: &Arch, version: &str, icon: &Path) -> Result<PathBuf> {
  let staging = work.join("dmg");
  fs::create_dir_all(&staging).with_context(|| format!("Create {}", staging.display()))?;
  process::run(
    process::command("ditto")
      .arg(app)
      .arg(staging.join("Flinch.app")),
    300,
  )?;
  std::os::unix::fs::symlink("/Applications", staging.join("Applications"))
    .context("Link Applications")?;
  background(work, &staging.join(".background.tiff"))?;
  fs::copy(icon, staging.join(".VolumeIcon.icns")).context("Copy the volume icon")?;
  let writable = work.join("writable.dmg");
  process::run(
    process::command("hdiutil")
      .args(["create", "-volname", VOLUME, "-fs", "HFS+", "-srcfolder"])
      .arg(&staging)
      .args(["-format", "UDRW", "-ov"])
      .arg(&writable),
    600,
  )?;
  // The mount point's name is the volume's, as Finder's own mount under /Volumes is.
  let mount = fs::canonicalize(work)?.join("mount").join(VOLUME);
  fs::create_dir_all(&mount).with_context(|| format!("Create {}", mount.display()))?;
  process::run(
    process::command("hdiutil")
      .args([
        "attach",
        "-nobrowse",
        "-noautoopen",
        "-readwrite",
        "-mountpoint",
      ])
      .arg(&mount)
      .arg(&writable),
    120,
  )?;
  let finished = finish_volume(work, &mount);
  let detached =
    process::run(process::command("hdiutil").arg("detach").arg(&mount), 120).or_else(|_| {
      process::run(
        process::command("hdiutil")
          .args(["detach", "-force"])
          .arg(&mount),
        120,
      )
    });
  finished?;
  detached?;
  let dmg = PathBuf::from(OUTPUT).join(format!("Flinch-{version}-{}.dmg", arch.name));
  process::run(
    process::command("hdiutil")
      .arg("convert")
      .arg(&writable)
      .args(["-format", "UDZO", "-ov", "-o"])
      .arg(&dmg),
    600,
  )?;
  Ok(dmg)
}

/// On the mounted volume: the window's `.DS_Store`, the volume's own icon, and nothing Spotlight
/// or the Trash left behind.
fn finish_volume(work: &Path, mount: &Path) -> Result<()> {
  let alias = crate::ds_store::alias(&mount.join(".background.tiff"), mount, VOLUME)?;
  let bwsp = format!(
    "<dict>\
<key>ContainerShowSidebar</key><false/>\
<key>PreviewPaneVisibility</key><false/>\
<key>ShowPathbar</key><false/>\
<key>ShowSidebar</key><false/>\
<key>ShowStatusBar</key><false/>\
<key>ShowTabView</key><false/>\
<key>ShowToolbar</key><false/>\
<key>SidebarWidth</key><integer>180</integer>\
<key>WindowBounds</key><string>{{{{200, 120}}, {{{}, {}}}}}</string>\
</dict>",
    WINDOW.0, WINDOW.1
  );
  let icvp = format!(
    "<dict>\
<key>arrangeBy</key><string>none</string>\
<key>backgroundColorBlue</key><real>1</real>\
<key>backgroundColorGreen</key><real>1</real>\
<key>backgroundColorRed</key><real>1</real>\
<key>backgroundImageAlias</key><data>{}</data>\
<key>backgroundType</key><integer>2</integer>\
<key>gridOffsetX</key><real>0</real>\
<key>gridOffsetY</key><real>0</real>\
<key>gridSpacing</key><real>100</real>\
<key>iconSize</key><real>{ICON_SIZE}</real>\
<key>labelOnBottom</key><true/>\
<key>scrollPositionX</key><real>0</real>\
<key>scrollPositionY</key><real>0</real>\
<key>showIconPreview</key><false/>\
<key>showItemInfo</key><false/>\
<key>textSize</key><real>13</real>\
<key>viewOptionsVersion</key><integer>1</integer>\
</dict>",
    base64(&alias)
  );
  use crate::ds_store::{Record, Value};
  let folder = |code: &[u8; 4], value| Record {
    file: ".".into(),
    code: *code,
    value,
  };
  let store = crate::ds_store::ds_store(vec![
    folder(b"bwsp", Value::Blob(binary_plist(work, "bwsp", &bwsp)?)),
    folder(b"icvp", Value::Blob(binary_plist(work, "icvp", &icvp)?)),
    folder(b"icvl", Value::Type(*b"icnv")),
    folder(b"vSrn", Value::Long(1)),
    Record::location("Flinch.app", APP_AT),
    Record::location("Applications", APPLICATIONS_AT),
  ])?;
  fs::write(mount.join(".DS_Store"), store).context("Write the DMG's .DS_Store")?;
  // The volume root's Finder info: the custom-icon flag, so mounting shows Flinch's icon.
  let mut finder_info = [0u8; 32];
  finder_info[8] = 0x04;
  let hex: String = finder_info
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();
  process::run(
    process::command("xattr")
      .args(["-wx", "com.apple.FinderInfo", &hex])
      .arg(mount),
    60,
  )?;
  for leftover in [".fseventsd", ".Trashes"] {
    let path = mount.join(leftover);
    if path.exists() {
      fs::remove_dir_all(&path).with_context(|| format!("Remove {}", path.display()))?;
    }
  }
  Ok(())
}

/// The background picture at 1x and 2x, in one TIFF that Finder picks the right size from.
fn background(work: &Path, tiff: &Path) -> Result<()> {
  let svg = fs::read("packaging/macos/dmg-background.svg").context("Read the DMG background")?;
  let mut pictures = Vec::new();
  for scale in [1u32, 2] {
    let path = work.join(format!("background@{scale}x.png"));
    raster(&svg, WINDOW.0 * scale, WINDOW.1 * scale)?
      .save(&path)
      .with_context(|| format!("Write {}", path.display()))?;
    pictures.push(path);
  }
  process::run(
    process::command("tiffutil")
      .arg("-cathidpicheck")
      .args(&pictures)
      .arg("-out")
      .arg(tiff),
    120,
  )?;
  Ok(())
}

/// A property list given as XML (the `<dict>`), in the binary form `.DS_Store` records hold.
fn binary_plist(work: &Path, name: &str, dict: &str) -> Result<Vec<u8>> {
  let path = work.join(format!("{name}.plist"));
  fs::write(
    &path,
    format!(
      "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST \
       1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist \
       version=\"1.0\">{dict}</plist>\n"
    ),
  )
  .with_context(|| format!("Write {}", path.display()))?;
  process::run(
    process::command("plutil")
      .args(["-convert", "binary1"])
      .arg(&path),
    60,
  )?;
  fs::read(&path).with_context(|| format!("Read {}", path.display()))
}

/// Standard base64, for `<data>` in a property list.
fn base64(bytes: &[u8]) -> String {
  const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
  for chunk in bytes.chunks(3) {
    let value = chunk.iter().enumerate().fold(0u32, |value, (index, byte)| {
      value | u32::from(*byte) << (16 - 8 * index)
    });
    for index in 0..4 {
      if index <= chunk.len() {
        out.push(char::from(
          ALPHABET[(value >> (18 - 6 * index) & 63) as usize],
        ));
      } else {
        out.push('=');
      }
    }
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn base64_matches_the_standard_alphabet_and_padding() {
    assert_eq!(base64(b""), "");
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foo"), "Zm9v");
    assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    assert_eq!(base64(&[0xFF, 0xEE]), "/+4=");
  }
}
