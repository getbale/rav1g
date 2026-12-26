/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// Filter intra prediction of one step of the wavefront (AV1 7.11.2.3) and the residual (7.12.3).
// INTRA_8BIT (intra_filter.hlsl): frames of 8-bit samples.

#include "int24.h"
#include "intra_record.h"

cbuffer IntraDataCommon : register(b0) {
  int4 cb_planes[3];
  int4 cb_flags;
  int4 cb_filter[5][8][2];
  int4 cb_sm_weight_arrays[128];
  uint4 cb_smooth_rows[32];
};

#define LISTS 16
cbuffer IntraStep : register(b1) {
  uint4 cb_lists[LISTS / 2];
  uint cb_end;
};

ByteAddressBuffer pred_blocks : register(t0);
ByteAddressBuffer residuals : register(t1);
RWByteAddressBuffer dst_frame : register(u0);
#ifdef RAV1G_WGSL
RWByteAddressBuffer gs_buf : register(u1);
#endif

#define THREADS 64

#ifdef INTRA_8BIT
#define SAMPLE_BYTES 1
#define PIXEL_MAX 255
#define PIXEL_MID 128
#else
#define SAMPLE_BYTES 2
#define PIXEL_MAX 1023
#define PIXEL_MID 512
#endif
#define UNIT_BYTES (4 * SAMPLE_BYTES)

#define PAIR(low, high) ((low) | ((high) << 16))

#define FILTER_UNIT 8                       // words from a unit to the one beside it
#define FILTER_ROW ((8 + 1) * FILTER_UNIT)  // and to the one below: up to 8 units, and one for the left column
#define FILTER_FIRST_ROW 8                  // the rows in front of the block's first one
#define FILTER_WORDS ((FILTER_FIRST_ROW + 16 + 7) * FILTER_ROW)
#ifndef RAV1G_WGSL
groupshared uint gs_words[FILTER_WORDS + THREADS];
#endif

uint residual_address(uint4 record) { return (record.y & ((1u << RECORD_RESIDUAL_BITS) - 1)) << 3; }

uint load_word(uint address) { return dst_frame.Load(address & ~3u); }
uint sample_of(uint word, uint address) { return (word >> ((address & 3) << 3)) & ((1u << (8 * SAMPLE_BYTES)) - 1); }

uint hold(int2 words) { return (uint)((words.x | words.y) & cb_flags.w); }

void store_unit(uint address, uint4 predicted, int2 residual) {
  const int4 sums = (int4)predicted + int4((residual.x << 16) >> 16, residual.x >> 16, (residual.y << 16) >> 16,
                                           residual.y >> 16);
  const uint4 pixels = (uint4)clamp(sums, 0, PIXEL_MAX);
#ifdef INTRA_8BIT
  dst_frame.Store(address, pixels.x | (pixels.y << 8) | (pixels.z << 16) | (pixels.w << 24));
#else
  dst_frame.Store2(address, uint2(PAIR(pixels.x, pixels.y), PAIR(pixels.z, pixels.w)));
#endif
}

// 7.11.2.3, a thread group for each block. The samples of a unit are filtered from seven others: the corner, the four above
// the unit and the two to its left. So the units of a diagonal are filtered together, one diagonal after the other: every
// eight threads have a column of units, each of them a sample of the unit. The residuals come in at the end, as the filter
// reads the samples without them.
void predict_filter(uint4 record, uint lane, uint group_x) {
#ifdef RAV1G_WGSL
  const uint gs_base = group_x * ((FILTER_WORDS + THREADS) * 4u);
#define FGS_LOAD(idx) gs_buf.Load(gs_base + ((idx) << 2))
#define FGS_STORE(idx, val) gs_buf.Store(gs_base + ((idx) << 2), (val))
#else
#define FGS_LOAD(idx) gs_words[idx]
#define FGS_STORE(idx, val) gs_words[idx] = (val)
#endif
  const uint width_log = record.z & 3;
  const uint above = (record.z >> 3) & 63;
  const uint left = (record.z >> 9) & 63;
  const uint flags = record.z >> 15;
  const uint columns = 1u << width_log;
  const uint rows = 2u << (flags & 3);
  const uint mode = (flags >> 2) & 7;
  const uint quads = columns * rows * 2;  // rows of four samples
  const uint pixel = record.x << 2;
  const uint residual_at = residual_address(record);
  const uint stride = u24((uint)cb_planes[0].x);
  const uint residual_stride = u24((uint)cb_planes[0].z);
  const bool none = (above | left) == 0;

  // Half of the threads load a sample of the row above, the others one of the left column. Behind its end an edge goes on
  // with its last sample; one that is not there is the first sample of the other.
  const bool from_left = lane >= THREADS / 2;
  const uint k = lane & (THREADS / 2 - 1);
  const uint to_above = pixel - stride;
  const uint to_left = pixel - SAMPLE_BYTES;
  const uint start_above = above ? to_above : to_left;
  const uint start_left = left ? to_left : to_above;
  const uint last_above = max(4 * (int)above - 1, 0);
  const uint last_left = max(4 * (int)left - 1, 0);
  const uint sample_at = (from_left ? start_left : start_above) +
                         (min(k, from_left ? last_left : last_above) & 31) * (from_left ? stride : SAMPLE_BYTES);
  const uint corner_at = pixel - (above ? stride : 0) - (left ? SAMPLE_BYTES : 0);
  // The residuals: for each thread those of up to four rows of four samples. Their loads are in branches and come first: all
  // loads behind these are asked for together.
  int2 residual[4];
  [unroll] for (uint r = 0; r < 4; ++r) {
    residual[r] = 0;
    [branch] if ((record.y & RECORD_CODED) != 0 && quads > r * THREADS) {
      const uint quad = min(lane + r * THREADS, quads - 1);
      residual[r] = (int2)residuals.Load2(residual_at + ((quad >> width_log) & 31) * residual_stride +
                                          (quad & (columns - 1)) * 8);
    }
  }
  const uint sample_word = load_word(sample_at);
  const uint corner_word = load_word(corner_at);
  const int4 taps0 = cb_filter[mode][lane & 7][0];
  const int4 taps1 = cb_filter[mode][lane & 7][1];
  const uint held = hold(taps0.xy | taps1.xy | residual[0] | residual[1] | residual[2] | residual[3]);

  // The unit in row r and column c of the block is at (FILTER_FIRST_ROW + r) * FILTER_ROW + (c + 1) * FILTER_UNIT, its upper
  // four samples and then the lower ones. The edges are in the units around the block.
  const uint slot_above = (FILTER_FIRST_ROW - 1) * FILTER_ROW + FILTER_UNIT + 4 + k + (k & 28);
  const uint slot_left = FILTER_FIRST_ROW * FILTER_ROW + 3 + (k >> 1) * FILTER_ROW + (k & 1) * 4;
  const uint beside = none ? (from_left ? PIXEL_MID + 1 : PIXEL_MID - 1) : sample_of(sample_word, sample_at);
  FGS_STORE(from_left ? slot_left : slot_above, beside | held);
  int corner = (int)(none ? PIXEL_MID : sample_of(corner_word, corner_at));

  // A thread filters its sample of the unit in row (diagonal - column). Before the first row of the block it does the same
  // with whatever is there, and keeps the result to itself; from the row above the block it gets the corner of its first
  // unit that way. Behind the last row and the last column nobody reads what the threads make.
  const uint column = lane >> 3;
  uint at = FILTER_FIRST_ROW * FILTER_ROW + FILTER_UNIT - column * (FILTER_ROW - FILTER_UNIT);
  const uint diagonals = columns + rows - 1;
#ifdef RAV1G_WGSL
#include "intra_filter_wgsl.h"
#else
  [loop] for (uint diagonal = 0; diagonal < diagonals; ++diagonal) {
    GroupMemoryBarrierWithGroupSync();
    const int above0 = (int)gs_words[at - FILTER_ROW + 4];
    const int above1 = (int)gs_words[at - FILTER_ROW + 5];
    const int above2 = (int)gs_words[at - FILTER_ROW + 6];
    const int above3 = (int)gs_words[at - FILTER_ROW + 7];
    const int left0 = (int)gs_words[at - FILTER_UNIT + 3];
    const int left1 = (int)gs_words[at - FILTER_UNIT + 7];
    const int sum = 8 + i24(taps0.x) * i24(corner) + i24(taps0.y) * i24(above0) + i24(taps0.z) * i24(above1) +
                    i24(taps0.w) * i24(above2) + i24(taps1.x) * i24(above3) + i24(taps1.y) * i24(left0) +
                    i24(taps1.z) * i24(left1);
    // Round2Signed(sum, 4) with the clip behind it, which makes zero of all that is below.
    gs_words[diagonal >= column ? at + (lane & 7) : FILTER_WORDS + lane] = (uint)clamp(sum >> 4, 0, PIXEL_MAX);
    corner = left1;
    at += FILTER_ROW;
  }
#endif
#ifdef RAV1G_WGSL
  DeviceMemoryBarrierWithGroupSync();
#else
  GroupMemoryBarrierWithGroupSync();
#endif

  [unroll] for (uint n = 0; n < 4; ++n) {
    [branch] if (quads > n * THREADS) {
      const uint quad = min(lane + n * THREADS, quads - 1);
      const uint row = (quad >> width_log) & 31;
      const uint x = quad & (columns - 1);
      const uint words =
          FILTER_FIRST_ROW * FILTER_ROW + FILTER_UNIT + (row >> 1) * FILTER_ROW + x * FILTER_UNIT + (row & 1) * 4;
      const uint4 predicted = uint4(FGS_LOAD(words), FGS_LOAD(words + 1), FGS_LOAD(words + 2), FGS_LOAD(words + 3));
      if (lane + n * THREADS < quads) store_unit(pixel + row * stride + x * UNIT_BYTES, predicted, residual[n]);
    }
  }
#undef FGS_LOAD
#undef FGS_STORE
}

[numthreads(THREADS, 1, 1)] void main(uint3 group
                                      : SV_GroupID, uint lane
                                      : SV_GroupIndex) {
  const uint4 record = pred_blocks.Load4((cb_lists[0].y + group.x) << 4);
  predict_filter(record, lane, group.x);
}
