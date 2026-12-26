/*
 * Copyright 2020 Google LLC
 *
 * Copyright (c) 2020, Alliance for Open Media. All rights reserved
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

#define INTER_COMPOUND
#define InterRows 2
#include "inter_unscaled.h"

#ifdef INTER_HBD
#define DiffWTDRoundAdd 32
#define DiffWTDRoundShft 10
#else
#define DiffWTDRoundAdd 8
#define DiffWTDRoundShft 8
#endif
#define DiffWTDBase 38
#define DiffWTDBits 6
#define DiffWTDMax 64

int compute_mask(int src0, int src1, int inv) {
  int m = clamp(DiffWTDBase + ((abs(src0 - src1) + DiffWTDRoundAdd) >> DiffWTDRoundShft), 0, DiffWTDMax);
  return inv ? (DiffWTDMax - m) : m;
}

int4 compute_mask4(int4 src0, int4 src1, int inv) {
  return int4(compute_mask(src0.x, src1.x, inv), compute_mask(src0.y, src1.y, inv),
              compute_mask(src0.z, src1.z, inv), compute_mask(src0.w, src1.w, inv));
}

int4 blend4(int4 src0, int4 src1, int4 m) {
  int4 result = (src0 * m + src1 * (DiffWTDMax - m)) >> DiffWTDBits;
  return clamp(((8 - InterCompoundBias) + result) >> 4, 0, InterPixelMax);
}

groupshared int2 mem[64];

bool predict(uint3 thread, out int x, out int y, out int2 m0) {
  x = 0;
  y = 0;
  m0 = int2(0, 0);
  if (thread.x >= cb_wi_count) return false;

  const uint4 pass_info = inter_resolve_pass(thread.x);
  const int w_log = (int)pass_info.z;
  const int h_log = (int)pass_info.w;
  const int subblock = (int)pass_info.x & ((1 << (w_log + h_log)) - 1);
  const int block_index = (int)pass_info.y + ((int)pass_info.x >> (w_log + h_log));
  const uint4 block = pred_blocks.Load4(block_index << 4);
  x = 4 * ((block.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
  y = 4 * (block.x >> 16) + 2 * (subblock >> w_log);

  const int plane = block.y & 3;
  const int2 dims = cb_dims[plane > 0].xy;
  const int refplane0 = ((block.y >> 2) & 7) * 3 + plane;
  const int refplane1 = ((block.y >> 14) & 7) * 3 + plane;
  const InterPrediction ref0 = inter_predict(x, y, block.z, block.y, refplane0, dims);
  const InterPrediction ref1 = inter_predict(x, y, block.w, block.y, refplane1, dims);

  const int inv = (block.y >> 17) & 1;
  InterPrediction prediction;
  [unroll] for (int i = 0; i < InterRows; ++i) {
    const int4 m = compute_mask4(ref0.row[i], ref1.row[i], inv);
    prediction.row[i] = blend4(ref0.row[i], ref1.row[i], m);
    m0.x += m.x + m.y;
    m0.y += m.z + m.w;
  }

  const int4 dst = cb_planes[plane];
  [branch] if (block.y & NoSkipFlag) {
    [unroll] for (int row = 0; row < InterRows; ++row) {
      prediction.row[row] = inter_add_residual(dst.w + x * 2 + i24(y + row) * i24(dst.z), prediction.row[row]);
    }
  }
  [unroll] for (int row = 0; row < InterRows; ++row) {
    inter_store_row(dst.y + x * InterSampleBytes + i24(y + row) * i24(dst.x), prediction.row[row]);
  }

  m0.x = (m0.x + 2) >> 2;
  m0.y = (m0.y + 2) >> 2;
  return true;
}

[numthreads(64, 1, 1)] void main(uint3 thread : SV_DispatchThreadID) {
  int x;
  int y;
  int2 m0;
  const bool active = predict(thread, x, y, m0);

  if (active) mem[thread.x & 63] = m0;
  GroupMemoryBarrierWithGroupSync();
  if (!active) return;

  if ((thread.x & 1) == 0) {
    const int2 m1 = mem[(thread.x & 63) + 1];
    const int chroma_offset = (x >> 1) * InterSampleBytes + i24(y >> 1) * i24(cb_planes[1].x);
    const uint mask = m0.x | (m0.y << 8) | (m1.x << 16) | (m1.y << 24);
    dst_frame.Store(cb_planes[1].y + chroma_offset, mask);
    dst_frame.Store(cb_planes[2].y + chroma_offset, mask);
  }
}
