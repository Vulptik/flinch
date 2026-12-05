//! Fixed endpoint identity and physical/mix/client format provenance, queried without starting audio.
use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
  #[default]
  PcmInteger,
  PcmFloat,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AudioSourceInfo {
  pub device_id: String,
  pub device_rate: u32,
  pub mix_rate: u32,
  pub mix_channels: u16,
  pub mix_bits: u16,
  pub mix_valid_bits: u16,
  pub mix_format_tag: u16,
  pub mix_channel_mask: u32,
  pub mix_encoding: Encoding,
  pub client_rate: u32,
  pub client_channels: u16,
  pub client_bits: u16,
  pub packet_capacity_frames: u32,
  #[serde(default)]
  pub timestamp_mode: String,
  #[serde(default)]
  pub packet_position_rate: u32,
}
