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

#include "int24.h"

#define FILTER_MASK 3
#define SUBPEL_BITS 4
#define SUBPEL_MASK ((1 << SUBPEL_BITS) - 1)
#define BLOCK_POS_MASK 0x7fff
#define SCALE_BITS 14
#define REF_SCALE_SHIFT 14
#define SCALE_SUBPEL_BITS 10
#define SCALE_SUBPEL_SHIFTS (1 << SCALE_SUBPEL_BITS)        // 1024
#define SCALE_SUBPEL_MASK (SCALE_SUBPEL_SHIFTS - 1)         // 1023
#define SCALE_EXTRA_BITS (SCALE_SUBPEL_BITS - SUBPEL_BITS)  // 6
#define SCALE_EXTRA_OFF ((1 << SCALE_EXTRA_BITS) / 2)       // 32
#define NON_SQR_FLAG_SHIFT_X 15
#define NON_SQR_FLAG_SHIFT_Y 31
#define RefCount 7
#define NoSkipFlag 0x2000

#define FilterLineShift 3
#define FilterLineAdd8bit ((1 << (FilterLineShift - 1)) + (1 << 14))
#define FilterLineAdd10bit ((1 << (FilterLineShift - 1)) + (1 << 16))

#define WarpHorizBits 3
#define WarpHorizSumAdd ((1 << 14) + (1 << (WarpHorizBits - 1)))
#define WarpHorizSumAdd10 ((1 << 16) + (1 << (WarpHorizBits - 1)))
#define PixelMax10 1023
#define WarpPrecBits 16
#define WarpReduceBits 6
#define WarpFiltRoundBits (WarpPrecBits - WarpReduceBits)
#define WarpFiltRoundAdd (1 << (WarpFiltRoundBits - 1))
#define WarpFiltOffset 64
#ifdef RAV1G_WGSL
#define WarpFilterSize 8
#else
#define WarpFilterSize 32
#endif
#define WarpBlockSize 48

ByteAddressBuffer pred_blocks : register(t0);
ByteAddressBuffer residuals : register(t1);
ByteAddressBuffer comp_mask : register(t2);
ByteAddressBuffer warp_blocks : register(t3);
ByteAddressBuffer warp_filter : register(t4);
RWByteAddressBuffer dst_frame : register(u0);

typedef struct {
  int4 info0;
  int4 info1;
  int4 info2;
} GlobalMotionWarp;

cbuffer PSSLInterData : register(b0) {
  int4 cb_planes[3];
  int4 cb_refplanes[3 * RefCount];
  int4 cb_dims[2];
  int4 cb_pixel_max;
  int4 cb_kernels[8 * 16][2];
  int4 cb_scale[8];
  int4 cb_obmc_mask[1 + 1 + 2 + 4 + 8];
  GlobalMotionWarp cb_gm_warp[RefCount];
  // Merged per-size bucket descriptors: (end_wi, start_wi, pass_offset, w_log | (h_log << 8)).
  uint4 cb_pass_table[200];
};

cbuffer PSSLInterSRT : register(b1) {
  uint cb_wi_count;
  uint cb_pass_offset;
  uint cb_width_log2;
  uint cb_height_log2;
};

// Resolves a dispatch thread index into uint4(local_tid, pass_offset, w_log, h_log).
// Single-bucket dispatches set cb_height_log2 < 16 and use PSSLInterSRT directly.
// Merged multi-size dispatches set cb_height_log2 >= 16, cb_pass_offset = table start,
// cb_width_log2 = bucket count (<= 32), and binary-search cb_pass_table in 5 steps.
uint4 inter_resolve_pass(uint tid) {
  if (cb_height_log2 < 16u) {
    return uint4(tid, cb_pass_offset, cb_width_log2, cb_height_log2);
  }
  uint lo = 0u;
  uint hi = cb_width_log2 - 1u;
  [unroll] for (int step = 0; step < 5; ++step) {
    const uint mid = (lo + hi) >> 1;
    if (tid >= cb_pass_table[cb_pass_offset + mid].x) {
      lo = mid + 1u;
    } else {
      hi = mid;
    }
  }
  const uint4 entry = cb_pass_table[cb_pass_offset + lo];
  return uint4(tid - entry.y, entry.z, entry.w & 0xffu, entry.w >> 8);
}

// Four of the eight taps of a filter at one phase: -128 to 128.
int4 filter_taps(int filter, int half) { return i24(cb_kernels[filter][half]); }

int4 filter_line(RWByteAddressBuffer ref, int offset, int4 fkernel0, int4 fkernel1) {
  uint4 l = ref.Load4(offset & (~3));
  uint shift = (offset & 3) * 8;
  l.x = (l.x >> shift) | ((l.y << (24 - shift)) << 8);
  l.y = (l.y >> shift) | ((l.z << (24 - shift)) << 8);
  l.z = (l.z >> shift) | ((l.w << (24 - shift)) << 8);

  int4 sum = {0, 0, 0, 0};
  int filter_val = 0;
  filter_val = fkernel0.x;
  sum.x += filter_val * (int)((l.x >> 0) & 0xff);
  sum.y += filter_val * (int)((l.x >> 8) & 0xff);
  sum.z += filter_val * (int)((l.x >> 16) & 0xff);
  sum.w += filter_val * (int)((l.x >> 24) & 0xff);

  filter_val = fkernel0.y;
  sum.x += filter_val * (int)((l.x >> 8) & 0xff);
  sum.y += filter_val * (int)((l.x >> 16) & 0xff);
  sum.z += filter_val * (int)((l.x >> 24) & 0xff);
  sum.w += filter_val * (int)((l.y >> 0) & 0xff);

  filter_val = fkernel0.z;
  sum.x += filter_val * (int)((l.x >> 16) & 0xff);
  sum.y += filter_val * (int)((l.x >> 24) & 0xff);
  sum.z += filter_val * (int)((l.y >> 0) & 0xff);
  sum.w += filter_val * (int)((l.y >> 8) & 0xff);

  filter_val = fkernel0.w;
  sum.x += filter_val * (int)((l.x >> 24) & 0xff);
  sum.y += filter_val * (int)((l.y >> 0) & 0xff);
  sum.z += filter_val * (int)((l.y >> 8) & 0xff);
  sum.w += filter_val * (int)((l.y >> 16) & 0xff);

  filter_val = fkernel1.x;
  sum.x += filter_val * (int)((l.y >> 0) & 0xff);
  sum.y += filter_val * (int)((l.y >> 8) & 0xff);
  sum.z += filter_val * (int)((l.y >> 16) & 0xff);
  sum.w += filter_val * (int)((l.y >> 24) & 0xff);

  filter_val = fkernel1.y;
  sum.x += filter_val * (int)((l.y >> 8) & 0xff);
  sum.y += filter_val * (int)((l.y >> 16) & 0xff);
  sum.z += filter_val * (int)((l.y >> 24) & 0xff);
  sum.w += filter_val * (int)((l.z >> 0) & 0xff);

  filter_val = fkernel1.z;
  sum.x += filter_val * (int)((l.y >> 16) & 0xff);
  sum.y += filter_val * (int)((l.y >> 24) & 0xff);
  sum.z += filter_val * (int)((l.z >> 0) & 0xff);
  sum.w += filter_val * (int)((l.z >> 8) & 0xff);

  filter_val = fkernel1.w;
  sum.x += filter_val * (int)((l.y >> 24) & 0xff);
  sum.y += filter_val * (int)((l.z >> 0) & 0xff);
  sum.z += filter_val * (int)((l.z >> 8) & 0xff);
  sum.w += filter_val * (int)((l.z >> 16) & 0xff);

  sum.x = (sum.x + FilterLineAdd8bit) >> FilterLineShift;
  sum.y = (sum.y + FilterLineAdd8bit) >> FilterLineShift;
  sum.z = (sum.z + FilterLineAdd8bit) >> FilterLineShift;
  sum.w = (sum.w + FilterLineAdd8bit) >> FilterLineShift;
  return i24(sum);
}

int4 filter_line_hbd(RWByteAddressBuffer ref, int offset, int4 fkernel0, int4 fkernel1) {
  const int shift = 8 * (offset & 2);
  offset &= ~3;
  uint4 l0 = ref.Load4(offset);
  uint2 l1 = ref.Load2(offset + 16);

  l0.x = (l0.x >> shift) | ((l0.y << (24 - shift)) << 8);
  l0.y = (l0.y >> shift) | ((l0.z << (24 - shift)) << 8);
  l0.z = (l0.z >> shift) | ((l0.w << (24 - shift)) << 8);
  l0.w = (l0.w >> shift) | ((l1.x << (24 - shift)) << 8);
  l1.x = (l1.x >> shift) | ((l1.y << (24 - shift)) << 8);
  l1.y = l1.y >> shift;
  int4 sum = {0, 0, 0, 0};

  sum.x += fkernel0.x * (int)((l0.x >> 0) & 0xffff);
  sum.y += fkernel0.x * (int)((l0.x >> 16) & 0xffff);
  sum.z += fkernel0.x * (int)((l0.y >> 0) & 0xffff);
  sum.w += fkernel0.x * (int)((l0.y >> 16) & 0xffff);

  sum.x += fkernel0.y * (int)((l0.x >> 16) & 0xffff);
  sum.y += fkernel0.y * (int)((l0.y >> 0) & 0xffff);
  sum.z += fkernel0.y * (int)((l0.y >> 16) & 0xffff);
  sum.w += fkernel0.y * (int)((l0.z >> 0) & 0xffff);

  sum.x += fkernel0.z * (int)((l0.y >> 0) & 0xffff);
  sum.y += fkernel0.z * (int)((l0.y >> 16) & 0xffff);
  sum.z += fkernel0.z * (int)((l0.z >> 0) & 0xffff);
  sum.w += fkernel0.z * (int)((l0.z >> 16) & 0xffff);

  sum.x += fkernel0.w * (int)((l0.y >> 16) & 0xffff);
  sum.y += fkernel0.w * (int)((l0.z >> 0) & 0xffff);
  sum.z += fkernel0.w * (int)((l0.z >> 16) & 0xffff);
  sum.w += fkernel0.w * (int)((l0.w >> 0) & 0xffff);

  sum.x += fkernel1.x * (int)((l0.z >> 0) & 0xffff);
  sum.y += fkernel1.x * (int)((l0.z >> 16) & 0xffff);
  sum.z += fkernel1.x * (int)((l0.w >> 0) & 0xffff);
  sum.w += fkernel1.x * (int)((l0.w >> 16) & 0xffff);

  sum.x += fkernel1.y * (int)((l0.z >> 16) & 0xffff);
  sum.y += fkernel1.y * (int)((l0.w >> 0) & 0xffff);
  sum.z += fkernel1.y * (int)((l0.w >> 16) & 0xffff);
  sum.w += fkernel1.y * (int)((l1.x >> 0) & 0xffff);

  sum.x += fkernel1.z * (int)((l0.w >> 0) & 0xffff);
  sum.y += fkernel1.z * (int)((l0.w >> 16) & 0xffff);
  sum.z += fkernel1.z * (int)((l1.x >> 0) & 0xffff);
  sum.w += fkernel1.z * (int)((l1.x >> 16) & 0xffff);

  sum.x += fkernel1.w * (int)((l0.w >> 16) & 0xffff);
  sum.y += fkernel1.w * (int)((l1.x >> 0) & 0xffff);
  sum.z += fkernel1.w * (int)((l1.x >> 16) & 0xffff);
  sum.w += fkernel1.w * (int)((l1.y >> 0) & 0xffff);

  sum.x = (sum.x + FilterLineAdd10bit) >> FilterLineShift;
  sum.y = (sum.y + FilterLineAdd10bit) >> FilterLineShift;
  sum.z = (sum.z + FilterLineAdd10bit) >> FilterLineShift;
  sum.w = (sum.w + FilterLineAdd10bit) >> FilterLineShift;
  return i24(sum);
}

// The same for a filter whose outer taps are zero, as they are in all filters but the sharp one (AV1 7.11.3.4,
// Subpel_Filters). |offset| is the place of the sample under the first of the eight taps here too.
int4 filter_line6(RWByteAddressBuffer ref, int offset, int4 fkernel0, int4 fkernel1) {
  offset += 1;
  uint3 l = ref.Load3(offset & (~3));
  uint shift = (offset & 3) * 8;
  l.x = (l.x >> shift) | ((l.y << (24 - shift)) << 8);
  l.y = (l.y >> shift) | ((l.z << (24 - shift)) << 8);
  l.z = l.z >> shift;
  int4 sum = {0, 0, 0, 0};

  sum.x += fkernel0.y * (int)((l.x >> 0) & 0xff);
  sum.y += fkernel0.y * (int)((l.x >> 8) & 0xff);
  sum.z += fkernel0.y * (int)((l.x >> 16) & 0xff);
  sum.w += fkernel0.y * (int)((l.x >> 24) & 0xff);

  sum.x += fkernel0.z * (int)((l.x >> 8) & 0xff);
  sum.y += fkernel0.z * (int)((l.x >> 16) & 0xff);
  sum.z += fkernel0.z * (int)((l.x >> 24) & 0xff);
  sum.w += fkernel0.z * (int)((l.y >> 0) & 0xff);

  sum.x += fkernel0.w * (int)((l.x >> 16) & 0xff);
  sum.y += fkernel0.w * (int)((l.x >> 24) & 0xff);
  sum.z += fkernel0.w * (int)((l.y >> 0) & 0xff);
  sum.w += fkernel0.w * (int)((l.y >> 8) & 0xff);

  sum.x += fkernel1.x * (int)((l.x >> 24) & 0xff);
  sum.y += fkernel1.x * (int)((l.y >> 0) & 0xff);
  sum.z += fkernel1.x * (int)((l.y >> 8) & 0xff);
  sum.w += fkernel1.x * (int)((l.y >> 16) & 0xff);

  sum.x += fkernel1.y * (int)((l.y >> 0) & 0xff);
  sum.y += fkernel1.y * (int)((l.y >> 8) & 0xff);
  sum.z += fkernel1.y * (int)((l.y >> 16) & 0xff);
  sum.w += fkernel1.y * (int)((l.y >> 24) & 0xff);

  sum.x += fkernel1.z * (int)((l.y >> 8) & 0xff);
  sum.y += fkernel1.z * (int)((l.y >> 16) & 0xff);
  sum.z += fkernel1.z * (int)((l.y >> 24) & 0xff);
  sum.w += fkernel1.z * (int)((l.z >> 0) & 0xff);

  sum.x = (sum.x + FilterLineAdd8bit) >> FilterLineShift;
  sum.y = (sum.y + FilterLineAdd8bit) >> FilterLineShift;
  sum.z = (sum.z + FilterLineAdd8bit) >> FilterLineShift;
  sum.w = (sum.w + FilterLineAdd8bit) >> FilterLineShift;
  return i24(sum);
}

int4 filter_line6_hbd(RWByteAddressBuffer ref, int offset, int4 fkernel0, int4 fkernel1) {
  offset += 2;
  const int shift = 8 * (offset & 2);
  offset &= ~3;
  uint4 l0 = ref.Load4(offset);
  uint l1 = ref.Load(offset + 16);

  l0.x = (l0.x >> shift) | ((l0.y << (24 - shift)) << 8);
  l0.y = (l0.y >> shift) | ((l0.z << (24 - shift)) << 8);
  l0.z = (l0.z >> shift) | ((l0.w << (24 - shift)) << 8);
  l0.w = (l0.w >> shift) | ((l1 << (24 - shift)) << 8);
  l1 = l1 >> shift;
  int4 sum = {0, 0, 0, 0};

  sum.x += fkernel0.y * (int)((l0.x >> 0) & 0xffff);
  sum.y += fkernel0.y * (int)((l0.x >> 16) & 0xffff);
  sum.z += fkernel0.y * (int)((l0.y >> 0) & 0xffff);
  sum.w += fkernel0.y * (int)((l0.y >> 16) & 0xffff);

  sum.x += fkernel0.z * (int)((l0.x >> 16) & 0xffff);
  sum.y += fkernel0.z * (int)((l0.y >> 0) & 0xffff);
  sum.z += fkernel0.z * (int)((l0.y >> 16) & 0xffff);
  sum.w += fkernel0.z * (int)((l0.z >> 0) & 0xffff);

  sum.x += fkernel0.w * (int)((l0.y >> 0) & 0xffff);
  sum.y += fkernel0.w * (int)((l0.y >> 16) & 0xffff);
  sum.z += fkernel0.w * (int)((l0.z >> 0) & 0xffff);
  sum.w += fkernel0.w * (int)((l0.z >> 16) & 0xffff);

  sum.x += fkernel1.x * (int)((l0.y >> 16) & 0xffff);
  sum.y += fkernel1.x * (int)((l0.z >> 0) & 0xffff);
  sum.z += fkernel1.x * (int)((l0.z >> 16) & 0xffff);
  sum.w += fkernel1.x * (int)((l0.w >> 0) & 0xffff);

  sum.x += fkernel1.y * (int)((l0.z >> 0) & 0xffff);
  sum.y += fkernel1.y * (int)((l0.z >> 16) & 0xffff);
  sum.z += fkernel1.y * (int)((l0.w >> 0) & 0xffff);
  sum.w += fkernel1.y * (int)((l0.w >> 16) & 0xffff);

  sum.x += fkernel1.z * (int)((l0.z >> 16) & 0xffff);
  sum.y += fkernel1.z * (int)((l0.w >> 0) & 0xffff);
  sum.z += fkernel1.z * (int)((l0.w >> 16) & 0xffff);
  sum.w += fkernel1.z * (int)((l1 >> 0) & 0xffff);

  sum.x = (sum.x + FilterLineAdd10bit) >> FilterLineShift;
  sum.y = (sum.y + FilterLineAdd10bit) >> FilterLineShift;
  sum.z = (sum.z + FilterLineAdd10bit) >> FilterLineShift;
  sum.w = (sum.w + FilterLineAdd10bit) >> FilterLineShift;
  return i24(sum);
}

int2 filter_line2(RWByteAddressBuffer ref, int offset, int4 fkernel0, int4 fkernel1) {
  uint4 l = ref.Load4(offset & (~3));
  uint shift = (offset & 3) * 8;
  l.x = (l.x >> shift) | ((l.y << (24 - shift)) << 8);
  l.y = (l.y >> shift) | ((l.z << (24 - shift)) << 8);
  l.z = (l.z >> shift);

  int2 sum = {0, 0};

  sum.x += fkernel0.x * (int)((l.x >> 0) & 0xff);
  sum.y += fkernel0.x * (int)((l.x >> 8) & 0xff);

  sum.x += fkernel0.y * (int)((l.x >> 8) & 0xff);
  sum.y += fkernel0.y * (int)((l.x >> 16) & 0xff);

  sum.x += fkernel0.z * (int)((l.x >> 16) & 0xff);
  sum.y += fkernel0.z * (int)((l.x >> 24) & 0xff);

  sum.x += fkernel0.w * (int)((l.x >> 24) & 0xff);
  sum.y += fkernel0.w * (int)((l.y >> 0) & 0xff);

  sum.x += fkernel1.x * (int)((l.y >> 0) & 0xff);
  sum.y += fkernel1.x * (int)((l.y >> 8) & 0xff);

  sum.x += fkernel1.y * (int)((l.y >> 8) & 0xff);
  sum.y += fkernel1.y * (int)((l.y >> 16) & 0xff);

  sum.x += fkernel1.z * (int)((l.y >> 16) & 0xff);
  sum.y += fkernel1.z * (int)((l.y >> 24) & 0xff);

  sum.x += fkernel1.w * (int)((l.y >> 24) & 0xff);
  sum.y += fkernel1.w * (int)((l.z >> 0) & 0xff);

  sum.x = (sum.x + FilterLineAdd8bit) >> FilterLineShift;
  sum.y = (sum.y + FilterLineAdd8bit) >> FilterLineShift;
  return i24(sum);
}

int2 filter_line2_hbd(RWByteAddressBuffer ref, int offset, int4 fkernel0, int4 fkernel1) {
  const int shift = 8 * (offset & 2);
  offset &= ~3;
  uint4 l0 = ref.Load4(offset);
  uint l1 = ref.Load(offset + 16);

  l0.x = (l0.x >> shift) | ((l0.y << (24 - shift)) << 8);
  l0.y = (l0.y >> shift) | ((l0.z << (24 - shift)) << 8);
  l0.z = (l0.z >> shift) | ((l0.w << (24 - shift)) << 8);
  l0.w = (l0.w >> shift) | ((l1.x << (24 - shift)) << 8);
  l1.x = l1.x >> shift;
  int2 sum = {0, 0};

  sum.x += fkernel0.x * (int)((l0.x >> 0) & 0xffff);
  sum.y += fkernel0.x * (int)((l0.x >> 16) & 0xffff);
  sum.x += fkernel0.y * (int)((l0.x >> 16) & 0xffff);
  sum.y += fkernel0.y * (int)((l0.y >> 0) & 0xffff);
  sum.x += fkernel0.z * (int)((l0.y >> 0) & 0xffff);
  sum.y += fkernel0.z * (int)((l0.y >> 16) & 0xffff);
  sum.x += fkernel0.w * (int)((l0.y >> 16) & 0xffff);
  sum.y += fkernel0.w * (int)((l0.z >> 0) & 0xffff);
  sum.x += fkernel1.x * (int)((l0.z >> 0) & 0xffff);
  sum.y += fkernel1.x * (int)((l0.z >> 16) & 0xffff);
  sum.x += fkernel1.y * (int)((l0.z >> 16) & 0xffff);
  sum.y += fkernel1.y * (int)((l0.w >> 0) & 0xffff);
  sum.x += fkernel1.z * (int)((l0.w >> 0) & 0xffff);
  sum.y += fkernel1.z * (int)((l0.w >> 16) & 0xffff);
  sum.x += fkernel1.w * (int)((l0.w >> 16) & 0xffff);
  sum.y += fkernel1.w * (int)((l1.x >> 0) & 0xffff);

  sum.x = (sum.x + FilterLineAdd10bit) >> FilterLineShift;
  sum.y = (sum.y + FilterLineAdd10bit) >> FilterLineShift;
  return i24(sum);
}

// The low |count| bits of |value|, for a count that is known only at run time and can be 0 (a block that is one
// unit wide; count is at most 15 here). The mask comes from a table on purpose. FXC turns
// value & ((1 << count) - 1), and (value >> count) << count as well, into a bit field instruction (ubfe, bfi)
// whose width is |count|, and a bit field of width 0 is one of the things GPUs do not agree on (D3D says it
// is empty). A table lookup and an AND are the same everywhere.
static const uint low_bits_mask[16] = {0x0000, 0x0001, 0x0003, 0x0007, 0x000f, 0x001f, 0x003f, 0x007f,
                                       0x00ff, 0x01ff, 0x03ff, 0x07ff, 0x0fff, 0x1fff, 0x3fff, 0x7fff};
uint low_bits(uint value, uint count) { return value & low_bits_mask[count & 15u]; }

// The position val (1/16 sample) times the scale sf (1/16384), plus the offset of the scale, rounded to 1/1024
// sample away from zero: scaled_x() and scaled_y() of av1/common/scale.c, which need 64 bits for the product.
// HLSL 5.0 has no 64-bit integers, and double precision, which this function used before, is not executed by
// every GPU the decoder runs on (the console returned 0 here: docs/gpu-av1-decoder.md, "Global motion"). So
// the product is split: sf = (sf >> 8) * 256 + (sf & 255), and val * sf + off = 256 * hi + lo with both parts
// well inside 32 bits (|val| < 2^21, sf <= 2^15). testing/warp_check compares it with libaom.
int scale_value(int val, int sf) {
  const int off = (sf - (1 << REF_SCALE_SHIFT)) * (1 << (SUBPEL_BITS - 1));
  const int hi = val * (sf >> 8);
  const int lo = val * (sf & 255) + off;
  const int neg = (hi + (lo >> 8)) < 0;
  return neg ? hi - ((128 - lo) >> 8) : hi + ((lo + 128) >> 8);
}

#ifdef RAV1G_WGSL
int4 unpack_warp_taps4(uint w) {
  return int4(int(w << 24) >> 24, int(w << 16) >> 24, int(w << 8) >> 24, int(w) >> 24);
}
#define LOAD_WARP_TAPS(buf, idx, f0, f1)                                                                     \
  do {                                                                                                       \
    const uint2 _wf = (buf).Load2(WarpFilterSize * (idx));                                                   \
    (f0) = i24(unpack_warp_taps4(_wf.x));                                                                    \
    (f1) = i24(unpack_warp_taps4(_wf.y));                                                                    \
  } while (0)
#else
#define LOAD_WARP_TAPS(buf, idx, f0, f1)                                                                     \
  do {                                                                                                       \
    const int _fo = WarpFilterSize * (idx);                                                                  \
    (f0) = i24((int4)(buf).Load4(_fo));                                                                      \
    (f1) = i24((int4)(buf).Load4(_fo + 16));                                                                 \
  } while (0)
#endif

int4 filter_line_warp(RWByteAddressBuffer ref, int offset, ByteAddressBuffer filter, int sx, int alpha) {
  uint4 l = ref.Load4(offset & (~3));
  uint shift = (offset & 3) * 8;
  l.x = (l.x >> shift) | ((l.y << (24 - shift)) << 8);
  l.y = (l.y >> shift) | ((l.z << (24 - shift)) << 8);
  l.z = (l.z >> shift) | ((l.w << (24 - shift)) << 8);
  int4 sum = int4(WarpHorizSumAdd, WarpHorizSumAdd, WarpHorizSumAdd, WarpHorizSumAdd);

  int4 f0, f1;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.x += f0.x * (int)((l.x >> 0) & 0xff);
  sum.x += f0.y * (int)((l.x >> 8) & 0xff);
  sum.x += f0.z * (int)((l.x >> 16) & 0xff);
  sum.x += f0.w * (int)((l.x >> 24) & 0xff);
  sum.x += f1.x * (int)((l.y >> 0) & 0xff);
  sum.x += f1.y * (int)((l.y >> 8) & 0xff);
  sum.x += f1.z * (int)((l.y >> 16) & 0xff);
  sum.x += f1.w * (int)((l.y >> 24) & 0xff);

  sx += alpha;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.y += f0.x * (int)((l.x >> 8) & 0xff);
  sum.y += f0.y * (int)((l.x >> 16) & 0xff);
  sum.y += f0.z * (int)((l.x >> 24) & 0xff);
  sum.y += f0.w * (int)((l.y >> 0) & 0xff);
  sum.y += f1.x * (int)((l.y >> 8) & 0xff);
  sum.y += f1.y * (int)((l.y >> 16) & 0xff);
  sum.y += f1.z * (int)((l.y >> 24) & 0xff);
  sum.y += f1.w * (int)((l.z >> 0) & 0xff);

  sx += alpha;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.z += f0.x * (int)((l.x >> 16) & 0xff);
  sum.z += f0.y * (int)((l.x >> 24) & 0xff);
  sum.z += f0.z * (int)((l.y >> 0) & 0xff);
  sum.z += f0.w * (int)((l.y >> 8) & 0xff);
  sum.z += f1.x * (int)((l.y >> 16) & 0xff);
  sum.z += f1.y * (int)((l.y >> 24) & 0xff);
  sum.z += f1.z * (int)((l.z >> 0) & 0xff);
  sum.z += f1.w * (int)((l.z >> 8) & 0xff);

  sx += alpha;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.w += f0.x * (int)((l.x >> 24) & 0xff);
  sum.w += f0.y * (int)((l.y >> 0) & 0xff);
  sum.w += f0.z * (int)((l.y >> 8) & 0xff);
  sum.w += f0.w * (int)((l.y >> 16) & 0xff);
  sum.w += f1.x * (int)((l.y >> 24) & 0xff);
  sum.w += f1.y * (int)((l.z >> 0) & 0xff);
  sum.w += f1.z * (int)((l.z >> 8) & 0xff);
  sum.w += f1.w * (int)((l.z >> 16) & 0xff);

  sum.x = sum.x >> WarpHorizBits;
  sum.y = sum.y >> WarpHorizBits;
  sum.z = sum.z >> WarpHorizBits;
  sum.w = sum.w >> WarpHorizBits;
  return i24(sum);
}

int4 filter_line_warp_hbd(RWByteAddressBuffer ref, int offset, ByteAddressBuffer filter, int sx, int alpha) {
  uint shift = (offset & 3) * 8;
  offset &= ~3;
  uint4 l0 = ref.Load4(offset);
  uint2 l4 = ref.Load2(offset + 16);
  l0.x = (l0.x >> shift) | ((l0.y << (24 - shift)) << 8);
  l0.y = (l0.y >> shift) | ((l0.z << (24 - shift)) << 8);
  l0.z = (l0.z >> shift) | ((l0.w << (24 - shift)) << 8);
  l0.w = (l0.w >> shift) | ((l4.x << (24 - shift)) << 8);
  l4.x = (l4.x >> shift) | ((l4.y << (24 - shift)) << 8);
  l4.y >>= shift;

  int4 sum = int4(WarpHorizSumAdd10, WarpHorizSumAdd10, WarpHorizSumAdd10, WarpHorizSumAdd10);

  int4 f0, f1;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.x += f0.x * (int)((l0.x >> 0) & PixelMax10);
  sum.x += f0.y * (int)((l0.x >> 16) & PixelMax10);
  sum.x += f0.z * (int)((l0.y >> 0) & PixelMax10);
  sum.x += f0.w * (int)((l0.y >> 16) & PixelMax10);
  sum.x += f1.x * (int)((l0.z >> 0) & PixelMax10);
  sum.x += f1.y * (int)((l0.z >> 16) & PixelMax10);
  sum.x += f1.z * (int)((l0.w >> 0) & PixelMax10);
  sum.x += f1.w * (int)((l0.w >> 16) & PixelMax10);

  sx += alpha;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.y += f0.x * (int)((l0.x >> 16) & PixelMax10);
  sum.y += f0.y * (int)((l0.y >> 0) & PixelMax10);
  sum.y += f0.z * (int)((l0.y >> 16) & PixelMax10);
  sum.y += f0.w * (int)((l0.z >> 0) & PixelMax10);
  sum.y += f1.x * (int)((l0.z >> 16) & PixelMax10);
  sum.y += f1.y * (int)((l0.w >> 0) & PixelMax10);
  sum.y += f1.z * (int)((l0.w >> 16) & PixelMax10);
  sum.y += f1.w * (int)((l4.x >> 0) & PixelMax10);

  sx += alpha;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.z += f0.x * (int)((l0.y >> 0) & PixelMax10);
  sum.z += f0.y * (int)((l0.y >> 16) & PixelMax10);
  sum.z += f0.z * (int)((l0.z >> 0) & PixelMax10);
  sum.z += f0.w * (int)((l0.z >> 16) & PixelMax10);
  sum.z += f1.x * (int)((l0.w >> 0) & PixelMax10);
  sum.z += f1.y * (int)((l0.w >> 16) & PixelMax10);
  sum.z += f1.z * (int)((l4.x >> 0) & PixelMax10);
  sum.z += f1.w * (int)((l4.x >> 16) & PixelMax10);

  sx += alpha;
  LOAD_WARP_TAPS(filter, ((sx + WarpFiltRoundAdd) >> WarpFiltRoundBits) + WarpFiltOffset, f0, f1);

  sum.w += f0.x * (int)((l0.y >> 16) & PixelMax10);
  sum.w += f0.y * (int)((l0.z >> 0) & PixelMax10);
  sum.w += f0.z * (int)((l0.z >> 16) & PixelMax10);
  sum.w += f0.w * (int)((l0.w >> 0) & PixelMax10);
  sum.w += f1.x * (int)((l0.w >> 16) & PixelMax10);
  sum.w += f1.y * (int)((l4.x >> 0) & PixelMax10);
  sum.w += f1.z * (int)((l4.x >> 16) & PixelMax10);
  sum.w += f1.w * (int)((l4.y >> 0) & PixelMax10);

  sum.x = sum.x >> WarpHorizBits;
  sum.y = sum.y >> WarpHorizBits;
  sum.z = sum.z >> WarpHorizBits;
  sum.w = sum.w >> WarpHorizBits;
  return i24(sum);
}
