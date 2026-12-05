/* A narrow C ABI over x264 for the Linux software encoder, so Rust never mirrors x264_param_t
 * (whose layout changes with X264_BUILD). Settings follow the engine's common encoder rules:
 * H.264 High profile, constant QP, no B frames, no lookahead, an IDR only when the caller forces
 * one, NV12 input and limited-range BT.709 signalling. Output is Annex B with SPS and PPS repeated
 * on every IDR, as the Windows encoders deliver it. */
#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "x264.h"

typedef struct flinch_x264 {
  x264_t *encoder;
  x264_picture_t input;
  int width;
  int height;
  uint8_t *headers;
  int headers_size;
} flinch_x264;

enum {
  FLINCH_X264_OK = 0,
  FLINCH_X264_ARGUMENT = -1,
  FLINCH_X264_MEMORY = -2,
  FLINCH_X264_PARAMETERS = -3,
  FLINCH_X264_OPEN = -4,
  FLINCH_X264_HEADERS = -5,
  FLINCH_X264_ENCODE = -6,
};

int flinch_x264_build(void) { return X264_BUILD; }

int flinch_x264_open(int width, int height, int fps, int qp_i, int qp_p, int keyint,
                     const char *preset, flinch_x264 **out) {
  if (!out || width <= 0 || height <= 0 || (width & 1) || (height & 1) || fps <= 0 || qp_i < 0 ||
      qp_i > 51 || qp_p < 0 || qp_p > 51 || keyint <= 0 || !preset)
    return FLINCH_X264_ARGUMENT;
  *out = NULL;
  x264_param_t param;
  if (x264_param_default_preset(&param, preset, "zerolatency") < 0)
    return FLINCH_X264_PARAMETERS;
  param.i_csp = X264_CSP_NV12;
  param.i_width = width;
  param.i_height = height;
  param.i_fps_num = (uint32_t)fps;
  param.i_fps_den = 1;
  param.i_timebase_num = 1;
  param.i_timebase_den = 10000000; /* 100 ns, the engine's media clock */
  param.b_vfr_input = 0;
  param.i_bframe = 0;
  param.rc.i_lookahead = 0;
  param.i_sync_lookahead = 0;
  param.i_keyint_max = keyint;
  param.i_scenecut_threshold = 0;
  param.rc.i_rc_method = X264_RC_CQP;
  param.rc.i_qp_constant = qp_p;
  /* x264 derives the I-frame QP as the P QP less 6 * log2(ip_factor). */
  param.rc.f_ip_factor = powf(2.0f, (float)(qp_p - qp_i) / 6.0f);
  param.vui.b_fullrange = 0;
  param.vui.i_colorprim = 1; /* BT.709 */
  param.vui.i_transfer = 1;
  param.vui.i_colmatrix = 1;
  param.b_annexb = 1;
  param.b_repeat_headers = 1;
  param.i_log_level = X264_LOG_ERROR;
  if (x264_param_apply_profile(&param, "high") < 0)
    return FLINCH_X264_PARAMETERS;
  flinch_x264 *self = calloc(1, sizeof *self);
  if (!self)
    return FLINCH_X264_MEMORY;
  self->width = width;
  self->height = height;
  self->encoder = x264_encoder_open(&param);
  if (!self->encoder) {
    free(self);
    return FLINCH_X264_OPEN;
  }
  x264_picture_init(&self->input);
  self->input.img.i_csp = X264_CSP_NV12;
  self->input.img.i_plane = 2;
  x264_nal_t *nals = NULL;
  int count = 0;
  int size = x264_encoder_headers(self->encoder, &nals, &count);
  if (size <= 0 || !nals) {
    x264_encoder_close(self->encoder);
    free(self);
    return FLINCH_X264_HEADERS;
  }
  /* The decoder configuration needs SPS and PPS only; the version SEI rides on the first frame. */
  int wanted = 0;
  for (int i = 0; i < count; i++)
    if (nals[i].i_type == NAL_SPS || nals[i].i_type == NAL_PPS)
      wanted += nals[i].i_payload;
  self->headers = malloc((size_t)wanted);
  if (!self->headers) {
    x264_encoder_close(self->encoder);
    free(self);
    return FLINCH_X264_MEMORY;
  }
  for (int i = 0; i < count; i++)
    if (nals[i].i_type == NAL_SPS || nals[i].i_type == NAL_PPS) {
      memcpy(self->headers + self->headers_size, nals[i].p_payload, (size_t)nals[i].i_payload);
      self->headers_size += nals[i].i_payload;
    }
  *out = self;
  return FLINCH_X264_OK;
}

int flinch_x264_headers(const flinch_x264 *self, const uint8_t **data, int *size) {
  if (!self || !data || !size)
    return FLINCH_X264_ARGUMENT;
  *data = self->headers;
  *size = self->headers_size;
  return FLINCH_X264_OK;
}

/* Encodes one NV12 picture, or drains a delayed one when `luma` is NULL. `*size` is 0 when no
 * frame came out. The output stays valid until the next call on this encoder. */
int flinch_x264_encode(flinch_x264 *self, const uint8_t *luma, int luma_stride,
                       const uint8_t *chroma, int chroma_stride, int64_t pts, int keyframe,
                       const uint8_t **data, int *size, int64_t *out_pts, int *out_keyframe) {
  if (!self || !data || !size || !out_pts || !out_keyframe)
    return FLINCH_X264_ARGUMENT;
  *data = NULL;
  *size = 0;
  x264_nal_t *nals = NULL;
  int count = 0;
  x264_picture_t output;
  int encoded;
  if (luma) {
    if (!chroma || luma_stride < self->width || chroma_stride < self->width)
      return FLINCH_X264_ARGUMENT;
    self->input.img.plane[0] = (uint8_t *)luma;
    self->input.img.i_stride[0] = luma_stride;
    self->input.img.plane[1] = (uint8_t *)chroma;
    self->input.img.i_stride[1] = chroma_stride;
    self->input.i_pts = pts;
    self->input.i_type = keyframe ? X264_TYPE_IDR : X264_TYPE_AUTO;
    encoded = x264_encoder_encode(self->encoder, &nals, &count, &self->input, &output);
  } else {
    encoded = x264_encoder_encode(self->encoder, &nals, &count, NULL, &output);
  }
  if (encoded < 0)
    return FLINCH_X264_ENCODE;
  if (encoded > 0 && nals && count > 0) {
    /* x264 guarantees one frame's NAL payloads are sequential in memory. */
    *data = nals[0].p_payload;
    *size = encoded;
    *out_pts = output.i_pts;
    *out_keyframe = output.b_keyframe;
  }
  return FLINCH_X264_OK;
}

int flinch_x264_delayed(const flinch_x264 *self) {
  return self ? x264_encoder_delayed_frames(self->encoder) : 0;
}

void flinch_x264_close(flinch_x264 *self) {
  if (!self)
    return;
  x264_encoder_close(self->encoder);
  free(self->headers);
  free(self);
}
