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

#define InterRows 4
#ifdef RAV1G_INTER_MAIN_ROLLED
#define INTER_ROLL_VERTICAL
#endif
#include "inter_unscaled.h"

void store_hblend(RWByteAddressBuffer buf, uint addr, int4 v, int4 mask) {
#ifdef INTER_HBD
  uint2 src0 = buf.Load2(addr);
  v.x = (((src0.x >> 0) & 1023) * mask.x + v.x * (64 - mask.x) + 32) >> 6;
  v.y = (((src0.x >> 16) & 1023) * mask.y + v.y * (64 - mask.y) + 32) >> 6;
  v.z = (((src0.y >> 0) & 1023) * mask.z + v.z * (64 - mask.z) + 32) >> 6;
  v.w = (((src0.y >> 16) & 1023) * mask.w + v.w * (64 - mask.w) + 32) >> 6;
  buf.Store2(addr, uint2(v.x | (v.y << 16), v.z | (v.w << 16)));
#else
  uint src0 = buf.Load(addr);
  v.x = (((src0 >> 0) & 255) * mask.x + v.x * (64 - mask.x) + 32) >> 6;
  v.y = (((src0 >> 8) & 255) * mask.y + v.y * (64 - mask.y) + 32) >> 6;
  v.z = (((src0 >> 16) & 255) * mask.z + v.z * (64 - mask.z) + 32) >> 6;
  v.w = (((src0 >> 24) & 255) * mask.w + v.w * (64 - mask.w) + 32) >> 6;
  buf.Store(addr, v.x | (v.y << 8) | (v.z << 16) | (v.w << 24));
#endif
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
  const int y = 4 * ((block.x >> 16) + (subblock >> w_log));
  const int plane = block.y & 3;
  const int2 dims = cb_dims[plane > 0].xy;
  const int refplane = ((block.y >> 2) & 7) * 3 + plane;

  const InterPrediction prediction = inter_predict(x, y, block.z, block.y, refplane, dims);

  const int output_stride = cb_planes[plane].x;
  const int output_offset = cb_planes[plane].y + x * InterSampleBytes + y * output_stride;
  const int4 m = cb_obmc_mask[(block.y >> 17) + (subblock & ((1 << w_log) - 1))];

  store_hblend(dst_frame, output_offset + 0 * output_stride, prediction.row[0], m);
  store_hblend(dst_frame, output_offset + 1 * output_stride, prediction.row[1], m);
  store_hblend(dst_frame, output_offset + 2 * output_stride, prediction.row[2], m);
  store_hblend(dst_frame, output_offset + 3 * output_stride, prediction.row[3], m);
}
