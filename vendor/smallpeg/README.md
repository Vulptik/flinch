# smallpeg

[![crates.io](https://img.shields.io/crates/v/smallpeg.svg)](https://crates.io/crates/smallpeg)
[![docs.rs](https://img.shields.io/docsrs/smallpeg)](https://docs.rs/smallpeg)
[![npm](https://img.shields.io/npm/v/smallpeg.svg)](https://www.npmjs.com/package/smallpeg)
[![CI](https://github.com/sawapi/smallpeg/actions/workflows/ci.yml/badge.svg)](https://github.com/sawapi/smallpeg/actions/workflows/ci.yml)
[![license](https://img.shields.io/crates/l/smallpeg.svg)](#license)

A JPEG encoder, lossless optimizer and decoder in pure Rust, written from
the JPEG standard (ITU-T T.81) with no dependencies. The same code runs as
WebAssembly in Node and the browser.

[Website](https://sawapi.github.io/smallpeg/) ·
[API docs](https://docs.rs/smallpeg) ·
[npm package](https://www.npmjs.com/package/smallpeg) ·
[Changelog](https://github.com/sawapi/smallpeg/blob/main/CHANGELOG.md)

## When to use it

smallpeg does one job: making JPEG files small. It fits when you want to

- shrink JPEGs you already have without changing a pixel,
- store JPEGs as JPEG XL, smaller still, and be able to get the original
  files back,
- compress photos in the browser, before upload or without uploading them
  at all,
- write small JPEGs without adding a C library or any other dependency.

Something else fits better when you

- work with many formats, such as PNG, WebP and AVIF: use a general image
  library,
- need the shortest encoding time: smallpeg spends extra time on making the
  file smaller,
- need to process an image in pieces: smallpeg holds the whole image in
  memory.

## Install

```sh
cargo add smallpeg      # Rust
npm install smallpeg    # Node and the browser
npx smallpeg photo.jpg -o smaller.jpg    # or straight from the command line
npx smallpeg photo.jpg -o photo.jxl      # the same, as JPEG XL
```

The npm package has its own [README](https://github.com/sawapi/smallpeg/blob/main/npm/README.md)
with JavaScript examples.

## Examples

Make a JPEG smaller without changing a pixel:

```rust
use std::fs;

fn main() -> std::io::Result<()> {
    let input = fs::read("photo.jpg")?;

    match smallpeg::optimize_jpeg(&input) {
        Ok(output) if output.len() < input.len() => {
            fs::write("photo.min.jpg", &output)?;
            println!("{} -> {} bytes", input.len(), output.len());
        }
        Ok(_) => println!("photo.jpg can't be made smaller"),
        Err(why) => println!("photo.jpg: {why}"),
    }
    Ok(())
}
```

Encode pixels at quality 80:

```rust
use smallpeg::Encoder;

fn main() -> std::io::Result<()> {
    // Red, green and blue bytes for each pixel, row by row from the top.
    let (width, height) = (256, 256);
    let mut rgb = Vec::new();
    for y in 0..height {
        for x in 0..width {
            rgb.extend([x as u8, y as u8, 128]);
        }
    }

    let jpeg = Encoder::new(80).encode_rgb(&rgb, width, height);
    std::fs::write("gradient.jpg", jpeg)
}
```

Convert a JPEG to JPEG XL. The image is the same, a photo comes out about
10% smaller than the optimized JPEG, and a JPEG XL decoder can write the
original file back byte for byte when `reconstruction` is true. Chrome 155,
Firefox 158 and Safari 17 and later display it. This needs
`cargo add smallpeg --features jxl`:

```rust
fn main() -> std::io::Result<()> {
    let input = std::fs::read("photo.jpg")?;

    match smallpeg::jpeg_to_jxl(&input) {
        Ok(output) => {
            std::fs::write("photo.jxl", &output.data)?;
            println!("original can be rebuilt: {}", output.reconstruction);
        }
        Err(why) => println!("photo.jpg: {why}"),
    }
    Ok(())
}
```

## Features

- **Encode** grayscale, RGB and CMYK, baseline or progressive, with
  trellis quantization and per-image Huffman tables.
- **Optimize** an existing JPEG losslessly: same pixels, fewer bytes.
- **Recompress as JPEG XL** (the `jxl` feature and
  `smallpeg/jxl` on npm): the same image in a smaller file, from which a
  JPEG XL decoder can write the original JPEG back byte for byte.
- **Turn upright** a phone photo by its EXIF orientation, losslessly.
- **Strip metadata** such as EXIF and GPS position, keeping the color
  profile and orientation.
- **Decode**, read the header, fix EXIF orientation, crop and resize
  (Lanczos3, optionally in linear light).
- **Handle untrusted input**: the decoders and the optimizer return
  an error instead of panicking, with limits checked before anything is
  allocated.
- **Build anywhere**: no dependencies, no `unsafe`, and it compiles for
  `wasm32-unknown-unknown` as is.

## Documentation

- [Guide](https://github.com/sawapi/smallpeg/blob/main/docs/guide.md):
  resizing, cropping, orientation, optimizing, CMYK, untrusted input,
  JPEG XL
- [Color profiles](https://github.com/sawapi/smallpeg/blob/main/docs/color-profiles.md):
  keeping colors right for Display P3 and other non-sRGB sources
- [How the encoder works](https://github.com/sawapi/smallpeg/blob/main/docs/encoder.md):
  trellis quantization, scan search, quantization presets, deringing
- [API reference](https://docs.rs/smallpeg) on docs.rs; the
  [JavaScript API](https://github.com/sawapi/smallpeg/blob/main/docs/npm-api.md)
- [Provenance](https://github.com/sawapi/smallpeg/blob/main/THIRD_PARTY.md):
  sources of the techniques and the quantization tables

## Requirements

Rust 1.88 or later. The npm package needs Node 22.12 or later, or a
current browser (Safari 16.4 or later).

## License

Licensed under either of
[Apache License, Version 2.0](https://github.com/sawapi/smallpeg/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/sawapi/smallpeg/blob/main/LICENSE-MIT)
at your option.
