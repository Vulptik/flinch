# Flinch winit patch

Source: `winit` 0.30.13 from crates.io (https://github.com/rust-windowing/winit), Apache-2.0;
the upstream license remains in `LICENSE`. The normalized `Cargo.toml` is the build input;
`Cargo.toml.orig` retains upstream provenance. `rustfmt.toml` is upstream's (from the v0.30.13
tag), so Flinch's formatting is not applied here. Slint's winit backend pins winit 0.30, so the
patch reaches it through `[patch.crates-io]`.

`src/` is the 0.30.13 crate with two changes, one for macOS and one for Linux.

## macOS: zoom state of frameless windows

On macOS Flinch's screenshot overlays are frameless windows covering whole displays, menu bar
included (`cover_display` in `src/app/platform_macos.rs`). winit tells whether a frameless window
is zoomed by giving it a title bar for a moment (`isZoomed` does not work on frameless windows),
and AppKit moves any titled window below the menu bar and above the Dock. Slint asks on every
resize and occlusion change and syncs its maximized state from the answer, so an overlay was
pushed down on its first resize and then zoomed back and forth.

The change is in `platform_impl/macos/window_delegate.rs`:

**`is_zoomed` on a window without a title bar.** It returns the window's tracked maximized state
(`maximized`, kept by `set_maximized`), without touching the style mask: such a window has no zoom
button or title bar to double-click, so `set_maximized` is the only way it is zoomed. Titled
windows are unchanged. Windows and Linux builds are unaffected: the file is macOS-only.

## Linux: raising an open window on Wayland

On Wayland a client may only bring its own window forward with an `xdg_activation_v1` token the
compositor issued for a user action, and winit's Wayland `focus_window` does nothing. KDE hands
the tray such a token with every tray menu click, but winit only takes one when it creates a
window, so Settings and Recent Captures stayed behind other windows when the tray reopened them.

`WindowExtStartupNotify` (`platform/startup_notify.rs`) gains `activate_with_token`, routed
through `platform_impl/linux/mod.rs`: on Wayland it passes the token to `xdg_activation_v1.activate`
for the window's surface (`platform_impl/linux/wayland/window/mod.rs`), as window creation does;
on X11 it calls `focus_window`. Other platforms do not have the trait.

## Upgrading

To upgrade: diff `platform_impl/macos/window_delegate.rs` against the crate of the version named
above, apply the change to the new version, and check whether upstream's `is_zoomed` still titles
frameless windows (winit-appkit 0.31.0-beta.2 does), which would otherwise make that change
unnecessary. Then add `activate_with_token` again, unless upstream has a way to activate an existing
window with a token by then.
