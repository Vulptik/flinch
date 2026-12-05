//! The Linux software H.264 encoder: the vendored x264 through `native/x264_bridge.c`, which owns
//! every x264 setting (High profile, constant QP, no B frames or lookahead, IDR only when forced,
//! limited-range BT.709). Frames come back as Annex B with SPS and PPS on each IDR, like the
//! Windows encoders' output.
use crate::{EngineError, ErrorKind, Result, types::keyframe_interval};
use std::{
  ffi::{CString, c_char, c_int},
  ptr::NonNull,
};

#[repr(C)]
struct Raw {
  _private: [u8; 0],
}

unsafe extern "C" {
  fn flinch_x264_build() -> c_int;
  fn flinch_x264_open(
    width: c_int,
    height: c_int,
    fps: c_int,
    qp_i: c_int,
    qp_p: c_int,
    keyint: c_int,
    preset: *const c_char,
    out: *mut *mut Raw,
  ) -> c_int;
  fn flinch_x264_headers(this: *const Raw, data: *mut *const u8, size: *mut c_int) -> c_int;
  #[allow(clippy::too_many_arguments)] // Mirrors the bridge's C signature.
  fn flinch_x264_encode(
    this: *mut Raw,
    luma: *const u8,
    luma_stride: c_int,
    chroma: *const u8,
    chroma_stride: c_int,
    pts: i64,
    keyframe: c_int,
    data: *mut *const u8,
    size: *mut c_int,
    out_pts: *mut i64,
    out_keyframe: *mut c_int,
  ) -> c_int;
  fn flinch_x264_delayed(this: *const Raw) -> c_int;
  fn flinch_x264_close(this: *mut Raw);
}

/// The x264 API build the bridge was compiled against.
pub fn build() -> u32 {
  // SAFETY: returns a compile-time constant.
  unsafe { flinch_x264_build() }.unsigned_abs()
}

/// One encoded frame: Annex B NAL units, its presentation time and whether it is an IDR.
pub struct Frame {
  pub data: Vec<u8>,
  pub pts: i64,
  pub keyframe: bool,
}

pub struct X264 {
  raw: NonNull<Raw>,
  width: usize,
  height: usize,
}

// SAFETY: an x264 encoder has no thread affinity; `&mut self` keeps calls on one thread at a time.
unsafe impl Send for X264 {}

fn checked(code: c_int, stage: &str) -> Result<()> {
  let reason = match code {
    0 => return Ok(()),
    -1 => "invalid argument",
    -2 => "out of memory",
    -3 => "unsupported encoder settings",
    -4 => "x264 refused to open the encoder",
    -5 => "x264 produced no parameter sets",
    -6 => "x264 failed to encode a frame",
    _ => "unknown x264 bridge failure",
  };
  Err(EngineError {
    native_code: Some(code),
    ..EngineError::new(ErrorKind::Native, stage, reason)
  })
}

fn int(value: usize, what: &str) -> Result<c_int> {
  c_int::try_from(value).map_err(|_| {
    EngineError::new(
      ErrorKind::Capability,
      "x264",
      format!("{what} is too large"),
    )
  })
}

impl X264 {
  /// An encoder for even `width` x `height` NV12 pictures at `fps`, constant QP (`qp_i` for IDRs,
  /// `qp_p` for the rest), an IDR every `keyframe_interval(fps)` frames at most, with x264's speed
  /// `preset`.
  pub fn open(
    width: u32,
    height: u32,
    fps: u32,
    qp_i: u32,
    qp_p: u32,
    preset: &str,
  ) -> Result<Self> {
    let preset =
      CString::new(preset).map_err(|_| EngineError::protocol("x264 preset has a NUL"))?;
    let mut raw = std::ptr::null_mut();
    // SAFETY: plain values, a NUL-terminated preset that outlives the call, and an out pointer.
    let code = unsafe {
      flinch_x264_open(
        int(width as usize, "width")?,
        int(height as usize, "height")?,
        int(fps as usize, "frame rate")?,
        int(qp_i as usize, "I-frame QP")?,
        int(qp_p as usize, "P-frame QP")?,
        int(keyframe_interval(fps) as usize, "keyframe interval")?,
        preset.as_ptr(),
        &mut raw,
      )
    };
    checked(code, "x264 open")?;
    let raw = NonNull::new(raw).ok_or_else(|| EngineError::protocol("x264 opened no encoder"))?;
    Ok(Self {
      raw,
      width: width as usize,
      height: height as usize,
    })
  }

  /// SPS and PPS as Annex B, for the container's decoder configuration.
  pub fn headers(&self) -> Result<Vec<u8>> {
    let mut data = std::ptr::null();
    let mut size: c_int = 0;
    // SAFETY: the encoder is live; the returned bytes belong to it and are copied at once.
    checked(
      unsafe { flinch_x264_headers(self.raw.as_ptr(), &mut data, &mut size) },
      "x264 headers",
    )?;
    copy(data, size)
  }

  /// Encodes one NV12 picture (`stride` bytes per row, luma rows then interleaved chroma rows).
  /// `pts` is in 100 ns. `None` means x264 is still holding the frame.
  pub fn encode(
    &mut self,
    nv12: &[u8],
    stride: usize,
    pts: i64,
    keyframe: bool,
  ) -> Result<Option<Frame>> {
    let luma = stride
      .checked_mul(self.height)
      .ok_or_else(|| EngineError::protocol("NV12 size overflow"))?;
    let needed = luma
      .checked_add(luma / 2)
      .ok_or_else(|| EngineError::protocol("NV12 size overflow"))?;
    if stride < self.width || nv12.len() < needed {
      return Err(EngineError::protocol(format!(
        "NV12 picture of {} bytes with stride {stride} does not hold {}x{}",
        nv12.len(),
        self.width,
        self.height
      )));
    }
    let stride = int(stride, "stride")?;
    // SAFETY: both planes lie inside `nv12`, checked above, and x264 only reads them during the call.
    self.call(|raw, out| unsafe {
      flinch_x264_encode(
        raw,
        nv12.as_ptr(),
        stride,
        nv12.as_ptr().add(luma),
        stride,
        pts,
        c_int::from(keyframe),
        out.0,
        out.1,
        out.2,
        out.3,
      )
    })
  }

  /// Drains one frame x264 still holds; `None` once none is left.
  pub fn flush(&mut self) -> Result<Option<Frame>> {
    // SAFETY: a NULL picture asks x264 for a delayed frame; no input is read.
    self.call(|raw, out| unsafe {
      flinch_x264_encode(
        raw,
        std::ptr::null(),
        0,
        std::ptr::null(),
        0,
        0,
        0,
        out.0,
        out.1,
        out.2,
        out.3,
      )
    })
  }

  /// Frames x264 holds that `flush` would still return.
  pub fn delayed(&self) -> usize {
    // SAFETY: read-only query on the live encoder.
    unsafe { flinch_x264_delayed(self.raw.as_ptr()) }.unsigned_abs() as usize
  }

  fn call(
    &mut self,
    encode: impl FnOnce(*mut Raw, (*mut *const u8, *mut c_int, *mut i64, *mut c_int)) -> c_int,
  ) -> Result<Option<Frame>> {
    let mut data = std::ptr::null();
    let mut size: c_int = 0;
    let mut pts = 0i64;
    let mut keyframe: c_int = 0;
    checked(
      encode(
        self.raw.as_ptr(),
        (&mut data, &mut size, &mut pts, &mut keyframe),
      ),
      "x264 encode",
    )?;
    if size == 0 {
      return Ok(None);
    }
    Ok(Some(Frame {
      data: copy(data, size)?,
      pts,
      keyframe: keyframe != 0,
    }))
  }
}

/// Copies `size` bytes the bridge returned before the next call invalidates them.
fn copy(data: *const u8, size: c_int) -> Result<Vec<u8>> {
  let size = usize::try_from(size).map_err(|_| EngineError::protocol("Negative x264 size"))?;
  if size == 0 {
    return Ok(Vec::new());
  }
  if data.is_null() {
    return Err(EngineError::protocol("x264 returned bytes without data"));
  }
  // SAFETY: the bridge returned `size` readable bytes at `data`, valid until the next call.
  Ok(unsafe { std::slice::from_raw_parts(data, size) }.to_vec())
}

impl Drop for X264 {
  fn drop(&mut self) {
    // SAFETY: the encoder was opened by the bridge and is closed exactly once.
    unsafe { flinch_x264_close(self.raw.as_ptr()) }
  }
}

#[cfg(test)]
#[allow(clippy::expect_used)] // Test fixtures only; production remains deny.
mod tests {
  use super::*;

  /// A moving gradient, so frames differ.
  fn picture(width: usize, height: usize, index: usize) -> Vec<u8> {
    let mut nv12 = vec![128u8; width * height * 3 / 2];
    for y in 0..height {
      for x in 0..width {
        nv12[y * width + x] = ((x + y + index * 3) % 220 + 16) as u8;
      }
    }
    nv12
  }

  /// NAL unit types in an Annex B stream.
  fn nal_types(stream: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut index = 0;
    while index + 3 < stream.len() {
      if stream[index..index + 3] == [0, 0, 1] {
        types.push(stream[index + 3] & 0x1f);
        index += 3;
      } else {
        index += 1;
      }
    }
    types
  }

  #[test]
  fn the_vendored_x264_is_the_documented_build() {
    assert_eq!(build(), 165);
  }

  #[test]
  fn frames_come_out_in_order_with_forced_idrs_and_parameter_sets() {
    let (width, height, fps) = (64, 48, 30);
    let mut encoder = X264::open(width, height, fps, 23, 23, "veryfast").expect("open");
    let headers = encoder.headers().expect("headers");
    assert_eq!(nal_types(&headers), [7, 8], "SPS then PPS");
    let period = 10_000_000 / i64::from(fps);
    let mut frames = Vec::new();
    for index in 0..40 {
      let key = index == 0 || index == 30;
      let nv12 = picture(width as usize, height as usize, index);
      if let Some(frame) = encoder
        .encode(&nv12, width as usize, index as i64 * period, key)
        .expect("encode")
      {
        frames.push(frame);
      }
    }
    while let Some(frame) = encoder.flush().expect("flush") {
      frames.push(frame);
    }
    assert_eq!(encoder.delayed(), 0);
    assert_eq!(frames.len(), 40);
    for (index, frame) in frames.iter().enumerate() {
      assert_eq!(frame.pts, index as i64 * period, "no reordering");
      let types = nal_types(&frame.data);
      assert_eq!(frame.keyframe, index == 0 || index == 30, "frame {index}");
      if frame.keyframe {
        assert!(types.contains(&7) && types.contains(&8) && types.contains(&5));
      } else {
        assert!(
          !types.contains(&5) && types.contains(&1),
          "frame {index}: {types:?}"
        );
      }
    }
  }

  #[test]
  fn bad_inputs_are_refused() {
    assert!(X264::open(63, 48, 30, 23, 23, "veryfast").is_err());
    assert!(X264::open(64, 48, 30, 23, 23, "no such preset").is_err());
    let mut encoder = X264::open(64, 48, 30, 23, 23, "veryfast").expect("open");
    assert!(encoder.encode(&[0; 100], 64, 0, true).is_err());
    assert!(encoder.encode(&picture(64, 48, 0), 32, 0, true).is_err());
  }

  /// Throughput per preset at 1080p on this machine, to choose the recording preset.
  #[test]
  #[ignore = "measurement; run on the target machine"]
  fn preset_throughput_at_1080p() {
    let (width, height) = (1920usize, 1080usize);
    let frames: Vec<Vec<u8>> = (0..8).map(|index| picture(width, height, index)).collect();
    for preset in ["ultrafast", "superfast", "veryfast", "faster"] {
      let mut encoder = X264::open(width as u32, height as u32, 60, 23, 23, preset).expect("open");
      let started = std::time::Instant::now();
      let mut bytes = 0;
      for index in 0..120 {
        if let Some(frame) = encoder
          .encode(
            &frames[index % 8],
            width,
            index as i64 * 166_667,
            index == 0,
          )
          .expect("encode")
        {
          bytes += frame.data.len();
        }
      }
      while let Some(frame) = encoder.flush().expect("flush") {
        bytes += frame.data.len();
      }
      let elapsed = started.elapsed().as_secs_f64();
      eprintln!("{preset}: {:.1} fps, {} KiB", 120.0 / elapsed, bytes / 1024);
    }
  }
}
