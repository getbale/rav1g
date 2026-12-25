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

#include "inter_common.h"

#define SubblockW 4
#define SubblockH 4
#define VertBits 11
#define VertSumAdd ((1 << 21) + (1 << (VertBits - 1)))
#define VertSub ((1 << (10 - 1)) + (1 << 10))
#define PixelMax 1023

groupshared uint2 mem[11 * 64];

uint2 pack_warp4(int4 v) { return uint2((uint)v.x | ((uint)v.y << 16), (uint)v.z | ((uint)v.w << 16)); }

[numthreads(64, 1, 1)] void main(uint3 thread
                                 : SV_DispatchThreadID) {
  if (thread.x >= cb_wi_count) return;

  const int w_log = cb_width_log2;
  const int h_log = cb_height_log2;
  const int subblock = thread.x & ((1 << (w_log + h_log)) - 1);

  const int offset = (cb_pass_offset + (thread.x >> (w_log + h_log))) * WarpBlockSize;
  uint4 info0 = warp_blocks.Load4(offset);
  int4 info1 = warp_blocks.Load4(offset + 16);
  int4 info2 = warp_blocks.Load4(offset + 32);
  // struct
  //{
  //    uint pos;
  //    uint flags;
  //    int mat[6];
  //    int alpha;
  //    int beta;
  //    int delta;
  //    int gamma;
  //};

  int x = SubblockW * ((info0.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
  int y = SubblockH * ((info0.x >> 16) + (subblock >> w_log));

  const int plane = info0.y & 3;
  const int subsampling = plane > 0;
  // The reference of the block and its size: a frame can have references of different sizes (reference
  // scaling, spatial layers), and a warped block always has a reference of the frame's own size. (This
  // was cb_dims, the size of reference 0, whatever the block's reference.)
  const int refplane = ((info0.y >> 2) & 7) * 3 + plane;
  const int2 dims = int2(cb_refplanes[refplane].z, cb_refplanes[refplane].w);
  const int noskip = info0.y & NoSkipFlag;

  const int src_x = ((x & (~7)) + 4) << subsampling;
  const int src_y = ((y & (~7)) + 4) << subsampling;
  const int dst_x = info1.x * src_x + info1.y * src_y + (int)info0.z;
  const int dst_y = info1.z * src_x + info1.w * src_y + (int)info0.w;
  const int x4 = dst_x >> subsampling;
  const int y4 = dst_y >> subsampling;

  int ix4 = clamp((x4 >> WarpPrecBits) - 7 + (x & 7), -11, dims.x) << 1;
  int iy4 = (y4 >> WarpPrecBits) - 7 + (y & 7);

  int sx4 = x4 & ((1 << WarpPrecBits) - 1);
  int sy4 = y4 & ((1 << WarpPrecBits) - 1);

  sx4 += info2.x * (-4) + info2.y * (-4);
  sy4 += info2.w * (-4) + info2.z * (-4);

  sx4 &= ~((1 << WarpReduceBits) - 1);
  sy4 &= ~((1 << WarpReduceBits) - 1);

  sx4 += info2.y * ((y & 7) - 3) + info2.x * (x & 7);
  sy4 += info2.z * (y & 7) + info2.w * (x & 7);

  int ref_offset = cb_refplanes[refplane].y + ix4;
  int ref_stride = i24(cb_refplanes[refplane].x);

  // The addresses of the eleven reference rows, ref_offset + ref_stride * clamp(iy4 + k, 0, dims.y), as
  // three vectors of rows 0..3, 4..6 and 7..10. Written row by row in the calls below, FXC put rows 9
  // and 10 last and alone, and wrote their two addresses over the two values they are made of, which
  // end there (imad r1.yz, cb0[r1.y + 3].xxxx, r4.yyzy, r1.zzzz), after the earlier rows had read both:
  // the pair that testing/dxbc_scan/scan.py refuses (docs/gpu-av1-decoder.md, "A paired read before an
  // overlapping in-place write"). A last vector of four does not fit over them. The values are the same.
  const int4 rows_a = ref_offset + ref_stride * i24(clamp(iy4 + int4(0, 1, 2, 3), 0, dims.y));
  const int3 rows_b = ref_offset + ref_stride * i24(clamp(iy4 + int3(4, 5, 6), 0, dims.y));
  const int4 rows_c = ref_offset + ref_stride * i24(clamp(iy4 + int4(7, 8, 9, 10), 0, dims.y));

  int local_ofs = (thread.x & 63) * 11;
  mem[local_ofs + 0] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_a.x, warp_filter,
                                                       sx4 + info2.y * 0, info2.x));
  mem[local_ofs + 1] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_a.y, warp_filter,
                                                       sx4 + info2.y * 1, info2.x));
  mem[local_ofs + 2] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_a.z, warp_filter,
                                                       sx4 + info2.y * 2, info2.x));
  mem[local_ofs + 3] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_a.w, warp_filter,
                                                       sx4 + info2.y * 3, info2.x));
  mem[local_ofs + 4] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_b.x, warp_filter,
                                                       sx4 + info2.y * 4, info2.x));
  mem[local_ofs + 5] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_b.y, warp_filter,
                                                       sx4 + info2.y * 5, info2.x));
  mem[local_ofs + 6] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_b.z, warp_filter,
                                                       sx4 + info2.y * 6, info2.x));
  mem[local_ofs + 7] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_c.x, warp_filter,
                                                       sx4 + info2.y * 7, info2.x));
  mem[local_ofs + 8] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_c.y, warp_filter,
                                                       sx4 + info2.y * 8, info2.x));
  mem[local_ofs + 9] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_c.z, warp_filter,
                                                       sx4 + info2.y * 9, info2.x));
  mem[local_ofs + 10] = pack_warp4(filter_line_warp_hbd(dst_frame, rows_c.w,
                                                        warp_filter, sx4 + info2.y * 10, info2.x));

  x <<= 1;
  const int output_stride = cb_planes[plane].x;
  const int output_offset = cb_planes[plane].y + x + y * output_stride;
  const int res_stride = cb_planes[plane].z;
  const int res_offset = cb_planes[plane].w + x + y * res_stride;
  for (int l = 0; l < 4; ++l) {
    int4 output;
    int sy = sy4 + l * info2.z;

    int filter_addr;
    int4 filter0, filter1;

    filter_addr = WarpFilterSize * (((sy + 0 * info2.w + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset);
    filter0 = i24((int4)warp_filter.Load4(filter_addr));
    filter1 = i24((int4)warp_filter.Load4(filter_addr + 16));
    output.x = i24((int)((mem[local_ofs + l + 0].x << 16) >> 16)) * filter0.x +
               i24((int)((mem[local_ofs + l + 1].x << 16) >> 16)) * filter0.y +
               i24((int)((mem[local_ofs + l + 2].x << 16) >> 16)) * filter0.z +
               i24((int)((mem[local_ofs + l + 3].x << 16) >> 16)) * filter0.w +
               i24((int)((mem[local_ofs + l + 4].x << 16) >> 16)) * filter1.x +
               i24((int)((mem[local_ofs + l + 5].x << 16) >> 16)) * filter1.y +
               i24((int)((mem[local_ofs + l + 6].x << 16) >> 16)) * filter1.z +
               i24((int)((mem[local_ofs + l + 7].x << 16) >> 16)) * filter1.w;

    filter_addr = WarpFilterSize * (((sy + 1 * info2.w + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset);
    filter0 = i24((int4)warp_filter.Load4(filter_addr));
    filter1 = i24((int4)warp_filter.Load4(filter_addr + 16));
    output.y = i24((int)(mem[local_ofs + l + 0].x >> 16)) * filter0.x +
               i24((int)(mem[local_ofs + l + 1].x >> 16)) * filter0.y +
               i24((int)(mem[local_ofs + l + 2].x >> 16)) * filter0.z +
               i24((int)(mem[local_ofs + l + 3].x >> 16)) * filter0.w +
               i24((int)(mem[local_ofs + l + 4].x >> 16)) * filter1.x +
               i24((int)(mem[local_ofs + l + 5].x >> 16)) * filter1.y +
               i24((int)(mem[local_ofs + l + 6].x >> 16)) * filter1.z +
               i24((int)(mem[local_ofs + l + 7].x >> 16)) * filter1.w;

    filter_addr = WarpFilterSize * (((sy + 2 * info2.w + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset);
    filter0 = i24((int4)warp_filter.Load4(filter_addr));
    filter1 = i24((int4)warp_filter.Load4(filter_addr + 16));
    output.z = i24((int)((mem[local_ofs + l + 0].y << 16) >> 16)) * filter0.x +
               i24((int)((mem[local_ofs + l + 1].y << 16) >> 16)) * filter0.y +
               i24((int)((mem[local_ofs + l + 2].y << 16) >> 16)) * filter0.z +
               i24((int)((mem[local_ofs + l + 3].y << 16) >> 16)) * filter0.w +
               i24((int)((mem[local_ofs + l + 4].y << 16) >> 16)) * filter1.x +
               i24((int)((mem[local_ofs + l + 5].y << 16) >> 16)) * filter1.y +
               i24((int)((mem[local_ofs + l + 6].y << 16) >> 16)) * filter1.z +
               i24((int)((mem[local_ofs + l + 7].y << 16) >> 16)) * filter1.w;

    filter_addr = WarpFilterSize * (((sy + 3 * info2.w + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset);
    filter0 = i24((int4)warp_filter.Load4(filter_addr));
    filter1 = i24((int4)warp_filter.Load4(filter_addr + 16));
    output.w = i24((int)(mem[local_ofs + l + 0].y >> 16)) * filter0.x +
               i24((int)(mem[local_ofs + l + 1].y >> 16)) * filter0.y +
               i24((int)(mem[local_ofs + l + 2].y >> 16)) * filter0.z +
               i24((int)(mem[local_ofs + l + 3].y >> 16)) * filter0.w +
               i24((int)(mem[local_ofs + l + 4].y >> 16)) * filter1.x +
               i24((int)(mem[local_ofs + l + 5].y >> 16)) * filter1.y +
               i24((int)(mem[local_ofs + l + 6].y >> 16)) * filter1.z +
               i24((int)(mem[local_ofs + l + 7].y >> 16)) * filter1.w;

    output.x = clamp((int)(((output.x + VertSumAdd) >> VertBits) - VertSub), 0, PixelMax);
    output.y = clamp((int)(((output.y + VertSumAdd) >> VertBits) - VertSub), 0, PixelMax);
    output.z = clamp((int)(((output.z + VertSumAdd) >> VertBits) - VertSub), 0, PixelMax);
    output.w = clamp((int)(((output.w + VertSumAdd) >> VertBits) - VertSub), 0, PixelMax);

    if (noskip) {
      int2 r = (int2)residuals.Load2(res_offset + l * res_stride);
      output.x += (r.x << 16) >> 16;
      output.y += r.x >> 16;
      output.z += (r.y << 16) >> 16;
      output.w += r.y >> 16;
      output = clamp(output, 0, PixelMax);
    }

    dst_frame.Store2(output_offset + l * output_stride,
                     uint2(output.x | (output.y << 16), output.z | (output.w << 16)));
  }
}
