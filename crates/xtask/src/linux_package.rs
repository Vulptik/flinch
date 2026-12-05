//! `pack:linux` and `pack:flatpak`: the native Linux packages, a `.deb`, an `.rpm` and a binary
//! tarball built from one staged file tree, and the Flatpak bundle.
//!
//! Packages need the glibc and PipeWire of the machine that builds them, so release packages are
//! built on Debian 12 (glibc 2.36, PipeWire 0.3.65, the oldest the PipeWire bindings accept): they
//! install on Debian 12+, Ubuntu 24.04+ and Fedora 37+.
//! Library dependencies come from the binary itself (`dpkg-shlibdeps`, and rpmbuild's ELF scan).
use crate::{process, version};
use anyhow::{Context, Result, ensure};
use std::{
  fs,
  path::{Path, PathBuf},
};

const APP_ID: &str = "dev.vulptik.Flinch";
const SUMMARY: &str = "Take screenshots and record your screen";
const DESCRIPTION: &str = "Flinch takes a screenshot, lets you mark it up and copies it, in a \
couple of keystrokes. It records your screen to MP4 or GIF the same way, and keeps everything on \
your computer.";
const HOMEPAGE: &str = "https://vulptik.github.io/flinch/";
/// The icon sizes Flinch ships as PNG, from the app's `targetsize` icons, beside the SVG.
const ICON_SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];
const OUTPUT: &str = "artifacts/linux";
const PROFILE: &str = "release-store";

pub fn pack() -> Result<()> {
  let version = version()?;
  process::cargo(&["build", "--locked", "--profile", PROFILE, "-p", "flinch"])?;
  let work = PathBuf::from("target/linux-package");
  if work.exists() {
    fs::remove_dir_all(&work).with_context(|| format!("Clear {}", work.display()))?;
  }
  let root = work.join("root");
  stage(&root)?;
  let output = PathBuf::from(OUTPUT);
  fs::create_dir_all(&output).with_context(|| format!("Create {OUTPUT}"))?;
  let deb = deb(&work, &root, &version, &output)?;
  let rpm = rpm(&work, &root, &version, &output)?;
  let tarball = tarball(&work, &root, &version, &output)?;
  println!(
    "Built {}\nBuilt {}\nBuilt {}",
    deb.display(),
    rpm.display(),
    tarball.display()
  );
  Ok(())
}

/// The binary on its own, for distributions without a package or Flatpak: run from anywhere, it
/// writes its desktop entry and icon to the user's data folder on first start, as any
/// unpackaged build does, and checks for no updates.
fn tarball(work: &Path, root: &Path, version: &str, output: &Path) -> Result<PathBuf> {
  let name = format!("flinch-{version}-x86_64");
  let folder = work.join("tarball").join(&name);
  fs::create_dir_all(&folder).with_context(|| format!("Create {}", folder.display()))?;
  for (from, to) in [
    ("usr/bin/flinch", "flinch"),
    ("usr/share/doc/flinch/copyright", "LICENSE"),
    ("usr/share/doc/flinch/NOTICE.md", "NOTICE.md"),
  ] {
    fs::copy(root.join(from), folder.join(to))
      .with_context(|| format!("Copy {from} into the tarball"))?;
  }
  installed_modes(&folder)?;
  let tarball = fs::canonicalize(output)?.join(format!("{name}.tar.gz"));
  process::run(
    process::command("tar")
      .arg("--owner=0")
      .arg("--group=0")
      .arg("--numeric-owner")
      .arg("-czf")
      .arg(&tarball)
      .arg("-C")
      .arg(work.join("tarball"))
      .arg(&name),
    600,
  )?;
  Ok(output.join(format!("{name}.tar.gz")))
}

/// The installed files under `root`, as both packages lay them out.
fn stage(root: &Path) -> Result<()> {
  let copy = |from: &str, to: &str| -> Result<()> {
    let target = root.join(to);
    if let Some(parent) = target.parent() {
      fs::create_dir_all(parent).with_context(|| format!("Create {}", parent.display()))?;
    }
    fs::copy(from, &target).with_context(|| format!("Copy {from} to {}", target.display()))?;
    Ok(())
  };
  copy(&format!("target/{PROFILE}/flinch"), "usr/bin/flinch")?;
  copy(
    &format!("packaging/linux/{APP_ID}.desktop"),
    &format!("usr/share/applications/{APP_ID}.desktop"),
  )?;
  copy(
    &format!("packaging/linux/{APP_ID}.metainfo.xml"),
    &format!("usr/share/metainfo/{APP_ID}.metainfo.xml"),
  )?;
  copy(
    "icons/source/logo-full.svg",
    &format!("usr/share/icons/hicolor/scalable/apps/{APP_ID}.svg"),
  )?;
  for size in ICON_SIZES {
    copy(
      &format!("icons/Square44x44Logo.targetsize-{size}.png"),
      &format!("usr/share/icons/hicolor/{size}x{size}/apps/{APP_ID}.png"),
    )?;
  }
  copy("LICENSE", "usr/share/doc/flinch/copyright")?;
  copy("NOTICE.md", "usr/share/doc/flinch/NOTICE.md")?;
  installed_modes(root)
}

/// The modes a package installs, whatever the build machine's umask left: copies keep their
/// source's mode, and a umask of 002 would make the binary and folders group-writable.
#[cfg(unix)]
fn installed_modes(root: &Path) -> Result<()> {
  use std::os::unix::fs::PermissionsExt;
  let set = |path: &Path, mode: u32| {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
      .with_context(|| format!("Set the mode of {}", path.display()))
  };
  let mut pending = vec![root.to_path_buf()];
  while let Some(directory) = pending.pop() {
    set(&directory, 0o755)?;
    for entry in
      fs::read_dir(&directory).with_context(|| format!("Read {}", directory.display()))?
    {
      let path = entry?.path();
      if path.is_dir() {
        pending.push(path);
      } else {
        // The app is the one executable, in `usr/bin` of a package or the tarball's top.
        let executable = path.file_name() == Some(std::ffi::OsStr::new("flinch"));
        set(&path, if executable { 0o755 } else { 0o644 })?;
      }
    }
  }
  Ok(())
}

/// Packages are built on Linux only (`pack:linux` refuses elsewhere).
#[cfg(not(unix))]
fn installed_modes(_root: &Path) -> Result<()> {
  Ok(())
}

fn files(root: &Path) -> Result<Vec<PathBuf>> {
  let mut found = Vec::new();
  let mut pending = vec![root.to_path_buf()];
  while let Some(directory) = pending.pop() {
    for entry in
      fs::read_dir(&directory).with_context(|| format!("Read {}", directory.display()))?
    {
      let path = entry?.path();
      if path.is_dir() {
        pending.push(path);
      } else {
        found.push(path);
      }
    }
  }
  found.sort();
  Ok(found)
}

fn deb(work: &Path, root: &Path, version: &str, output: &Path) -> Result<PathBuf> {
  let depends = shlib_depends(work, root)?;
  let size: u64 = files(root)?
    .iter()
    .map(|file| fs::metadata(file).map(|meta| meta.len().div_ceil(1024)))
    .sum::<std::io::Result<u64>>()?;
  let control = format!(
    "Package: flinch\n\
     Version: {version}\n\
     Architecture: amd64\n\
     Maintainer: Vulptik\n\
     Installed-Size: {size}\n\
     Depends: {depends}\n\
     Section: graphics\n\
     Priority: optional\n\
     Homepage: {HOMEPAGE}\n\
     Description: {SUMMARY}\n {DESCRIPTION}\n"
  );
  let debian = root.join("DEBIAN");
  fs::create_dir_all(&debian)?;
  fs::write(debian.join("control"), control)?;
  let package = output.join(format!("flinch_{version}_amd64.deb"));
  let built = process::run(
    process::command("dpkg-deb")
      .args(["--root-owner-group", "-Zxz", "--build"])
      .arg(root)
      .arg(&package),
    600,
  );
  // The control folder belongs to the .deb only, never to the .rpm's file list.
  fs::remove_dir_all(&debian)?;
  built?;
  Ok(package)
}

/// The packages the binary's libraries come from, as `dpkg-shlibdeps` reads them; it needs a
/// source package description beside it.
fn shlib_depends(work: &Path, root: &Path) -> Result<String> {
  let source = work.join("shlibdeps");
  fs::create_dir_all(source.join("debian"))?;
  fs::write(
    source.join("debian/control"),
    "Source: flinch\n\nPackage: flinch\nArchitecture: any\n",
  )?;
  let binary = fs::canonicalize(root.join("usr/bin/flinch"))?;
  let printed = process::capture(
    process::command("dpkg-shlibdeps")
      .arg("-O")
      .arg(format!("-e{}", binary.display()))
      .current_dir(&source),
    120,
  )?;
  let depends = printed
    .lines()
    .find_map(|line| line.strip_prefix("shlibs:Depends="))
    .context("dpkg-shlibdeps printed no dependencies")?
    .trim()
    .to_owned();
  ensure!(
    depends.contains("libc6"),
    "Unexpected dependencies: {depends}"
  );
  Ok(depends)
}

fn rpm(work: &Path, root: &Path, version: &str, output: &Path) -> Result<PathBuf> {
  let root = fs::canonicalize(root)?;
  let listed: Vec<String> = files(&root)?
    .iter()
    .map(|file| {
      file
        .strip_prefix(&root)
        .map(|relative| format!("/{}", relative.display()))
    })
    .collect::<std::result::Result<_, _>>()?;
  let spec = format!(
    "Name: flinch\n\
     Version: {version}\n\
     Release: 1\n\
     Summary: {SUMMARY}\n\
     License: GPL-3.0-only\n\
     URL: {HOMEPAGE}\n\
     %global debug_package %{{nil}}\n\
     %global _build_id_links none\n\
     %global __strip /bin/true\n\
     \n\
     %description\n\
     {DESCRIPTION}\n\
     \n\
     %install\n\
     cp -a {root}/. %{{buildroot}}/\n\
     \n\
     %files\n\
     {files}\n",
    root = root.display(),
    files = listed.join("\n"),
  );
  let top = fs::canonicalize(work)?.join("rpmbuild");
  fs::create_dir_all(&top)?;
  let spec_path = top.join("flinch.spec");
  fs::write(&spec_path, spec)?;
  let rpms = fs::canonicalize(output)?;
  process::run(
    process::command("rpmbuild")
      .arg("-bb")
      .arg("--define")
      .arg(format!("_topdir {}", top.display()))
      .arg("--define")
      .arg(format!("_rpmdir {}", rpms.display()))
      .arg("--define")
      .arg("_build_name_fmt %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm")
      .arg(&spec_path),
    600,
  )?;
  let package = output.join(format!("flinch-{version}-1.x86_64.rpm"));
  ensure!(
    package.is_file(),
    "rpmbuild did not write {}",
    package.display()
  );
  Ok(package)
}

/// `pack:flatpak`: vendors the crates so the build runs offline, as Flathub requires, builds the
/// manifest into a local repository and exports a single-file bundle beside the native packages.
pub fn flatpak() -> Result<()> {
  let version = version()?;
  let vendor = "target/flatpak-vendor";
  process::run(
    process::command("cargo").args(["vendor", "--locked", "--versioned-dirs", vendor]),
    1800,
  )?;
  let manifest = format!("packaging/flatpak/{APP_ID}.yml");
  process::run(
    process::command("flatpak-builder").args([
      "--user",
      "--install-deps-from=flathub",
      "--force-clean",
      "--repo=target/flatpak-repo",
      "target/flatpak-build",
      &manifest,
    ]),
    7200,
  )?;
  fs::create_dir_all(OUTPUT).with_context(|| format!("Create {OUTPUT}"))?;
  let bundle = format!("{OUTPUT}/flinch-{version}.flatpak");
  process::run(
    process::command("flatpak").args(["build-bundle", "target/flatpak-repo", &bundle, APP_ID]),
    600,
  )?;
  println!("Built {bundle}");
  Ok(())
}
