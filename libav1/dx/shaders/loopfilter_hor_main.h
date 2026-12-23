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

#include "loopfilter_common.h"

// A lane owns one complete frame word in each row: two columns of a 10-bit strip, or four
// columns of an 8-bit strip. The lane reads and writes its own samples throughout the pass.
#define LfWordsPerStrip (LfSampleBits / 8)
#define LfEdgesPerWord (16 / LfWordsPerStrip)

groupshared uint input_edges[64 * LfEdgesPerWord];
groupshared uint edge_masks[64];

int4 unpack_lf_column(uint4 words, uint shift) {
  const uint mask = (1u << LfSampleBits) - 1;
  return int4((words.x >> shift) & mask, (words.y >> shift) & mask, (words.z >> shift) & mask,
              (words.w >> shift) & mask);
}

void pack_lf_column(inout uint4 words, int4 column, uint shift) {
  words.x |= uint(column.x) << shift;
  words.y |= uint(column.y) << shift;
  words.z |= uint(column.z) << shift;
  words.w |= uint(column.w) << shift;
}

void filter_horizontal_word(uint offset, uint stride, int4 limits, uint type) {
  uint4 p0 = uint4(0, 0, 0, 0);
  uint4 p1 = uint4(0, 0, dst_frame.Load(offset - 2 * stride), dst_frame.Load(offset - stride));
  uint4 q0 = uint4(dst_frame.Load(offset), dst_frame.Load(offset + stride), 0, 0);
  uint4 q1 = uint4(0, 0, 0, 0);
  // Read just the taps that can affect this filter. In particular the 4-tap edge at a
  // strip boundary must not read the previous strip's 4-tap edge four rows above it.
  if (type >= 1) {
    p1.y = dst_frame.Load(offset - 3 * stride);
    q0.z = dst_frame.Load(offset + 2 * stride);
  }
  if (type >= 2) {
    p1.x = dst_frame.Load(offset - 4 * stride);
    q0.w = dst_frame.Load(offset + 3 * stride);
  }
  if (type == 3) {
    p0.y = dst_frame.Load(offset - 7 * stride);
    p0.z = dst_frame.Load(offset - 6 * stride);
    p0.w = dst_frame.Load(offset - 5 * stride);
    q1.x = dst_frame.Load(offset + 4 * stride);
    q1.y = dst_frame.Load(offset + 5 * stride);
    q1.z = dst_frame.Load(offset + 6 * stride);
  }

  uint4 out_p0 = uint4(0, 0, 0, 0);
  uint4 out_p1 = uint4(0, 0, 0, 0);
  uint4 out_q0 = uint4(0, 0, 0, 0);
  uint4 out_q1 = uint4(0, 0, 0, 0);
  uint radius = 0;
  [unroll] for (uint shift = 0; shift < 32; shift += LfSampleBits) {
    LfSamples samples = {unpack_lf_column(p0, shift), unpack_lf_column(p1, shift),
                         unpack_lf_column(q0, shift), unpack_lf_column(q1, shift)};
    const uint column_radius = filter_lf_samples(samples, limits, type);
    radius = max(radius, column_radius);
    pack_lf_column(out_p0, samples.p0, shift);
    pack_lf_column(out_p1, samples.p1, shift);
    pack_lf_column(out_q0, samples.q0, shift);
    pack_lf_column(out_q1, samples.q1, shift);
  }

  if (radius == 0) return;
  dst_frame.Store(offset - 2 * stride, out_p1.z);
  dst_frame.Store(offset - stride, out_p1.w);
  dst_frame.Store(offset, out_q0.x);
  dst_frame.Store(offset + stride, out_q0.y);
  if (radius >= 3) {
    dst_frame.Store(offset - 3 * stride, out_p1.y);
    dst_frame.Store(offset + 2 * stride, out_q0.z);
  }
  if (radius == 6) {
    dst_frame.Store(offset - 6 * stride, out_p0.z);
    dst_frame.Store(offset - 5 * stride, out_p0.w);
    dst_frame.Store(offset - 4 * stride, out_p1.x);
    dst_frame.Store(offset + 3 * stride, out_q0.w);
    dst_frame.Store(offset + 4 * stride, out_q1.x);
    dst_frame.Store(offset + 5 * stride, out_q1.y);
  }
}

[numthreads(64, 1, 1)]
void main(uint3 thread : SV_DispatchThreadID) {
  const uint lane = thread.x & 63;
  const uint word = lane % LfWordsPerStrip;
  const uint block_id = thread.x / LfWordsPerStrip + cb_block_id_offset;
  const bool active = thread.x < cb_wicount;

  if (active) {
    const uint list = (cb_offset_base + block_id) * 32 + word * LfEdgesPerWord * 2;
    uint mask = 0;
    [unroll] for (uint base = 0; base < LfEdgesPerWord; base += 8) {
      uint4 pairs = lf_blocks.Load4(list + base * 2);
      [unroll] for (uint pair = 0; pair < 4; ++pair) {
        uint index = base + pair * 2;
        uint low = prepare_lf_edge(pairs[pair]);
        uint high = prepare_lf_edge(pairs[pair] >> 16);
        input_edges[lane * LfEdgesPerWord + index] = low;
        input_edges[lane * LfEdgesPerWord + index + 1] = high;
        mask |= ((low != 0) << index) | ((high != 0) << (index + 1));
      }
    }
    edge_masks[lane] = mask << (word * LfEdgesPerWord);
  }
  GroupMemoryBarrierWithGroupSync();
  if (!active) return;

  const uint first_lane = lane - word;
  uint remaining = 0;
  [unroll] for (uint i = 0; i < LfWordsPerStrip; ++i) {
    remaining |= edge_masks[first_lane + i];
  }
  const uint block_x = block_id % cb_block_cols;
  const uint block_y = block_id / cb_block_cols;
  const uint stride = cb_planes[cb_plane].x;
  const uint addr = cb_planes[cb_plane].y + (block_x * LfWordsPerStrip + word) * 4 + block_y * 64 * stride;

  // Across adjacent transform edges at distance 4, 8, or at least 16, the smaller transform
  // bounds the read radius on both edges to 2, 4, or 7 respectively (chroma can be shorter).
  // Within a strip keep the existing top-to-bottom order, with no cross-lane pixel handoff.
  while (remaining != 0) {
    uint row = firstbitlow(remaining);
    uint edge = input_edges[first_lane * LfEdgesPerWord + row];
    filter_horizontal_word(addr + row * 4 * stride, stride, lf_edge_limits(edge), edge & 3);
    remaining &= remaining - 1;
  }
}
