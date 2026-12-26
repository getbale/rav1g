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

#define DiffWTDBits 6
#define DiffWTDMax 64

int4 blend4(int4 src0, int4 src1, int4 m) {
  int4 result = (src0 * m + src1 * (DiffWTDMax - m)) >> DiffWTDBits;
  return clamp(((8 - InterCompoundBias) + result) >> 4, 0, InterPixelMax);
}

[numthreads(64, 1, 1)] void main(uint3 thread : SV_DispatchThreadID) {
  if (thread.x >= cb_wi_count) return;

  const uint4 pass_info = inter_resolve_pass(thread.x);
  const int w_log = (int)pass_info.z;
  const int h_log = (int)pass_info.w;
  const int subblock = (int)pass_info.x & ((1 << (w_log + h_log)) - 1);
  const int block_index = (int)pass_info.y + ((int)pass_info.x >> (w_log + h_log));
  const uint4 block = pred_blocks.Load4(block_index << 4);
  const int x = 4 * ((block.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
  const int y = 4 * (block.x >> 16) + 2 * (subblock >> w_log);

  const int plane = block.y & 3;
  const int2 dims = cb_dims[plane > 0].xy;
  const int refplane0 = ((block.y >> 2) & 7) * 3 + plane;
  const int refplane1 = ((block.y >> 14) & 7) * 3 + plane;
  const InterPrediction ref0 = inter_predict(x, y, block.z, block.y, refplane0, dims);
  const InterPrediction ref1 = inter_predict(x, y, block.w, block.y, refplane1, dims);

  const int4 dst = cb_planes[plane];
  const int output_offset = dst.y + x * InterSampleBytes + i24(y) * i24(dst.x);
  InterPrediction prediction;
  [unroll] for (int i = 0; i < InterRows; ++i) {
    const uint mask = dst_frame.Load(output_offset + i * dst.x);
    const int4 m = int4((mask >> 0) & 255u, (mask >> 8) & 255u, (mask >> 16) & 255u, (mask >> 24) & 255u);
    prediction.row[i] = blend4(ref0.row[i], ref1.row[i], m);
  }

  [branch] if (block.y & NoSkipFlag) {
    [unroll] for (int row = 0; row < InterRows; ++row) {
      prediction.row[row] = inter_add_residual(dst.w + x * 2 + i24(y + row) * i24(dst.z), prediction.row[row]);
    }
  }
  [unroll] for (int row = 0; row < InterRows; ++row) {
    inter_store_row(output_offset + row * dst.x, prediction.row[row]);
  }
}
