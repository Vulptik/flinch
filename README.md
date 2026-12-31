<div align="center">

<img src="crates/settings/ui/assets/logo.svg" width="112" height="112" alt="Flinch logo">

# Flinch

**Screenshots, recordings and GIFs for Windows, macOS and Linux.**

[![Build](https://github.com/Vulptik/flinch/actions/workflows/build.yml/badge.svg)](https://github.com/Vulptik/flinch/actions/workflows/build.yml)
[![Release](https://img.shields.io/github/v/release/Vulptik/flinch?include_prereleases)](https://github.com/Vulptik/flinch/releases)
[![License: GPL-3.0](https://img.shields.io/github/license/Vulptik/flinch)](LICENSE)

<a href="https://apps.microsoft.com/detail/9MVHXWLW9N69"><img src="https://get.microsoft.com/images/en-us%20dark.svg" height="48" alt="Get it from Microsoft"></a>&nbsp;
<a href="https://github.com/Vulptik/flinch/releases"><img src="docs/assets/readme/download-installer.svg" height="48" alt="Download from GitHub Releases"></a>

<img src="docs/assets/readme/editor.png" alt="Flinch's screenshot editor open over a web page on a Windows 11 desktop, with an arrow, an ellipse and a text note">

[Install](#install) · [Features](#features) · [Shortcuts](#shortcuts) · [Privacy](#privacy) · [Build from source](#build-from-source)

</div>

## Install

### Windows

Windows 10 version 2004 or later and Windows 11 (x64).

- **Microsoft Store:** installs and updates automatically.
- **Installer** from [GitHub Releases](https://github.com/Vulptik/flinch/releases): installs
  for your account by default and adds Microsoft's Visual C++ runtime only if it's missing.
  Settings shows a link when a new version is out.

The installer isn't code-signed, so Windows SmartScreen may warn you the first time; choose
**More info → Run anyway**, or use the Store version.

### macOS

macOS 15 or later, on Apple silicon or Intel. Download the `.dmg` for your Mac from
[GitHub Releases](https://github.com/Vulptik/flinch/releases) and drag Flinch to Applications.
Settings shows a link when a new version is out.

The app isn't notarized yet, so macOS blocks it the first time. Open **System Settings →
Privacy & Security**, then choose **Open Anyway** next to the message about Flinch. Flinch asks
for Screen Recording permission the first time it captures.

### Linux

Linux (x64) on a Wayland desktop such as GNOME or KDE Plasma, or an X11 desktop such as Xfce or
MATE. From [GitHub Releases](https://github.com/Vulptik/flinch/releases):

- **.deb** or **.rpm** for your distribution. Settings shows a link when a new version is out.
- **Flatpak** bundle, or a **.tar.gz** to unpack anywhere. The Flatpak captures through the
  desktop's portals, which many X11 desktops lack; choose another package there.

## Features

- **Screenshots** of an area, the full screen or the active window, saved as PNG, JPG or WebP or
  copied to the clipboard; **Capture Last Region** shoots the same area again in one press
- **Capture and Edit** with pen, highlighter, arrows, shapes, blur, text and numbered markers;
  **Redact All Text** blurs every line of text at once, and drawings stay editable, with undo
  and redo
- **Pin to Screen** keeps a screenshot in view above your other windows
- **Video and GIF recording** with pause and resume, system sound and your microphone,
  on **separate audio tracks** too if you edit; **Show Clicks** marks where you click (Windows,
  macOS and X11 Linux desktops)
- **Scan Text** reads the text in a selected area, offline
- **Color Picker** copies a pixel's color as HEX
- **Magnifier** for pixel-accurate selections
- **History** of all your captures to search, preview, copy, pin, delete or drag into another
  app, with the latest five in the tray menu
- **Capture Delay** of 3, 5 or 10 seconds before every capture
- Global shortcuts, filename and subfolder templates, launch at startup

## Shortcuts

| Action | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Area screenshot | <kbd>Ctrl</kbd> + <kbd>PrtSc</kbd> | <kbd>⇧</kbd> <kbd>⌘</kbd> <kbd>2</kbd> | <kbd>Ctrl</kbd> + <kbd>PrtSc</kbd> |
| Full-screen screenshot | <kbd>Shift</kbd> + <kbd>PrtSc</kbd> | <kbd>⇧</kbd> <kbd>⌘</kbd> <kbd>1</kbd> | <kbd>Ctrl</kbd> + <kbd>Shift</kbd> + <kbd>PrtSc</kbd> |
| Active-window screenshot | <kbd>Alt</kbd> + <kbd>PrtSc</kbd> | <kbd>⇧</kbd> <kbd>⌘</kbd> <kbd>7</kbd> | <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>PrtSc</kbd> |
| Capture and Edit, video, GIF, Scan Text, Color Picker, History | Unassigned; set them under **Settings → Hotkeys** | | |

> [!TIP]
> Hold <kbd>Alt</kbd> (<kbd>⌥</kbd> on macOS) as you release an area selection to jump straight into edit mode, then press <kbd>Enter</kbd> to capture.

<details>
<summary><b>Editing shortcuts</b></summary>

<br>

- **Double-click** a pen stroke to edit its nodes; double-click its path to add one. Arrow nodes are directly editable.
- **Delete** removes the selected node; **Escape** cancels a drag first, then leaves node mode.
- **Shift** keeps proportions while resizing and snaps rotation to 15°.
- **M** toggles the Magnifier during any selection.

</details>

## Privacy

Your captures never leave your computer. Text recognition runs offline, and Flinch has no telemetry
or analytics. Its only network request is the optional update check in the Windows installer, the
macOS app and the .deb and .rpm packages, which you can turn off in Settings; the Microsoft Store,
Flatpak and .tar.gz builds never make it. Links in Settings open in your browser only when you
click them.

Settings are stored in `config.json` and logs in `logs`, inside `%APPDATA%\flinch` on Windows,
`~/Library/Application Support/flinch` on macOS and `~/.config/flinch` on Linux.

## Build from source

You need stable Rust and a C toolchain: the MSVC toolchain and Visual Studio C++ build tools on
Windows, Xcode's command line tools on macOS, and on Linux the build libraries the
[release workflow](.github/workflows/release.yml) installs. Everything runs through Cargo.

```powershell
cargo xtask doctor      # check prerequisites
cargo run               # launch Flinch
cargo xtask check:quick # fast validation
cargo xtask test        # quiet test suite
```

On macOS and Linux, `cargo xtask check:macos` and `test:macos` (or `check:linux` and
`test:linux`) are the quiet checks.

Quiet checks never touch the desktop. Anything that captures the screen, opens windows or
registers hotkeys has an explicit `:desktop` command. To build the packages:

```powershell
cargo xtask installer:tools                       # once: fetch pinned WiX 7 tools
cargo xtask pack:installer                        # → artifacts/installer/working/build/
cargo xtask pack:msix --local-test --revision 1   # signed local-test MSIX
cargo xtask pack:macos                            # macOS DMGs → artifacts/macos/
cargo xtask pack:linux                            # .deb, .rpm and .tar.gz → artifacts/linux/
cargo xtask pack:flatpak                          # Flatpak bundle → artifacts/linux/
```

See the [architecture overview](docs/architecture.md) and [CONTRIBUTING.md](CONTRIBUTING.md) to
get started on a change. Set `RUST_LOG=flinch=debug` for verbose logging.

## How Flinch is made

Flinch is built with AI coding tools. I decide what Flinch does, direct the work and test each release myself; the tools write much of the code. The test suite, the coverage gate and the speed gate exist so every change has to prove itself, whoever or whatever wrote it.

## License

Flinch is free software under the [GNU General Public License v3.0 only](LICENSE). The installer
is under the MIT License because it links the WiX Burn engine; see [NOTICE.md](NOTICE.md).
Bundled third-party components keep their own licenses. The app uses Slint under the GPL-3.0; the
installer uses Slint under its Royalty-free license, with attribution on the website.

The Flinch name and logo are trademarks of Vulptik; forks must use their own. See the
[trademark policy](TRADEMARKS.md). Found a security issue? See [SECURITY.md](SECURITY.md).
