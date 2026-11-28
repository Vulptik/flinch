use super::*;

fn drawing(points: &[(i32, i32)]) -> Region {
  Region {
    from: points[0],
    to: points[points.len() - 1],
    seed: 7,
  }
}

#[test]
fn spline_weights_stay_balanced_at_every_edge() {
  for offset in [0, 1, 7, 15, 16, 47, 63] {
    let (indices, weights) = spline(offset, 16, 4);
    assert!((weights.iter().sum::<f32>() - 1.0).abs() < 0.001);
    assert!(indices.iter().all(|index| *index < 4));
  }
}

#[test]
fn bytes_round_exactly_like_round_then_clamp() {
  let edges = [
    -1.0, -0.5, -0.0, 0.0, 0.49999997, 0.5, 254.5, 254.49998, 255.0, 255.5, 300.0,
  ];
  // Every float from -2 to 258 in steps of 1/1024, plus the awkward ones.
  let sweep = (-2048..=264_192).map(|step| step as f32 / 1024.0);
  for value in edges.into_iter().chain(sweep) {
    assert_eq!(
      byte(value),
      value.round().clamp(0.0, 255.0) as u8,
      "{value}"
    );
  }
  let mut value = 0.0f32;
  while value < 1.0 {
    assert_eq!(byte(value), value.round() as u8, "{value}");
    value = f32::from_bits(value.to_bits() + 4099);
  }
}

/// The straightforward per-pixel form every fast path must match byte for byte.
fn reference_patch(source: &[u8], width: u32, height: u32, region: Region) -> Patch {
  let (a, b) = (region.from, region.to);
  let (image_width, image_height) = (width as i32, height as i32);
  let (drawn_left, drawn_top) = (a.0.min(b.0), a.1.min(b.1));
  let (drawn_right, drawn_bottom) = (a.0.max(b.0), a.1.max(b.1));
  let left = (drawn_left - SOFT_EDGE).max(0);
  let top = (drawn_top - SOFT_EDGE).max(0);
  let width = (drawn_right + SOFT_EDGE).min(image_width) - left;
  let height = (drawn_bottom + SOFT_EDGE).min(image_height) - top;
  let cell = ((drawn_right - drawn_left).min(drawn_bottom - drawn_top) / CELLS_ACROSS)
    .clamp(MIN_CELL, MAX_CELL);
  let (columns, rows) = ((width + cell - 1) / cell, (height + cell - 1) / cell);
  let mut cells = Vec::new();
  for row in 0..rows {
    for column in 0..columns {
      let (x0, y0) = (column * cell, row * cell);
      let (x1, y1) = ((x0 + cell).min(width), (y0 + cell).min(height));
      let mut sum = [0u64; 3];
      for y in y0..y1 {
        for x in x0..x1 {
          let at = ((top + y) * image_width + left + x) as usize * 4;
          for channel in 0..3 {
            sum[channel] += u64::from(source[at + channel]);
          }
        }
      }
      let count = ((x1 - x0) * (y1 - y0)).max(1) as f32;
      let noise = noise(region.seed, (row * columns + column) as u64) as f32;
      cells.push(std::array::from_fn::<f32, 3, _>(|channel| {
        (sum[channel] as f32 / count + noise).clamp(0.0, 255.0)
      }));
    }
  }
  let drawn = Drawn {
    left: drawn_left as f32,
    top: drawn_top as f32,
    right: drawn_right as f32,
    bottom: drawn_bottom as f32,
  };
  let across: Vec<_> = (0..width).map(|x| spline(x, cell, columns)).collect();
  let mut smoothed = vec![[0f32; 3]; rows as usize * width as usize];
  for row in 0..rows as usize {
    for (x, (indices, weights)) in across.iter().enumerate() {
      smoothed[row * width as usize + x] = std::array::from_fn(|channel| {
        weights[0] * cells[row * columns as usize + indices[0]][channel]
          + weights[1] * cells[row * columns as usize + indices[1]][channel]
          + weights[2] * cells[row * columns as usize + indices[2]][channel]
      });
    }
  }
  let mut rgba = Vec::new();
  for y in 0..height {
    let (indices, weights) = spline(y, cell, rows);
    for x in 0..width as usize {
      let tap = |index: usize, channel: usize| smoothed[index * width as usize + x][channel];
      let pixel: [f32; 3] = std::array::from_fn(|channel| {
        weights[0] * tap(indices[0], channel)
          + weights[1] * tap(indices[1], channel)
          + weights[2] * tap(indices[2], channel)
      });
      rgba.extend(pixel.map(|value| value.round().clamp(0.0, 255.0) as u8));
      let coverage = drawn.coverage((left + x as i32) as f32 + 0.5, (top + y) as f32 + 0.5);
      rgba.push((coverage * 255.0).round() as u8);
    }
  }
  Patch {
    left,
    top,
    width,
    height,
    rgba,
  }
}

fn photo(width: u32, height: u32) -> Vec<u8> {
  (0..width * height)
    .flat_map(|index| {
      let (x, y) = (index % width, index / width);
      [
        (x * 7 + y) as u8,
        ((y * 5) ^ x) as u8,
        (x * y / 3) as u8,
        (x + y) as u8,
      ]
    })
    .collect()
}

const SHAPES: [[(i32, i32); 2]; 6] = [
  [(40, 30), (260, 170)],
  [(0, 0), (300, 200)],
  [(-20, -10), (50, 40)],
  [(280, 190), (310, 230)],
  [(100, 100), (103, 102)],
  [(150, 20), (90, 120)],
];

#[test]
fn fast_patch_matches_the_per_pixel_reference_exactly() {
  let source = photo(300, 200);
  for points in SHAPES {
    let region = drawing(&points);
    assert_eq!(
      patch(&source, 300, 200, region).expect("patch"),
      reference_patch(&source, 300, 200, region),
      "{points:?}"
    );
  }
}

/// Painting shades only what lands in the target; it must still match `blend` of the whole
/// patch, wherever the target sits and whatever part of the region it holds.
#[test]
fn painting_matches_blending_the_whole_patch_in_any_target() {
  let source = photo(300, 200);
  let targets = [
    (0, 0, 300, 200),
    (45, 33, 100, 70),
    (-10, -10, 60, 50),
    (120, 150, 200, 90),
    (101, 100, 1, 1),
    (0, 0, 7, 200),
  ];
  for points in SHAPES {
    let region = drawing(&points);
    let whole = patch(&source, 300, 200, region).expect("patch");
    for (x, y, width, height) in targets {
      let base: Vec<u8> = (0..width * height * 4)
        .map(|index| (index * 13) as u8)
        .collect();
      let mut expected = base.clone();
      blend(&mut expected, (x, y), width, &whole);
      let mut painted = base.clone();
      paint(
        &mut painted,
        (x, y),
        width,
        Order::Rgba,
        (&source, 300, 200),
        region,
      );
      assert_eq!(
        painted, expected,
        "{points:?} into {x},{y} {width}x{height}"
      );
      // The preview order holds the same colors, swapped.
      let mut swapped = base.clone();
      for pixel in swapped.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
      }
      paint(
        &mut swapped,
        (x, y),
        width,
        Order::OpaqueBgra,
        (&source, 300, 200),
        region,
      );
      for pixel in swapped.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
      }
      assert_eq!(swapped, expected, "BGRA {points:?} into {x},{y}");
    }
  }
}

#[test]
fn layers_blend_regions_in_order_over_the_capture() {
  let source = photo(300, 200);
  let regions = [
    drawing(&[(40, 30), (160, 120)]),
    Region {
      seed: 8,
      ..drawing(&[(130, 90), (260, 170)])
    },
  ];
  for clip in [(0, 0, 300, 200), (50, 40, 200, 150), (0, 0, 60, 60)] {
    let layer = layer(&source, 300, 200, regions.into_iter(), clip, Order::Rgba).expect("layer");
    let mut expected = Vec::new();
    for y in layer.top..layer.top + layer.height {
      let start = (y * 300 + layer.left) as usize * 4;
      expected.extend_from_slice(&source[start..start + layer.width as usize * 4]);
    }
    for region in regions {
      let whole = patch(&source, 300, 200, region).expect("patch");
      blend(&mut expected, (layer.left, layer.top), layer.width, &whole);
    }
    assert_eq!(layer.pixels, expected, "{clip:?}");
    let opaque = super::layer(
      &source,
      300,
      200,
      regions.into_iter(),
      clip,
      Order::OpaqueBgra,
    )
    .expect("layer");
    for (bgra, rgba) in opaque
      .pixels
      .as_chunks::<4>()
      .0
      .iter()
      .zip(expected.as_chunks::<4>().0)
    {
      assert_eq!(*bgra, [rgba[2], rgba[1], rgba[0], 255]);
    }
  }
}

#[test]
fn mismatched_sources_and_empty_targets_paint_nothing() {
  let source = photo(32, 32);
  let region = drawing(&[(0, 0), (16, 16)]);
  assert!(patch(&source[4..], 32, 32, region).is_none());
  assert!(
    layer(
      &source[4..],
      32,
      32,
      std::iter::once(region),
      (0, 0, 32, 32),
      Order::Rgba
    )
    .is_none()
  );
  let mut target = vec![9u8; 64];
  paint(
    &mut target,
    (0, 0),
    4,
    Order::Rgba,
    (&source[4..], 32, 32),
    region,
  );
  paint(
    &mut target,
    (100, 100),
    4,
    Order::Rgba,
    (&source, 32, 32),
    region,
  );
  paint(
    &mut target,
    (0, 0),
    0,
    Order::Rgba,
    (&source, 32, 32),
    region,
  );
  assert_eq!(target, vec![9u8; 64]);
}

/// Times one preview frame per region size, as a drag repaints it, against the plain form.
/// `cargo test -p flinch-blur --release drag_frame_cost_probe -- --ignored --nocapture`
#[test]
#[ignore = "timing probe; run explicitly"]
fn drag_frame_cost_probe() {
  let build = if cfg!(debug_assertions) {
    "debug"
  } else {
    "release"
  };
  for (label, (width, height), (from, to)) in [
    (
      "1200x800 on 1440p",
      (2560, 1440),
      ((300, 200), (1500, 1000)),
    ),
    ("full 1440p", (2560, 1440), ((0, 0), (2560, 1440))),
    ("full 4K", (3840, 2160), ((0, 0), (3840, 2160))),
  ] {
    let source = photo(width, height);
    let frames = 10;
    let region = |frame: i32| {
      drawing(&[
        (from.0 + frame, from.1 + frame),
        (to.0 - frame, to.1 - frame),
      ])
    };
    let clip = (0, 0, width as i32, height as i32);
    let started = std::time::Instant::now();
    for frame in 0..frames {
      let whole = patch(&source, width, height, region(frame)).expect("patch");
      let mut target = source.clone();
      blend(&mut target, (0, 0), width as i32, &whole);
    }
    let plain = started.elapsed().as_secs_f64() * 1000.0 / f64::from(frames);
    let started = std::time::Instant::now();
    for frame in 0..frames {
      let layer = layer(
        &source,
        width,
        height,
        std::iter::once(region(frame)),
        clip,
        Order::OpaqueBgra,
      );
      assert!(layer.is_some());
    }
    let preview = started.elapsed().as_secs_f64() * 1000.0 / f64::from(frames);
    println!(
      "blur drag frame, {label} ({build}): preview layer {preview:.2} ms, patch + blend {plain:.2} ms"
    );
  }
}
