# Flinch arboard patch

Source: `arboard` 3.7.0 from crates.io (https://github.com/1Password/arboard),
MIT OR Apache-2.0; upstream licenses remain in `LICENSE-MIT.txt` and `LICENSE-APACHE.txt`.
The normalized `Cargo.toml` is the build input; `Cargo.toml.orig` retains upstream
provenance. `rustfmt.toml` keeps upstream's formatting instead of Flinch's.

Flinch copies a saved screenshot as the image and its file at once, as Windows does with
`CF_DIB` and `CF_HDROP` in one clipboard write: a paste takes whichever the target accepts.
arboard offers each format in its own call, and each call replaces the last, though both
Linux backends already serve several formats from one selection (its HTML copy does).

`src/` is the 3.7.0 crate plus one Flinch-only addition, on Linux and macOS:

**`Set::image_and_file_list`.** Places the image as PNG (`image/png`) and the paths as
`text/uri-list` in one selection, on X11 (`set_image_and_file_list` in
`platform/linux/x11.rs`) and on Wayland data-control (`platform/linux/wayland.rs`), with
the same wait and clipboard-history options as the other setters. On macOS
(`platform/osx.rs`) one `writeObjects` call puts the image and the file URLs on the
pasteboard as separate items; `file_list` and it share one `file_urls` helper. On Wayland it turns off
wl-clipboard-rs's extra `text/plain` copies, which it adds for any `text/*` type: a text
paste would otherwise take the path instead of the image (X11 offers exactly the two). Touches `lib.rs`,
`platform/linux/{mod,x11,wayland}.rs` and `platform/osx.rs`. Windows is unchanged.

As a path dependency the crate is linted with Flinch's, so the two `image::io::Reader` reads
(deprecated) are `image::ImageReader`, the same type.

To upgrade: diff this `src/` against the crate of the version named above to get the
addition, apply it to the new version, and check whether upstream now offers several
formats in one copy, which would make this patch unnecessary.
