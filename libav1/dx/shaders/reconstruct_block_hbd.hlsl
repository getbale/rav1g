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

#define SubblockW 4
#define SubblockH 4
#define PixelMax 1023

// The constants of intra_pred_hbd.hlsl, which begin with the planes.
cbuffer IntraDataCommon : register(b0) {
  int4 cb_planes[3];
  int4 cb_intra_pad[241];
  uint4 cb_recon_table[36];
};

cbuffer PSSLIntraSRT : register(b1) {
  uint cb_wi_count;
  int cb_pass_offset;
  uint cb_width_log2;
  uint cb_height_log2;
  uint cb_fb_base_offset;
};

ByteAddressBuffer pred_blocks : register(t0);
ByteAddressBuffer residuals : register(t1);
ByteAddressBuffer palette_buf : register(t2);
RWByteAddressBuffer dst_frame : register(u0);

[numthreads(64, 1, 1)] void main(uint3 thread
                                 : SV_DispatchThreadID) {
  if (thread.x >= cb_wi_count) return;

  uint local_tid = thread.x;
  int pass_offset = cb_pass_offset;
  int w_log = (int)cb_width_log2;
  int h_log = (int)cb_height_log2;
  if (cb_height_log2 >= 16u) {
    uint lo = 0u;
    uint hi = cb_width_log2 - 1u;
    [unroll] for (int step = 0; step < 6; ++step) {
      const uint mid = (lo + hi) >> 1;
      if (thread.x >= cb_recon_table[mid].x) {
        lo = mid + 1u;
      } else {
        hi = mid;
      }
    }
    const uint4 entry = cb_recon_table[lo];
    local_tid = thread.x - entry.y;
    pass_offset = (int)entry.z;
    w_log = (int)(entry.w & 0xffu);
    h_log = (int)(entry.w >> 8);
  }
  const int subblock = (int)local_tid & ((1 << (w_log + h_log)) - 1);
  const int block_index = pass_offset + ((int)local_tid >> (w_log + h_log));
  uint2 block = pred_blocks.Load2(block_index << 4);
  int x = SubblockW * ((block.x & 0xffff) + (subblock & ((1 << w_log) - 1)));
  int y = SubblockH * ((block.x >> 16) + (subblock >> w_log));

  const int plane = block.y & 3;
  const int do_recon = block.y & 4;
  const int do_palette = block.y & 8;
  x <<= 1;
  const int output_stride = cb_planes[plane].x;
  const int output_offset = cb_planes[plane].y + x + y * output_stride;
  const int res_stride = cb_planes[plane].z;
  const int res_addr = cb_planes[plane].w + x + y * res_stride;

  for (int i = 0; i < 4; ++i) {
    uint addr = output_offset + i * output_stride;
    uint2 pixels;
    // A branch, not a select. Flattened, every thread loaded from palette_buf at the frame offset of its
    // row, palette block or not. A slot without a palette buffer has another buffer bound there
    // (av1_prediction_run_all), and that one is smaller than a frame: the load was outside it for the
    // last rows of an 8-bit frame and for the lower half of a frame of 16-bit samples. A device may answer
    // such a load with anything, and the value was not used; WARP reads the memory behind the buffer and
    // loses the device when there is none (docs/warp-decoder.md, "The D3D12 device is removed").
    [branch] if (do_palette)
      pixels = palette_buf.Load2(addr - cb_fb_base_offset);
    else
      pixels = dst_frame.Load2(addr);
    if (do_recon) {
      int2 res = residuals.Load2(res_addr + i * res_stride);
      pixels.x = clamp((int)((pixels.x >> 0) & PixelMax) + (int)((res.x << 16) >> 16), 0, PixelMax) |
                 (clamp((int)((pixels.x >> 16) & PixelMax) + (int)(res.x >> 16), 0, PixelMax) << 16);
      pixels.y = clamp((int)((pixels.y >> 0) & PixelMax) + (int)((res.y << 16) >> 16), 0, PixelMax) |
                 (clamp((int)((pixels.y >> 16) & PixelMax) + (int)(res.y >> 16), 0, PixelMax) << 16);
    }
    dst_frame.Store2(addr, pixels);
  }
}
