/*
 * Copyright 2020 Google LLC
 *
 * Copyright (c) 2020, Alliance for Open Media. All rights reserved
 *
 * This source code is subject to the terms of the BSD 2 Clause License and
 * the Alliance for Open Media Patent License 1.0. If the BSD 2 Clause License
 * was not distributed with this source code in the LICENSE file, you can
 * obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can
 * obtain it at www.aomedia.org/license/patent.
 */

#include "inter_common.h"

#define SubblockW 4
#define SubblockH 4
#define VertBits 11
#define VertSumAdd ((1 << 21) + (1 << (VertBits - 1)))
#define VertSub ((1 << (10 - 1)) + (1 << 10))
#define PixelMax 1023

int warp_vert_col(int s0, int s1, int s2, int s3, int s4, int s5, int s6, int s7, int sy) {
  const int filter_addr = WarpFilterSize * (((sy + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset);
  const int4 filter0 = i24((int4)warp_filter.Load4(filter_addr));
  const int4 filter1 = i24((int4)warp_filter.Load4(filter_addr + 16));
  const int sum = i24(s0) * filter0.x + i24(s1) * filter0.y + i24(s2) * filter0.z + i24(s3) * filter0.w +
                  i24(s4) * filter1.x + i24(s5) * filter1.y + i24(s6) * filter1.z + i24(s7) * filter1.w;
  return clamp((int)(((sum + VertSumAdd) >> VertBits) - VertSub), 0, PixelMax);
}

[numthreads(64, 1, 1)] void main(uint3 thread : SV_DispatchThreadID) {
  if (thread.x >= cb_wi_count) return;

  const uint4 pass_info = inter_resolve_pass(thread.x);
  const int w_log = (int)pass_info.z;
  const int h_log = (int)pass_info.w;
  const int subblock = (int)pass_info.x & ((1 << (w_log + h_log)) - 1);

  const int offset = ((int)pass_info.y + ((int)pass_info.x >> (w_log + h_log))) * WarpBlockSize;
  const uint4 info0 = warp_blocks.Load4(offset);
  const int4 info1 = warp_blocks.Load4(offset + 16);
  const int4 info2 = warp_blocks.Load4(offset + 32);

  int x = SubblockW * ((info0.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
  const int y = SubblockH * ((info0.x >> 16) + (subblock >> w_log));

  const int plane = info0.y & 3;
  const int subsampling = plane > 0;
  const int refplane = ((info0.y >> 2) & 7) * 3 + plane;
  const int2 dims = int2(cb_refplanes[refplane].z, cb_refplanes[refplane].w);
  const int noskip = info0.y & NoSkipFlag;

  const int src_x = ((x & (~7)) + 4) << subsampling;
  const int src_y = ((y & (~7)) + 4) << subsampling;
  const int dst_x = info1.x * src_x + info1.y * src_y + (int)info0.z;
  const int dst_y = info1.z * src_x + info1.w * src_y + (int)info0.w;
  const int x4 = dst_x >> subsampling;
  const int y4 = dst_y >> subsampling;

  const int ix4 = clamp((x4 >> WarpPrecBits) - 7 + (x & 7), -11, dims.x) << 1;
  const int iy4 = (y4 >> WarpPrecBits) - 7 + (y & 7);

  int sx4 = x4 & ((1 << WarpPrecBits) - 1);
  int sy4 = y4 & ((1 << WarpPrecBits) - 1);

  sx4 += info2.x * (-4) + info2.y * (-4);
  sy4 += info2.w * (-4) + info2.z * (-4);

  sx4 &= ~((1 << WarpReduceBits) - 1);
  sy4 &= ~((1 << WarpReduceBits) - 1);

  sx4 += info2.y * ((y & 7) - 3) + info2.x * (x & 7);
  sy4 += info2.z * (y & 7) + info2.w * (x & 7);

  const int ref_offset = cb_refplanes[refplane].y + ix4;
  const int ref_stride = i24(cb_refplanes[refplane].x);

  const int4 rows_a = ref_offset + ref_stride * i24(clamp(iy4 + int4(0, 1, 2, 3), 0, dims.y));
  const int3 rows_b = ref_offset + ref_stride * i24(clamp(iy4 + int3(4, 5, 6), 0, dims.y));
  const int4 rows_c = ref_offset + ref_stride * i24(clamp(iy4 + int4(7, 8, 9, 10), 0, dims.y));

  // 8-row sliding window in registers (0 B LDS instead of 11,264 B thread-private groupshared).
  int4 w0 = filter_line_warp_hbd(dst_frame, rows_a.x, warp_filter, sx4 + info2.y * 0, info2.x);
  int4 w1 = filter_line_warp_hbd(dst_frame, rows_a.y, warp_filter, sx4 + info2.y * 1, info2.x);
  int4 w2 = filter_line_warp_hbd(dst_frame, rows_a.z, warp_filter, sx4 + info2.y * 2, info2.x);
  int4 w3 = filter_line_warp_hbd(dst_frame, rows_a.w, warp_filter, sx4 + info2.y * 3, info2.x);
  int4 w4 = filter_line_warp_hbd(dst_frame, rows_b.x, warp_filter, sx4 + info2.y * 4, info2.x);
  int4 w5 = filter_line_warp_hbd(dst_frame, rows_b.y, warp_filter, sx4 + info2.y * 5, info2.x);
  int4 w6 = filter_line_warp_hbd(dst_frame, rows_b.z, warp_filter, sx4 + info2.y * 6, info2.x);

  x <<= 1;
  const int output_stride = cb_planes[plane].x;
  const int output_offset = cb_planes[plane].y + x + i24(y) * i24(output_stride);
  const int res_stride = cb_planes[plane].z;
  const int res_offset = cb_planes[plane].w + x + i24(y) * i24(res_stride);

  const int tail_rows[4] = {rows_c.x, rows_c.y, rows_c.z, rows_c.w};
  [unroll] for (int l = 0; l < 4; ++l) {
    const int4 w7 = filter_line_warp_hbd(dst_frame, tail_rows[l], warp_filter, sx4 + info2.y * (7 + l), info2.x);
    const int sy = sy4 + l * info2.z;
    int4 output;
    output.x = warp_vert_col(w0.x, w1.x, w2.x, w3.x, w4.x, w5.x, w6.x, w7.x, sy + 0 * info2.w);
    output.y = warp_vert_col(w0.y, w1.y, w2.y, w3.y, w4.y, w5.y, w6.y, w7.y, sy + 1 * info2.w);
    output.z = warp_vert_col(w0.z, w1.z, w2.z, w3.z, w4.z, w5.z, w6.z, w7.z, sy + 2 * info2.w);
    output.w = warp_vert_col(w0.w, w1.w, w2.w, w3.w, w4.w, w5.w, w6.w, w7.w, sy + 3 * info2.w);

    if (noskip) {
      const int2 r = (int2)residuals.Load2(res_offset + l * res_stride);
      output.x += (r.x << 16) >> 16;
      output.y += r.x >> 16;
      output.z += (r.y << 16) >> 16;
      output.w += r.y >> 16;
      output = clamp(output, 0, PixelMax);
    }

    dst_frame.Store2(output_offset + l * output_stride,
                     uint2(output.x | (output.y << 16), output.z | (output.w << 16)));
    w0 = w1;
    w1 = w2;
    w2 = w3;
    w3 = w4;
    w4 = w5;
    w5 = w6;
    w6 = w7;
  }
}
