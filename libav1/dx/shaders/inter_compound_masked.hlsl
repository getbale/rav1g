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

#define MaskBits 6
#define MaskMax 64

int4 blend4(int4 src0, int4 src1, int4 m) {
  int4 result = (src0 * m + src1 * (MaskMax - m)) >> MaskBits;
  return clamp(((8 - InterCompoundBias) + result) >> 4, 0, InterPixelMax);
}

[numthreads(64, 1, 1)] void main(uint3 thread : SV_DispatchThreadID) {
  if (thread.x >= cb_wi_count) return;

  const int w_log = cb_width_log2;
  const int h_log = cb_height_log2;
  const int subblock = thread.x & ((1 << (w_log + h_log)) - 1);
  const int block_index = cb_pass_offset + (thread.x >> (w_log + h_log));
  const uint4 block = pred_blocks.Load4(block_index << 4);
  const int x = 4 * ((block.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
  const int y = 4 * (block.x >> 16) + 2 * (subblock >> w_log);

  const int plane = block.y & 3;
  const int2 dims = cb_dims[plane > 0].xy;
  const int refplane0 = ((block.y >> 2) & 7) * 3 + plane;
  const int refplane1 = ((block.y >> 14) & 7) * 3 + plane;
  const InterPrediction ref0 = inter_predict(x, y, block.z, block.y, refplane0, dims);
  const InterPrediction ref1 = inter_predict(x, y, block.w, block.y, refplane1, dims);

  const int wedge_stride = 4 << w_log;
  const int wedge_addr = (((block.y >> 17) & 0x1fff) << 6) + 4 * low_bits(subblock, w_log) +
                         i24(2 * (subblock >> w_log)) * i24(wedge_stride);
  InterPrediction prediction;
  [unroll] for (int i = 0; i < InterRows; ++i) {
    const uint wedge = comp_mask.Load(wedge_addr + wedge_stride * i);
    const int4 m = int4((wedge >> 0) & 255u, (wedge >> 8) & 255u, (wedge >> 16) & 255u, (wedge >> 24) & 255u);
    prediction.row[i] = blend4(ref0.row[i], ref1.row[i], m);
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
}
