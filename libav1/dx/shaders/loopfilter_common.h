/*
 * Copyright 2020 Google LLC
 *
 */

/*
 * Copyright (c) 2020, Alliance for Open Media. All rights reserved
 *
 * This source code is subject to the terms of the BSD 2 Clause License and
 * the Alliance for Open Media Patent License 1.0. If the BSD 2 Clause License
 * was not distributed with this source code in the LICENSE file, you can
 * obtain it at www.aomedia.org/license/software. If the Alliance for Open
 * Media Patent License 1.0 was not distributed with this source code in the
 * PATENTS file, you can obtain it at www.aomedia.org/license/patent.
 */

// The including shader defines LfSampleBits, the bits of a sample in the frame (8 or 16), and LfLimitShift, by how
// many bits the limits of AV1 7.14.6 are scaled up for the bit depth.
#define LfSampleBytes (LfSampleBits / 8)
#define LfPixelGray (128 << LfLimitShift)
#define LfSignedMin (-LfPixelGray)
#define LfSignedMax (LfPixelGray - 1)
#define LfFlatThreshold (1 << LfLimitShift)

RWByteAddressBuffer dst_frame : register(u0);
ByteAddressBuffer lf_blocks : register(t0);

cbuffer LoopfilterData : register(b0) {
  int4 cb_planes[3];
  int4 cb_limits[64];
};

cbuffer LoopfilterSRT : register(b1) {
  uint cb_wicount;
  uint cb_plane;
  uint cb_offset_base;
  uint cb_block_cols;
  uint cb_block_id_offset;
};

// Keep the type and the unscaled AV1 thresholds in one word. The inside limit is at most 63,
// the macroblock limit at most 193, and the HEV threshold at most 3.
// Without a branch around the load: the shader waits for all loads of its edges at once.
uint prepare_lf_edge(uint edge) {
  const uint level = edge & 63;
  const int4 limits = cb_limits[level];
  return level == 0 ? 0 : ((edge >> 6) & 3) | (limits.x << 2) | (limits.y << 8) | (limits.z << 16);
}

int4 lf_edge_limits(uint edge) {
  return int4((edge >> 2) & 63, (edge >> 8) & 255, edge >> 16, 0) << LfLimitShift;
}

// The samples across an edge, p0.x first and q1.w last: the edge is between p1.w and q0.x.
struct LfSamples {
  int4 p0, p1, q0, q1;
};

// Filters them (AV1 7.14.6) and returns how many have new values on each side of the edge: none, 2, 3 or 6.
uint filter_lf_samples(inout LfSamples samples, int4 limits, uint type) {
  const int4 p0 = samples.p0;
  const int4 p1 = samples.p1;
  const int4 q0 = samples.q0;
  const int4 q1 = samples.q1;

  int mask = abs(p1.z - p1.w) <= limits.x && abs(q0.x - q0.y) <= limits.x &&
             abs(p1.w - q0.x) * 2 + (abs(p1.z - q0.y) >> 1) <= limits.y;
  mask &= (abs(p1.y - p1.z) <= limits.x && abs(q0.y - q0.z) <= limits.x) | (type == 0);
  mask &= (abs(p1.x - p1.y) <= limits.x && abs(q0.z - q0.w) <= limits.x) | (type <= 1);

  if (!mask) return 0;

  const int t = LfFlatThreshold;
  const bool flat_uv = abs(p1.y - p1.w) <= t && abs(p1.z - p1.w) <= t &&
                       abs(q0.y - q0.x) <= t && abs(q0.z - q0.x) <= t;
  // The last term is abs(q0.x - q0.w), not abs(q0.w - q0.x). In the vertical filter of 10 bits q0.x and q0.y are the
  // halves of one word, q0.z and q0.w those of the next. With q0.w - q0.x here and q0.y - q0.z in the mask above, the
  // bytecode DXC writes has (w >> 16) - (z & 0xffff) and (z >> 16) - (w & 0xffff), and the console's compile of that
  // DXIL computed the second in place of the first: flat came out as if this term were abs(q0.y - q0.z) <= t, on the
  // luma edges of 8 and 14 taps (docs/gpu-av1-decoder.md, "DXC experiment"). The p side has the low half first
  // (p1.x - p1.w, with p1.y - p1.z in the mask), which the console computes as written; this is the same form.
  const bool flat = flat_uv && abs(p1.x - p1.w) <= t && abs(q0.x - q0.w) <= t;
  const bool flat2 = abs(p0.y - p1.w) <= t && abs(p0.z - p1.w) <= t && abs(p0.w - p1.w) <= t &&
                     abs(q1.x - q0.x) <= t && abs(q1.y - q0.x) <= t && abs(q1.z - q0.x) <= t;

  if (type == 3 && flat && flat2) {
    samples.p0.z = (p0.y * 7 + p0.z * 2 + p0.w * 2 + p1.x + p1.y + p1.z + p1.w + q0.x + 8) >> 4;
    samples.p0.w = (p0.y * 5 + p0.z * 2 + p0.w * 2 + p1.x * 2 + p1.y + p1.z + p1.w + q0.x + q0.y + 8) >> 4;
    samples.p1.x = (p0.y * 4 + p0.z + p0.w * 2 + p1.x * 2 + p1.y * 2 + p1.z + p1.w + q0.x + q0.y + q0.z + 8) >> 4;
    samples.p1.y = (p0.y * 3 + p0.z + p0.w + p1.x * 2 + p1.y * 2 + p1.z * 2 + p1.w +
                    q0.x + q0.y + q0.z + q0.w + 8) >> 4;
    samples.p1.z = (p0.y * 2 + p0.z + p0.w + p1.x + p1.y * 2 + p1.z * 2 + p1.w * 2 +
                    q0.x + q0.y + q0.z + q0.w + q1.x + 8) >> 4;
    samples.p1.w = (p0.y + p0.z + p0.w + p1.x + p1.y + p1.z * 2 + p1.w * 2 +
                    q0.x * 2 + q0.y + q0.z + q0.w + q1.x + q1.y + 8) >> 4;
#if LfSampleBits == 8
    // Keep the paired-read workaround in the 8-bit legacy shader's 14-tap sum.
    samples.q0.x = (p1.x + p1.y + p1.z + p1.w * 2 + q0.x * 2 + q0.y * 2 + q0.z + q0.w +
                    q1.x + q1.y + q1.z + p0.z + p0.w + 8) >> 4;
#else
    samples.q0.x = (p0.z + p0.w + p1.x + p1.y + p1.z + p1.w * 2 + q0.x * 2 + q0.y * 2 +
                    q0.z + q0.w + q1.x + q1.y + q1.z + 8) >> 4;
#endif
    samples.q0.y = (p0.w + p1.x + p1.y + p1.z + p1.w + q0.x * 2 + q0.y * 2 +
                    q0.z * 2 + q0.w + q1.x + q1.y + q1.z * 2 + 8) >> 4;
    samples.q0.z = (p1.x + p1.y + p1.z + p1.w + q0.x + q0.y * 2 + q0.z * 2 +
                    q0.w * 2 + q1.x + q1.y + q1.z * 3 + 8) >> 4;
    samples.q0.w = (p1.y + p1.z + p1.w + q0.x + q0.y + q0.z * 2 + q0.w * 2 + q1.x * 2 + q1.y + q1.z * 4 + 8) >> 4;
    samples.q1.x = (p1.z + p1.w + q0.x + q0.y + q0.z + q0.w * 2 + q1.x * 2 + q1.y * 2 + q1.z * 5 + 8) >> 4;
    samples.q1.y = (p1.w + q0.x + q0.y + q0.z + q0.w + q1.x * 2 + q1.y * 2 + q1.z * 7 + 8) >> 4;
    return 6;
  }
  if (type >= 2 && flat) {
    int v = p1.x * 3 + p1.y + p1.z + p1.w + q0.x;
    samples.p1.y = (v + p1.y + 4) >> 3;
    v += -p1.x + q0.y;
    samples.p1.z = (v + p1.z + 4) >> 3;
    v += -p1.x + q0.z;
    samples.p1.w = (v + p1.w + 4) >> 3;
    v += -p1.x + q0.w;
    samples.q0.x = (v + q0.x + 4) >> 3;
    v += -p1.y + q0.w;
    samples.q0.y = (v + q0.y + 4) >> 3;
    v += -p1.z + q0.w;
    samples.q0.z = (v + q0.z + 4) >> 3;
    return 3;
  }
  if (type == 1 && flat_uv) {
    // 5-tap filter [1, 2, 2, 2, 1]
    samples.p1.z = (p1.y * 3 + p1.z * 2 + p1.w * 2 + q0.x + 4) >> 3;
    samples.p1.w = (p1.y + p1.z * 2 + p1.w * 2 + q0.x * 2 + q0.y + 4) >> 3;
    samples.q0.x = (p1.z + p1.w * 2 + q0.x * 2 + q0.y * 2 + q0.z + 4) >> 3;
    samples.q0.y = (p1.w + q0.x * 2 + q0.y * 2 + q0.z * 3 + 4) >> 3;
    return 2;
  }

  uint hev = (abs(p1.w - p1.z) > limits.z || abs(q0.x - q0.y) > limits.z) ? 0xffffffff : 0;
  int ps1 = p1.z - LfPixelGray;
  int ps0 = p1.w - LfPixelGray;
  int qs0 = q0.x - LfPixelGray;
  int qs1 = q0.y - LfPixelGray;

  int f0 = clamp(ps1 - qs1, LfSignedMin, LfSignedMax) & hev;
#if LfSampleBits == 8
  f0 = clamp(f0 + 3 * (qs0 - ps0), -128, 124);
  int f1 = min(f0 + 4, 127) >> 3;
  int f2 = (f0 + 3) >> 3;
#else
  f0 = clamp(f0 + 3 * (qs0 - ps0), LfSignedMin, LfSignedMax);
  int f1 = clamp(f0 + 4, LfSignedMin, LfSignedMax) >> 3;
  int f2 = clamp(f0 + 3, LfSignedMin, LfSignedMax) >> 3;
#endif

  samples.p1.w = clamp(ps0 + f2, LfSignedMin, LfSignedMax) + LfPixelGray;
  samples.q0.x = (clamp(qs0 - f1, LfSignedMin, LfSignedMax) + LfPixelGray);

  f0 = ((f1 + 1) >> 1) & (~hev);

  samples.p1.z = clamp(ps1 + f0, LfSignedMin, LfSignedMax) + LfPixelGray;
  samples.q0.y = clamp(qs1 - f0, LfSignedMin, LfSignedMax) + LfPixelGray;
  return 2;
}
