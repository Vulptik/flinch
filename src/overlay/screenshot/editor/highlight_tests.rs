use super::*;

/// A line of text from 100 to 400 across and 50 to 80 down.
const LINE: Bounds = [100, 50, 400, 80];

#[test]
fn a_stroke_along_text_becomes_a_band_as_tall_as_the_line() {
  // A wobbly stroke from just before the text to its middle.
  let stroke = [(92, 63), (150, 67), (200, 61), (260, 66)];
  let (points, width) = snap(&stroke, &[LINE]).expect("snapped");
  assert_eq!(width, 10, "30 px line, 30 px band");
  // It starts at the text's first letter and ends where the pointer stopped, a quarter band in.
  assert_eq!(points, [(107, 65), (253, 65)]);
}

#[test]
fn ends_near_the_texts_own_ends_reach_them() {
  let stroke = [(130, 66), (380, 64)];
  let (points, _) = snap(&stroke, &[LINE]).expect("snapped");
  assert_eq!(points, [(107, 65), (393, 65)]);
  // An odd line height rounds the band up, so it never leaves text uncovered.
  let (_, width) = snap(&stroke, &[[100, 50, 400, 81]]).expect("snapped");
  assert_eq!(width * HIGHLIGHTER_SCALE, 33);
}

#[test]
fn the_nearest_line_wins_and_short_texts_become_one_dot() {
  let below = [100, 85, 400, 115];
  let stroke = [(150, 90), (300, 92)];
  let (points, _) = snap(&stroke, &[LINE, below]).expect("snapped");
  assert_eq!(points[0].1, 100);
  // A word narrower than its band is covered by one round dot.
  let word = [200, 50, 215, 80];
  let (points, width) = snap(&[(198, 64), (214, 66)], &[word]).expect("snapped");
  assert_eq!((points, width), (vec![(207, 65)], 10));
}

#[test]
fn bands_on_overlapping_lines_meet_without_stacking() {
  // Detected boxes reaching 5 px into each other, as tall glyphs and parentheses make them.
  let above = [100, 30, 400, 55];
  let below = [100, 75, 400, 100];
  let lines = [above, LINE, below];
  let band = |stroke: &[(i32, i32)]| {
    let (points, width) = snap(stroke, &lines).expect("snapped");
    let half = width * HIGHLIGHTER_SCALE;
    (points[0].1 * 2 - half, points[0].1 * 2 + half)
  };
  // Edges in half pixels, so odd heights are exact.
  let (top_a, bottom_a) = band(&[(130, 42), (380, 43)]);
  let (top_l, bottom_l) = band(&[(130, 66), (380, 64)]);
  let (top_b, bottom_b) = band(&[(130, 88), (380, 87)]);
  assert!(
    bottom_a <= top_l,
    "above and middle overlap: {bottom_a} > {top_l}"
  );
  assert!(
    bottom_l <= top_b,
    "middle and below overlap: {bottom_l} > {top_b}"
  );
  // They still cover nearly all of each line between the midpoints of the overlaps.
  assert!(top_l <= 53 * 2 + 2 * HIGHLIGHTER_SCALE && bottom_l >= 77 * 2 - 2 * HIGHLIGHTER_SCALE);
  assert!(
    top_a <= 31 * 2 && bottom_b >= 99 * 2,
    "outer edges stay free"
  );
  // A neighbour beside the stroke, not above or below it, leaves the band alone.
  let aside = [500, 30, 700, 60];
  assert_eq!(
    snap(&[(130, 66), (380, 64)], &[LINE, aside]),
    snap(&[(130, 66), (380, 64)], &[LINE])
  );
}

#[test]
fn strokes_that_are_not_along_text_stay_freehand() {
  // A circle around a word wanders beyond the line's height.
  let circle = [
    (150, 40),
    (200, 35),
    (250, 45),
    (240, 90),
    (160, 88),
    (150, 40),
  ];
  assert!(snap(&circle, &[LINE]).is_none());
  // Beside the text, above it, too short, or a single dot.
  assert!(snap(&[(450, 60), (600, 62)], &[LINE]).is_none());
  assert!(snap(&[(150, 20), (300, 22)], &[LINE]).is_none());
  assert!(snap(&[(150, 60), (155, 61)], &[LINE]).is_none());
  assert!(snap(&[(150, 60)], &[LINE]).is_none());
  assert!(snap(&[], &[LINE]).is_none());
  // No lines found, or a stroke that only grazes the end of a long line.
  assert!(snap(&[(150, 60), (300, 62)], &[]).is_none());
  assert!(snap(&[(380, 60), (700, 62)], &[LINE]).is_none());
}

#[test]
fn very_tall_lines_keep_the_widest_band() {
  let heading = [0, 0, 2000, 400];
  let (_, width) = snap(&[(100, 200), (900, 210)], &[heading]).expect("snapped");
  assert_eq!(width, MAX_HIGHLIGHTER_WIDTH);
}

#[test]
fn a_snapped_band_keeps_its_height_through_color_changes_until_a_size_is_picked() {
  let mut editor = AnnotationEditor::new("en".into());
  let (points, width) = snap(&[(130, 66), (380, 64)], &[LINE]).expect("snapped");
  editor.draft = Some(crate::screenshot::annotations::Annotation {
    path_transform: crate::screenshot::path::IDENTITY,
    curve_controls: Vec::new(),
    pen_nodes: Vec::new(),
    rotation_millidegrees: 0,
    corner_radius: 0,
    label: None,
    id: 0,
    tool: Tool::Highlighter,
    points,
    color: [255, 220, 0],
    width,
  });
  editor.finish_gesture();
  let band = editor.annotations.last().expect("band").id;
  assert_eq!(editor.selected, Some(band));
  let chosen = editor.width;
  editor.color = (editor.color + 1) % super::super::COLORS.len();
  editor.edit_selected_style();
  let recolored = editor.annotations.last().expect("band");
  assert_eq!(
    recolored.width, width,
    "color changes keep the band's height"
  );
  assert_eq!(recolored.color, super::super::COLORS[editor.color]);
  editor.width = 6;
  editor.edit_selected_width();
  assert_eq!(editor.annotations.last().expect("band").width, 6);
  assert_ne!(chosen, width);
}

#[test]
fn only_highlighters_take_widths_beyond_the_picker() {
  use crate::screenshot::annotations::valid_width;
  for width in [3, 6, 10] {
    assert!(valid_width(Tool::Pen, width) && valid_width(Tool::Highlighter, width));
  }
  assert!(valid_width(Tool::Highlighter, 11));
  assert!(valid_width(Tool::Highlighter, MAX_HIGHLIGHTER_WIDTH));
  assert!(!valid_width(Tool::Highlighter, MAX_HIGHLIGHTER_WIDTH + 1));
  assert!(!valid_width(Tool::Highlighter, 0));
  assert!(!valid_width(Tool::Pen, 11));
  assert!(!valid_width(Tool::Arrow, 7));
}

/// Exports a capture with hand-drawn strokes snapped to its text, through the production export.
/// `FLINCH_HIGHLIGHT_PREVIEW_OUTPUT=<dir> cargo test --lib snapped_band_preview -- --ignored`
/// `FLINCH_HIGHLIGHT_PREVIEW_INPUT=<png>` highlights every line of another capture instead, to
/// check bands on dense text.
#[test]
#[ignore = "exports a snapped highlighter preview"]
fn snapped_band_preview() {
  use crate::screenshot::annotations::Annotation;
  let output =
    std::env::var_os("FLINCH_HIGHLIGHT_PREVIEW_OUTPUT").expect("preview output directory");
  let input = std::env::var_os("FLINCH_HIGHLIGHT_PREVIEW_INPUT");
  let image = match &input {
    Some(path) => image::open(path).expect("input"),
    None => image::load_from_memory(include_bytes!(
      "../../../../tests/fixtures/ocr/en-hotkeys.png"
    ))
    .expect("fixture"),
  }
  .to_rgba8();
  let (width, height) = image.dimensions();
  let limits = crate::ocr::OcrLimits {
    cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
    text_scale: 1.0,
  };
  let lines: Vec<Bounds> = crate::ocr::detect_lines(image.as_raw(), width, height, &limits)
    .expect("lines")
    .iter()
    .map(|line| [line.left, line.top, line.right, line.bottom])
    .collect();
  let drawings: Vec<Annotation> = lines
    .iter()
    .filter(|line| line[3] - line[1] <= 40 && line[2] - line[0] >= 40)
    .take(if input.is_some() { usize::MAX } else { 6 })
    .enumerate()
    .filter_map(|(index, line)| {
      let middle = (line[1] + line[3]) / 2;
      let stroke = [
        (line[0] + 6, middle + 3),
        ((line[0] + line[2]) / 2, middle - 3),
        (line[2] - 3, middle + 2),
      ];
      let (points, width) = snap(&stroke, &lines)?;
      Some(Annotation {
        path_transform: crate::screenshot::path::IDENTITY,
        curve_controls: Vec::new(),
        pen_nodes: Vec::new(),
        rotation_millidegrees: 0,
        corner_radius: 0,
        label: None,
        id: index as u64 + 1,
        tool: Tool::Highlighter,
        points,
        color: super::super::COLORS[[3, 5, 8][index % 3]],
        width,
      })
    })
    .collect();
  assert!(!drawings.is_empty());
  let selection = crate::overlay::Selection {
    x: 0,
    y: 0,
    width,
    height,
    source_app: None,
  };
  let pixels = crate::screenshot::annotations::composite(image.into_raw(), &selection, &drawings)
    .expect("export");
  let path = std::path::PathBuf::from(output).join("highlighter-snapped.png");
  image::save_buffer(&path, &pixels, width, height, image::ColorType::Rgba8).expect("png");
}
