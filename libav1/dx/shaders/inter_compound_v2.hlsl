/*
 * Copyright 2020 Google LLC
 *
 * Copyright (c) 2020, Alliance for Open Media. All rights reserved
 *
 * This source code is subject to the terms of the BSD 2 Clause License and
 * the Alliance for Open Media Patent License 1.0. If the BSD 2 Clause License
 * was not distributed with this source code in the LICENSE file, you can
 * obtain it at www.aomedia.org/license/software. If the Alliance for Open
 * Media Patent License 1.0 was not distributed with this source code in the
 * PATENTS file, you can obtain it at www.aomedia.org/license/patent.
 */

#define INTER_COMPOUND
#ifdef RAV1G_COMPOUND_4X4
#define InterRows 4
#define INTER_ROLL_VERTICAL
#else
#define InterRows 2
#endif
#include "inter_unscaled.h"

#ifdef RAV1G_COMPOUND_4X4
int4 unpack_u16x4(uint2 p) {
  return int4(int(p.x & 0xffffu), int(p.x >> 16), int(p.y & 0xffffu), int(p.y >> 16));
}
#endif

// 4x2 output per lane (or 4x4 with rolled reference/vertical loops under RAV1G_COMPOUND_4X4).
[numthreads(64, 1, 1)] void main(uint3 thread : SV_DispatchThreadID) {
  if (thread.x >= cb_wi_count) return;

  const uint4 pass_info = inter_resolve_pass(thread.x);
  const int w_log = (int)pass_info.z;
  const int h_log = (int)pass_info.w;
  const int subblock = (int)pass_info.x & ((1 << (w_log + h_log)) - 1);
  const int block_index = (int)pass_info.y + ((int)pass_info.x >> (w_log + h_log));
  const uint4 block = pred_blocks.Load4(block_index << 4);
  const int x = 4 * ((block.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
#ifdef RAV1G_COMPOUND_4X4
  const int y = 4 * ((block.x >> 16) + (subblock >> w_log));
#else
  const int y = 4 * (block.x >> 16) + 2 * (subblock >> w_log);
#endif
  const int plane = block.y & 3;
  const int2 dims = cb_dims[plane > 0].xy;
  const int refplane0 = ((block.y >> 2) & 7) * 3 + plane;
  const int refplane1 = ((block.y >> 14) & 7) * 3 + plane;

  // Both average (8,8) and distance weights use the original two blend
  // shifts. Keep all four fractional bits until after weighting.
  const int weight0 = (block.y >> 17) & 15;
  const int weight1 = (block.y >> 21) & 15;
  InterPrediction prediction;
#ifdef RAV1G_COMPOUND_4X4
  uint2 r0p0 = uint2(0, 0), r0p1 = uint2(0, 0), r0p2 = uint2(0, 0), r0p3 = uint2(0, 0);
  InterPrediction ref1;
  [loop] for (int ref_i = 0; ref_i < 2; ++ref_i) {
    const int mv = (ref_i == 0) ? (int)block.z : (int)block.w;
    const int rp = (ref_i == 0) ? refplane0 : refplane1;
    const InterPrediction p = inter_predict(x, y, mv, block.y, rp, dims);
    if (ref_i == 0) {
      r0p0 = uint2((uint)p.row[0].x | ((uint)p.row[0].y << 16), (uint)p.row[0].z | ((uint)p.row[0].w << 16));
      r0p1 = uint2((uint)p.row[1].x | ((uint)p.row[1].y << 16), (uint)p.row[1].z | ((uint)p.row[1].w << 16));
      r0p2 = uint2((uint)p.row[2].x | ((uint)p.row[2].y << 16), (uint)p.row[2].z | ((uint)p.row[2].w << 16));
      r0p3 = uint2((uint)p.row[3].x | ((uint)p.row[3].y << 16), (uint)p.row[3].z | ((uint)p.row[3].w << 16));
    } else {
      ref1 = p;
    }
  }
  prediction.row[0] = clamp(((8 - InterCompoundBias) + ((unpack_u16x4(r0p0) * weight0 + ref1.row[0] * weight1) >> 4)) >> 4, 0, InterPixelMax);
  prediction.row[1] = clamp(((8 - InterCompoundBias) + ((unpack_u16x4(r0p1) * weight0 + ref1.row[1] * weight1) >> 4)) >> 4, 0, InterPixelMax);
  prediction.row[2] = clamp(((8 - InterCompoundBias) + ((unpack_u16x4(r0p2) * weight0 + ref1.row[2] * weight1) >> 4)) >> 4, 0, InterPixelMax);
  prediction.row[3] = clamp(((8 - InterCompoundBias) + ((unpack_u16x4(r0p3) * weight0 + ref1.row[3] * weight1) >> 4)) >> 4, 0, InterPixelMax);
#else
  const InterPrediction ref0 = inter_predict(x, y, block.z, block.y, refplane0, dims);
  const InterPrediction ref1 = inter_predict(x, y, block.w, block.y, refplane1, dims);
  [unroll] for (int i = 0; i < InterRows; ++i) {
    const int4 weighted = (ref0.row[i] * weight0 + ref1.row[i] * weight1) >> 4;
    prediction.row[i] = clamp(((8 - InterCompoundBias) + weighted) >> 4, 0, InterPixelMax);
  }
#endif

  const int4 dst = cb_planes[plane];
  [branch] if (block.y & NoSkipFlag) {
    [unroll] for (int row = 0; row < InterRows; ++row) {
      prediction.row[row] = inter_add_residual(dst.w + x * 2 + (y + row) * dst.z, prediction.row[row]);
    }
  }
  [unroll] for (int row = 0; row < InterRows; ++row) {
    inter_store_row(dst.y + x * InterSampleBytes + (y + row) * dst.x, prediction.row[row]);
  }
}
