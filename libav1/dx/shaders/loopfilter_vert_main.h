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

#if LfSampleBits == 8
// Which word of a 4-tap edge another group may write too (see shared_word below).
#define LfSharedNone 0
#define LfSharedLeft 1
#define LfSharedRight 2

int4 unpack_lf_word(uint word) {
  return int4(word & 255, (word >> 8) & 255, (word >> 16) & 255, word >> 24);
}

uint pack_lf_word(int4 samples) {
  return samples.x | (samples.y << 8) | (samples.z << 16) | (samples.w << 24);
}

void filter_vertical_edge(uint offset, int4 limits, uint type, uint shared_word) {
  uint4 pixels = dst_frame.Load4(offset - 8);
  const uint old_y = pixels.y;
  const uint old_z = pixels.z;
  LfSamples samples = {unpack_lf_word(pixels.x), unpack_lf_word(pixels.y), unpack_lf_word(pixels.z),
                       unpack_lf_word(pixels.w)};
  const uint radius = filter_lf_samples(samples, limits, type);
  if (radius == 0) return;

  pixels.x = pack_lf_word(samples.p0);
  pixels.y = pack_lf_word(samples.p1);
  pixels.z = pack_lf_word(samples.q0);
  pixels.w = pack_lf_word(samples.q1);
  // In a shared word only the two bytes of this edge are changed, whatever the other group does to the
  // other two, before or after: the exclusive or has zeros there.
  if (radius == 6) {
    dst_frame.Store4(offset - 8, pixels);
  } else {
    [branch] if (shared_word == LfSharedNone) {
      dst_frame.Store2(offset - 4, pixels.yz);
    } else if (shared_word == LfSharedLeft) {
      dst_frame.InterlockedXor(offset - 4, old_y ^ pixels.y);
      dst_frame.Store(offset, pixels.z);
    } else {
      dst_frame.Store(offset - 4, pixels.y);
      dst_frame.InterlockedXor(offset, old_z ^ pixels.z);
    }
  }
}
#else
int4 unpack_lf_words(uint low, uint high) {
  return int4(low & 0xffff, low >> 16, high & 0xffff, high >> 16);
}

void filter_vertical_edge(uint offset, int4 limits, uint type) {
  uint2 outer_p = uint2(0, 0);
  uint2 outer_q = uint2(0, 0);
  if (type == 3) outer_p = dst_frame.Load2(offset - 16);
  uint4 pixels = dst_frame.Load4(offset - 8);
  if (type == 3) outer_q = dst_frame.Load2(offset + 8);
  LfSamples samples = {unpack_lf_words(outer_p.x, outer_p.y), unpack_lf_words(pixels.x, pixels.y),
                       unpack_lf_words(pixels.z, pixels.w), unpack_lf_words(outer_q.x, outer_q.y)};
  const uint radius = filter_lf_samples(samples, limits, type);
  if (radius == 0) return;

  pixels.x = samples.p1.x | (samples.p1.y << 16);
  pixels.y = samples.p1.z | (samples.p1.w << 16);
  pixels.z = samples.q0.x | (samples.q0.y << 16);
  pixels.w = samples.q0.z | (samples.q0.w << 16);
  if (radius == 2) {
    dst_frame.Store2(offset - 4, pixels.yz);
  } else {
    dst_frame.Store4(offset - 8, pixels);
  }
  if (radius == 6) {
    dst_frame.Store(offset - 12, samples.p0.z | (samples.p0.w << 16));
    dst_frame.Store(offset + 8, samples.q1.x | (samples.q1.y << 16));
  }
}
#endif

groupshared uint input_edges[64 * 4];
groupshared uint edge_masks[64];

// A group filters the vertical edges of an area of 64x64 samples: sixteen blocks of four rows, whose
// lists are alike, so the lanes of a wave take about the same number of edges. One dispatch filters
// all areas of a plane, in any order: the filter of an edge is no longer than the transforms on both
// sides allow, so it uses no sample that the filter of another vertical edge writes (AV1 7.14.1, 7.14.3).
// With 8 bits two groups can meet in a word all the same: see shared_word.
[numthreads(64, 1, 1)]
void main(uint3 thread : SV_DispatchThreadID) {
  const uint lane = thread.x & 63;
  const uint row = lane & 3;
  const uint area = thread.x >> 6;
  const uint block_x = area % cb_block_cols;
  const uint block_y = area / cb_block_cols * 16 + (lane >> 2);
  const uint block_id = block_y * cb_block_cols + block_x;
  const bool active = block_id < cb_wicount;

  if (active) {
    // One lane prepares four edge descriptors, shared by the four rows of the block. The generator
    // leaves a zero at every position outside its transform walk, so a bitmap can skip all the
    // holes and level-zero edges while still processing the filtered edges in increasing order.
    uint2 pairs = lf_blocks.Load2((cb_offset_base + block_id) * 32 + row * 8);
    uint4 edges = uint4(prepare_lf_edge(pairs.x), prepare_lf_edge(pairs.x >> 16),
                        prepare_lf_edge(pairs.y), prepare_lf_edge(pairs.y >> 16));
    input_edges[lane * 4 + 0] = edges.x;
    input_edges[lane * 4 + 1] = edges.y;
    input_edges[lane * 4 + 2] = edges.z;
    input_edges[lane * 4 + 3] = edges.w;
    uint mask = (edges.x != 0) | ((edges.y != 0) << 1) | ((edges.z != 0) << 2) | ((edges.w != 0) << 3);
    edge_masks[lane] = mask << (row * 4);
  }
  GroupMemoryBarrierWithGroupSync();
  // A block is active with all of its four rows, so each active row can read all four masks.
  if (!active) return;

  const uint block_lane = lane & ~3;
  uint remaining = edge_masks[block_lane + 0] | edge_masks[block_lane + 1] |
                   edge_masks[block_lane + 2] | edge_masks[block_lane + 3];
  const uint stride = cb_planes[cb_plane].x;
  const uint addr = cb_planes[cb_plane].y + block_x * 64 * LfSampleBytes + (block_y * 4 + row) * stride;

  while (remaining != 0) {
    uint col = firstbitlow(remaining);
    uint edge = input_edges[block_lane * 4 + col];
#if LfSampleBits == 8
    // The edges on both sides of a transform 4 wide have the filter of 4 taps, which writes 2 samples a side:
    // two halves of one word. When that transform is the last of its area, the group of the next area writes
    // the second half (its first edge, the word on the left), and the group of this one the first (its last
    // edge, the word on the right).
    uint shared_word = LfSharedNone;
    if ((edge & 3) == 0) shared_word = col == 0 ? LfSharedLeft : col == 15 ? LfSharedRight : LfSharedNone;
    filter_vertical_edge(addr + col * 4, lf_edge_limits(edge), edge & 3, shared_word);
#else
    filter_vertical_edge(addr + col * 4 * LfSampleBytes, lf_edge_limits(edge), edge & 3);
#endif
    remaining &= remaining - 1;
  }
}
