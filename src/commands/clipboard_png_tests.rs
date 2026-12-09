use std::path::Path;

use super::{encode_clipboard_png, is_png};

#[test]
fn wl_copy_image_is_png_whatever_the_saved_format() {
  assert!(is_png(Path::new("/tmp/shot.png")));
  assert!(is_png(Path::new("/tmp/shot.PNG")));
  assert!(!is_png(Path::new("/tmp/shot.jpg")));
  assert!(!is_png(Path::new("/tmp/shot.webp")));
  assert!(!is_png(Path::new("/tmp/shot")));

  let rgba: Vec<u8> = (0..4 * 3 * 4).map(|value| value as u8).collect();
  let png = encode_clipboard_png(&rgba, 4, 3).expect("encode PNG");
  let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
    .expect("decode PNG")
    .to_rgba8();
  assert_eq!((decoded.width(), decoded.height()), (4, 3));
  assert_eq!(decoded.into_raw(), rgba);
}
