//! Session timing histograms and their report (timings.json), shared by every platform.
use crate::metrics::{Distribution, EncoderReport, Histogram, WriterReport};
use serde::{Deserialize, Serialize};

#[derive(Default)]
pub struct Timings {
  pub prepare: Histogram,
  pub first_frame: Histogram,
  pub conversion_submit: Histogram,
  pub gpu_conversion: Histogram,
  pub pause: Histogram,
  pub resume: Histogram,
  pub finalize: Histogram,
  /// The Stop thumbnail: surface readback, downscale and file write.
  pub thumbnail: Histogram,
  pub gpu_disjoint: u64,
  pub gpu_samples_skipped: u64,
  pub encoder: Option<EncoderReport>,
  pub writer: Option<WriterReport>,
}
#[derive(Serialize, Deserialize)]
pub struct TimingReport {
  pub prepare: Distribution,
  pub first_frame: Distribution,
  pub conversion_submit: Distribution,
  pub gpu_conversion: Distribution,
  pub pause: Distribution,
  pub resume: Distribution,
  pub finalize: Distribution,
  #[serde(default)]
  pub thumbnail: Distribution,
  pub gpu_disjoint: u64,
  pub gpu_samples_skipped: u64,
  #[serde(default)]
  pub encoder: Option<EncoderReport>,
  #[serde(default)]
  pub writer: Option<WriterReport>,
}
impl Timings {
  pub fn report(&self) -> TimingReport {
    TimingReport {
      prepare: self.prepare.summary(),
      first_frame: self.first_frame.summary(),
      conversion_submit: self.conversion_submit.summary(),
      gpu_conversion: self.gpu_conversion.summary(),
      pause: self.pause.summary(),
      resume: self.resume.summary(),
      finalize: self.finalize.summary(),
      thumbnail: self.thumbnail.summary(),
      gpu_disjoint: self.gpu_disjoint,
      gpu_samples_skipped: self.gpu_samples_skipped,
      encoder: self.encoder,
      writer: self.writer,
    }
  }
}
