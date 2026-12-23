/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// Intra prediction of the blocks of one step of the wavefront (AV1 7.11.2, without palette), chroma from luma (7.11.5),
// the blend of an inter-intra block (7.11.3.15), intra block copy (7.11.3.2), and the residual.
// INTRA_8BIT (intra_lean.hlsl): frames of 8-bit samples.
//
// A thread predicts four samples next to each other (of filter intra one after the other). The steps of a frame wait for
// each other and most of them have little work, so what a step takes is the time of its slowest thread group, and that is
// the number of instructions one wave executes and the loads it waits for one after the other. Hence:
// - A thread group is one wave of the console's GPU, and all of its blocks have one size and one kind of prediction:
//   the lists of a step are by both, and a list begins with a thread group of its own. The kind is a branch of the
//   whole group, and nothing of the other kinds is executed.
// - What a block's threads would all compute from its place, its mode and the frame's layout is in its record
//   (intra_record.h).
// - A thread asks for everything it needs from memory at once and only then looks at any of it.
// - Edges that are filtered or upsampled go through the group's memory as pairs of samples: one instruction works on
//   both halves of a word.

#include "int24.h"
#include "intra_record.h"

cbuffer IntraDataCommon : register(b0) {
  int4 cb_planes[3];
  int4 cb_flags;
  int4 cb_filter[5][8][2];
  int4 cb_mode_params_lut[16][7];
  int4 cb_sm_weight_arrays[128];
  // The weights of the smooth predictors again, four of a row's to a register (7.11.2.6).
  uint4 cb_smooth_rows[32];
};

#ifdef INTRA_FLOW
// Experiment: all steps of a frame in one dispatch. Its thread groups take the pieces of work (a thread group's worth each)
// from a counter, in the order of the steps, and wait for the step before that of the piece themselves.
// A piece: x: its first block; y: the logarithm of the threads of a block (bits 0 to 3), the kind (4 to 6), which 64 threads of a
// large block (7 to 10), the number of blocks (11 to 15); z: the addresses of the counter of its step (bits 0 to 15) and of that of the
// step before (16 to 31; 0: there is none); w: what the latter is when that step is done. The counters only ever count up; at 0 the
// pieces that were taken. cb_poll: 0: all threads look at the counter with a load, 1: one thread with an atomic operation.
// cb_looks: how often a thread group may look at counters, in all of its waits together: behind that it does its work without
// waiting. The picture is wrong then, but the dispatch ends, and the counters are what the next frame expects.
cbuffer IntraStep : register(b1) {
  uint cb_pieces;
  uint cb_first_ticket;
  uint cb_poll;
  uint cb_looks;
};
ByteAddressBuffer pieces : register(t3);
globallycoherent RWByteAddressBuffer dst_frame : register(u0);
globallycoherent RWByteAddressBuffer progress : register(u1);
groupshared uint gs_ticket;
static uint2 s_wait;
static uint s_looks;
static int2 s_residual;
#else
// The lists of the dispatch, two to a register. x and z: the list's first thread group (bits 0 to 15), the logarithm of
// the threads of one of its blocks (16 to 19) and its kind (20 to 22). y and w: its first block. A place without a list
// has 0xffff as the group and the block behind the last one, which is also cb_end.
#define LISTS 16
cbuffer IntraStep : register(b1) {
  uint4 cb_lists[LISTS / 2];
  uint cb_end;
};
RWByteAddressBuffer dst_frame : register(u0);
#endif

ByteAddressBuffer pred_blocks : register(t0);
ByteAddressBuffer residuals : register(t1);
ByteAddressBuffer wedge_mask : register(t2);

// Experiment: formulations of the branch by the kind. The console's shader compiler loses a comparison of the kind when
// another comparison is made between it and the branch (package 457: smooth, Paeth and copy blocks); WARP ends with an
// access violation at a switch with barriers in it.
// 0: a chain of branches; 1: a switch, the filter blocks in it; 2: a chain of branches whose condition is each lane's own for
// all the compiler knows; 3: a switch of that; 4: a switch behind a branch for the filter blocks.
// From 5 on: as 2, with small blocks of an angle as a kind of their own, in other orders. 5: a chain with DC first; 6: the filter
// first, then a tree; 7: DC and chroma from luma first, then a tree; 8: as 7 with a shorter sum in filter intra.
#ifndef INTRA_VARIANT
#define INTRA_VARIANT 2
#endif

#define KIND_COPY 0  // V and H without an angle delta, intra block copy
#define KIND_DC 1
#define KIND_CFL 2  // chroma from luma
#define KIND_SMOOTH 3
#define KIND_PAETH 4
#define KIND_ANGLE 5  // the other directional modes
#define KIND_FILTER 6  // filter intra: a thread group for each block, of any size
#define KIND_ANGLE_SMALL 7  // KIND_ANGLE, blocks of up to 64 samples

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

// Two samples in a word: halves of 16 bits.
#define PAIR(low, high) ((low) | ((high) << 16))
#define REPEAT(sample) ((sample) * 0x10001u)

// A block of a directional mode has eight words for each of its threads: two for the raw edges, six for the prepared
// ones. The sums of a DC and of a block of chroma from luma are in the first words of the block's first thread. A block
// of filter intra has all of its samples there, a word each, in units of 4x2 samples (predict_filter).
#define RAW_WORDS 2
#define EDGE_WORDS 6
#define FILTER_UNIT 8                       // words from a unit to the one beside it
#define FILTER_ROW ((8 + 1) * FILTER_UNIT)  // and to the one below: up to 8 units, and one for the left column
#define FILTER_FIRST_ROW 8                  // the rows in front of the block's first one
#define FILTER_WORDS ((FILTER_FIRST_ROW + 16 + 7) * FILTER_ROW)
groupshared uint gs_words[FILTER_WORDS + THREADS];

struct Block {
  uint pixel;   // the address of the block's first sample
  uint stride;  // of its plane
  uint above;   // units of four samples of the row above that are there, and of the left column
  uint left;
  uint bw;
  uint bh;
  uint x;  // of the thread: its unit of four samples in the row, and its row
  uint y;
  uint residual;  // the address of the thread's residuals
  bool coded;     // it has some
};

// The first sample of a word of the frame, and its last one.
uint first_sample(uint word) { return word & ((1u << (8 * SAMPLE_BYTES)) - 1); }
uint last_sample(uint word) { return word >> (32 - 8 * SAMPLE_BYTES); }

// The word a sample is in, and the sample out of it.
uint load_word(uint address) { return dst_frame.Load(address & ~3u); }
uint sample_of(uint word, uint address) { return (word >> ((address & 3) << 3)) & ((1u << (8 * SAMPLE_BYTES)) - 1); }

// The residuals of the thread's four samples. All threads without any read the same word of the buffer for nothing: a
// branch would put the load behind it and behind the constants its address needs.
int2 read_residual(Block block) {
  const int2 words = (int2)residuals.Load2(block.coded ? block.residual : 0);
  return block.coded ? words : 0;
}
int2 load_residual(Block block) {
#ifdef INTRA_FLOW
  return s_residual;
#else
  return read_residual(block);
#endif
}

// Always 0, which the compiler can't know. A prediction adds it to something it needs before the wave goes on: otherwise a
// compiler may move a load down to where its value is used first, that of the residuals behind the whole prediction,
// and the wave waits for the memory once more.
uint hold(int2 words) { return (uint)((words.x | words.y) & cb_flags.w); }

// Until the step before this one is done. words: what does not depend on it and takes time: it is there before the wait.
void wait_for_records(int2 words) {
#ifdef INTRA_FLOW
  const uint held = hold(words | s_residual);
  [branch] if (s_wait.x != 0) {
    [branch] if (cb_poll == 0) {
      // (The address is another one each time for all the compiler knows: it can't take the load out of the loop.)
      [loop] while (progress.Load(s_wait.x + held + hold((int2)(int)s_looks)) != s_wait.y && s_looks < cb_looks) ++s_looks;
    } else {
      uint value;
      [loop] do {
        value = 0;
        if (WaveIsFirstLane()) progress.InterlockedOr(s_wait.x + held, 0, value);
        value = WaveReadLaneFirst(value);
      } while (value != s_wait.y && ++s_looks < cb_looks);
    }
  }
  DeviceMemoryBarrier();
#endif
}
void wait_for_step(Block block, int2 words) {
#ifdef INTRA_FLOW
  s_residual = read_residual(block);
  wait_for_records(words);
#endif
}

#ifdef INTRA_8BIT
typedef uint Unit;  // four samples as they are in the frame
Unit load_unit(uint address) { return dst_frame.Load(address); }
uint4 samples_of(Unit unit) { return uint4(unit & 255, (unit >> 8) & 255, (unit >> 16) & 255, unit >> 24); }
uint last_of(Unit unit) { return unit >> 24; }
#else
typedef uint2 Unit;
Unit load_unit(uint address) { return dst_frame.Load2(address); }
uint4 samples_of(Unit unit) { return uint4(unit.x & 0xffff, unit.x >> 16, unit.y & 0xffff, unit.y >> 16); }
uint last_of(Unit unit) { return unit.y >> 16; }
#endif

// Four samples of the row above, from 4 * unit on. Where it ends its last sample goes on; without a row above all of it
// is the first sample of the left column (7.11.2), which is the last one of the unit beside the block.
uint above_address(Block block, uint unit) {
  const uint row = block.pixel - block.stride + min(unit, block.above - 1) * UNIT_BYTES;
  return block.above ? row : block.pixel - UNIT_BYTES;
}
uint4 above_samples(Block block, uint unit, Unit loaded) {
  const uint4 samples = samples_of(loaded);
  const uint4 row = unit < block.above ? samples : samples.wwww;
  return (block.above | block.left) ? row : PIXEL_MID - 1;
}

// A sample of the left column. Behind its end the last one goes on; without a left column it is the first sample above.
uint left_address(Block block, uint row) {
  const uint column = block.pixel - 4 + (min(row, 4 * block.left - 1) & 127) * u24(block.stride);
  return block.left ? column : block.pixel - block.stride;
}
uint left_sample(Block block, uint word) {
  const uint sample = block.left ? last_sample(word) : first_sample(word);
  return (block.above | block.left) ? sample : PIXEL_MID + 1;
}

// ---------------------------------------------------------------------------------------------------------------------
// Copies
// ---------------------------------------------------------------------------------------------------------------------

// Five samples from an address on that may lie inside a word.
void load_five(uint address, out uint samples[5]) {
  const uint shift = (address & 3) << 3;
#ifdef INTRA_8BIT
  const uint2 words = dst_frame.Load2(address & ~3u);
  const uint low = (words.x >> shift) | ((words.y << 8) << (24 - shift));
  const uint high = words.y >> shift;
  samples[0] = low & 255;
  samples[1] = (low >> 8) & 255;
  samples[2] = (low >> 16) & 255;
  samples[3] = low >> 24;
  samples[4] = high & 255;
#else
  const uint3 words = dst_frame.Load3(address & ~3u);
  const uint low = (words.x >> shift) | ((words.y << 8) << (24 - shift));
  const uint high = (words.y >> shift) | ((words.z << 8) << (24 - shift));
  samples[0] = low & 0xffff;
  samples[1] = low >> 16;
  samples[2] = high & 0xffff;
  samples[3] = high >> 16;
  samples[4] = (words.z >> shift) & 0xffff;
#endif
}

// Intra block copy (7.11.3.2 with the filter of half a sample, 7.11.3.4): the four samples from address on, or between
// them and their neighbours to the right and in the next row.
uint4 predict_block_copy(uint address, uint stride, bool half_x, bool half_y) {
  uint row0[5];
  uint row1[5];
  load_five(address, row0);
  load_five(address + (half_y ? stride : 0), row1);
  // Both rows and both columns count, the same one twice where there is no half sample.
  uint4 pixels;
  [unroll] for (uint i = 0; i < 4; ++i) {
    const uint column = row0[i] + row1[i];
    pixels[i] = (column + (half_x ? row0[i + 1] + row1[i + 1] : column) + 2) >> 2;
  }
  return pixels;
}

// V takes four samples of the row above, H one of the left column four times: the last one of the unit beside the block.
uint4 predict_copy(Block block, uint flags, uint source, out int2 residual) {
  const bool horizontal = (flags & COPY_HORIZONTAL) != 0;
  const bool block_copy = (flags & COPY_BLOCK) != 0;
  const uint beside = block.pixel - UNIT_BYTES + (min(block.y, 4 * block.left - 1) & 63) * u24(block.stride);
  const uint left_unit = block.left ? beside : block.pixel - block.stride;
  const uint copied = (source & 0x3fffffff) * SAMPLE_BYTES + block.y * u24(block.stride) + block.x * UNIT_BYTES;
  const uint address = block_copy ? copied : horizontal ? left_unit : above_address(block, block.x);
  wait_for_step(block, (int2)uint2(address, copied));
  const uint4 samples = samples_of(load_unit(address & ~3u));
  residual = load_residual(block);
  const uint left = block.left ? samples.w : samples.x;
  const uint4 above = block.x < block.above ? samples : samples.wwww;
  uint4 pixels = horizontal ? (uint4)left : above;
  if ((block.above | block.left) == 0) pixels = horizontal ? PIXEL_MID + 1 : PIXEL_MID - 1;
  pixels += hold(residual);
  [branch] if (block_copy)
    pixels = predict_block_copy(copied, block.stride, ((source >> 30) & 1) != 0, (source >> 31) != 0);
  return pixels;
}

// ---------------------------------------------------------------------------------------------------------------------
// Means
// ---------------------------------------------------------------------------------------------------------------------

// The luma under four samples of chroma (7.11.5): the sum of each one's 2x2 samples, doubled. Where the luma ends its
// last column and its last row of 2x2 go on. units: of four luma samples that are there, in x and in y.
uint4 load_luma(uint luma, uint2 units, uint x, uint y) {
  const uint stride = u24((uint)cb_planes[0].x);
  const uint unit = 2 * x;
  const uint row = min(2 * y, 4 * units.y - 2) & 63;
  const uint address = luma + min(unit, units.x - 1) * UNIT_BYTES + row * stride;
  uint4 pairs;
#ifdef INTRA_8BIT
  const uint2 row0 = dst_frame.Load2(address);
  const uint2 row1 = dst_frame.Load2(address + stride);
  // The even and the odd samples of a word are halves of two words: their sums are those of the pairs.
  const uint2 sums = (row0 & 0xff00ff) + ((row0 >> 8) & 0xff00ff) + (row1 & 0xff00ff) + ((row1 >> 8) & 0xff00ff);
  pairs = uint4(sums.x & 0xffff, sums.x >> 16, sums.y & 0xffff, sums.y >> 16);
#else
  const uint4 row0 = dst_frame.Load4(address);
  const uint4 row1 = dst_frame.Load4(address + stride);
  const uint4 sums = row0 + row1;
  pairs = (sums & 0xffff) + (sums >> 16);
#endif
  const bool second = unit + 1 < units.x;
  const bool first = unit < units.x;
  pairs.x = first ? pairs.x : pairs.y;
  pairs.z = second ? pairs.z : pairs.y;
  pairs.w = second ? pairs.w : pairs.y;
  return pairs << 1;
}

int chroma_from_luma(int dc, int luma, int mean, int alpha) {
  const int scaled = i24(luma - mean) * i24(alpha);
  // Round2Signed(scaled, 6)
  return clamp(dc + ((scaled + (scaled >> 31) + 32) >> 6), 0, PIXEL_MAX);
}

// What a thread adds to the sum of the edges: the first min(64, threads of the block) of a group add them up, each group
// of a large block for itself. wi: of the thread among those.
uint edge_part(Block block, uint wi, Unit unit, uint word) {
  const uint4 above = samples_of(unit);
  const uint above_sum = wi < block.above ? above.x + above.y + above.z + above.w : 4 * above.w;
  const uint above_part = block.above && wi < (block.bw >> 2) ? above_sum : 0;
  const uint left_part = block.left && wi < block.bh ? last_sample(word) : 0;
  return above_part + left_part;
}

// 7.11.2.5: the mean of the edges that are there, rounded. The sum is below 2^17 and there are at most 128 samples: a
// quotient of the two is at least 1/128 away from the next integer or that integer, much more than the error of the
// reciprocal.
uint mean_of_edges(Block block, uint sum) {
  const uint count = (block.above ? block.bw : 0) + (block.left ? block.bh : 0);
  const float inverse = rcp((float)count);
  return count ? (uint)((float)sum * inverse + 0.502f) : PIXEL_MID;
}

uint4 predict_dc(Block block, uint lane, uint at, out int2 residual) {
  const uint wi = at & (THREADS - 1);
  const uint sum = lane - wi;
  gs_words[lane] = 0;
  GroupMemoryBarrierWithGroupSync();
  const uint unit_at = above_address(block, min(wi, (block.bw >> 2) - 1));
  const uint word_at = left_address(block, min(wi, block.bh - 1));
  wait_for_step(block, (int2)uint2(unit_at, word_at));
  const Unit unit = load_unit(unit_at);
  const uint word = dst_frame.Load(word_at);
  residual = load_residual(block);
  InterlockedAdd(gs_words[sum], edge_part(block, wi, unit, word) + hold(residual));
  GroupMemoryBarrierWithGroupSync();
  return mean_of_edges(block, gs_words[sum]);
}

uint4 predict_cfl(Block block, uint flags, uint luma_address, uint lane, uint at, uint area_log, out int2 residual) {
  const uint wi = at & (THREADS - 1);
  const uint sums = (lane - wi) * 2;
  gs_words[lane * 2] = 0;
  gs_words[lane * 2 + 1] = 0;
  GroupMemoryBarrierWithGroupSync();
  const uint unit_at = above_address(block, min(wi, (block.bw >> 2) - 1));
  const uint word_at = left_address(block, min(wi, block.bh - 1));
  wait_for_step(block, (int2)uint2(unit_at | luma_address, word_at));
  const Unit unit = load_unit(unit_at);
  const uint word = dst_frame.Load(word_at);
  const uint4 luma = load_luma(luma_address, uint2((flags >> 6) & 15, (flags >> 10) & 15), block.x, block.y);
  residual = load_residual(block);
  InterlockedAdd(gs_words[sums], edge_part(block, wi, unit, word) + hold(residual));
  InterlockedAdd(gs_words[sums + 1], luma.x + luma.y + luma.z + luma.w);
  GroupMemoryBarrierWithGroupSync();
  const uint dc = mean_of_edges(block, gs_words[sums]);
  const int mean = (int)((gs_words[sums + 1] + (2u << area_log)) >> (area_log + 2));
  const int alpha = (int)(flags & 63) - 16;
  return uint4(chroma_from_luma(dc, luma.x, mean, alpha), chroma_from_luma(dc, luma.y, mean, alpha),
               chroma_from_luma(dc, luma.z, mean, alpha), chroma_from_luma(dc, luma.w, mean, alpha));
}

// ---------------------------------------------------------------------------------------------------------------------
// Smooth predictors and Paeth
// ---------------------------------------------------------------------------------------------------------------------

// 7.11.2.2. The distances are small integers, exact as floats, of which an instruction takes the absolute value for
// nothing.
uint paeth(uint above, uint left, uint corner) {
  const float to_left = (float)((int)above - (int)corner);
  const float to_above = (float)((int)left - (int)corner);
  const float to_corner = to_left + to_above;
  const uint other = abs(to_above) <= abs(to_corner) ? above : corner;
  return abs(to_left) <= min(abs(to_above), abs(to_corner)) ? left : other;
}

uint4 predict_paeth(Block block, out int2 residual) {
  // With both edges there the corner is a sample of its own; else the first one of the edge that is there.
  const uint corner_at = block.pixel - (block.above ? block.stride : 0) - (block.left ? SAMPLE_BYTES : 0);
  const uint unit_at = above_address(block, block.x);
  const uint word_at = left_address(block, block.y);
  wait_for_step(block, (int2)uint2(unit_at | corner_at, word_at));
  const Unit unit = load_unit(unit_at);
  const uint word = dst_frame.Load(word_at);
  const uint corner_word = load_word(corner_at);
  residual = load_residual(block);
  const uint4 above = above_samples(block, block.x, unit);
  const uint left = left_sample(block, word);
  const uint corner = (block.above | block.left) ? sample_of(corner_word, corner_at) : PIXEL_MID;
  return uint4(paeth(above.x, left, corner), paeth(above.y, left, corner), paeth(above.z, left, corner),
               paeth(above.w, left, corner)) + hold(residual);
}

// 7.11.2.6. flags: 1 for the predictor along the columns, 2 along the rows, 3 for both.
uint4 predict_smooth(Block block, uint flags, out int2 residual) {
  const uint unit_at = above_address(block, block.x);
  const uint word_at = left_address(block, block.y);
  // The last sample of the row above and of the left column.
  const uint right_at = above_address(block, (block.bw >> 2) - 1) + UNIT_BYTES - 4;
  const uint bottom_at = left_address(block, block.bh - 1);
#ifdef INTRA_FLOW
  const uint weight = (uint)cb_sm_weight_arrays[block.bh + block.y].x;
  const uint4 weights_h = cb_smooth_rows[(block.bw >> 2) + block.x];
  wait_for_step(block, (int2)uint2(unit_at | right_at | weight, word_at | bottom_at | weights_h.x));
#endif
  const Unit unit = load_unit(unit_at);
  const uint word = dst_frame.Load(word_at);
  const uint word_right = dst_frame.Load(right_at);
  const uint word_bottom = dst_frame.Load(bottom_at);
#ifndef INTRA_FLOW
  const uint weight = (uint)cb_sm_weight_arrays[block.bh + block.y].x;
  const uint4 weights_h = cb_smooth_rows[(block.bw >> 2) + block.x];
#endif
  residual = load_residual(block);

  const uint4 above = above_samples(block, block.x, unit);
  const uint left = left_sample(block, word);
  const uint right = (block.above | block.left) ? last_sample(word_right) : PIXEL_MID - 1;
  const uint bottom = left_sample(block, word_bottom);
  // One of the two predictors alone counts twice, so that all sums are divided by 512.
  const uint alone = flags == 3 ? 0 : 1;
  const uint weight_v = (flags & 1) ? (weight & 511) << alone : 0;
  const uint weight_bottom = (flags & 1) ? ((256 - weight) & 511) << alone : 0;
  const uint weight_right = (flags & 2) ? 256u << alone : 0;
  const int slope = (flags & 2) ? (int)(left - right) << alone : 0;
  const uint row = weight_bottom * bottom + weight_right * right + 256 + hold(residual);
  return (weight_v * (above & 0xffff) + row + (uint4)((int4)(weights_h & 511) * slope)) >> 9;
}

// ---------------------------------------------------------------------------------------------------------------------
// Directional modes
// ---------------------------------------------------------------------------------------------------------------------

// 7.11.2.12: the intra edge filter for the two samples of `pair`, between the pairs before and behind it, 16 times. The
// kernels are (0 4 8 4 0), (0 5 6 5 0) and (2 4 4 4 2), so no half of a word gets above 16 * 1023 + 8.
uint filter_pair(uint before, uint pair, uint behind, uint strength) {
  const uint inner = ((before >> 16) | (pair << 16)) + ((pair >> 16) | (behind << 16));
  uint more = (before + behind) << 1;
  if (strength == 2) more = inner + (pair << 1);
  if (strength == 1) more = pair << 2;
  const uint sum = ((inner + pair) << 2) + more + 0x80008;
  return strength ? sum : pair << 4;
}

// 7.11.2.11: the samples between the last one of `before` and the first of `pair`, and between the two of `pair`.
uint2 upsample_pair(uint before, uint pair, uint behind) {
  // Each half of the sum gets 16 * 128 added, so that it is never below zero.
  const uint both = ((before >> 16) | (pair << 16)) + pair;
  const uint sum = (both << 3) + both - (before + ((pair >> 16) | (behind << 16))) + 0x8080808;
  return (uint2)(clamp((int2)uint2((sum >> 4) & 0xfff, sum >> 20), 128, 128 + PIXEL_MAX) - 128);
}

uint4 predict_angle(Block block, uint flags, uint angle, uint lane, uint at, uint area_log, const bool small,
                    out int2 residual) {
  // The angle: the steps along the row above and along the left column in 64ths of a sample a row or column, both
  // negative between 90 and 180 degrees; whether an edge is upsampled; the strengths of its filter; that of the corner.
  const int dx = ((int)angle << 21) >> 21;
  const int dy = ((int)angle << 10) >> 21;
  const uint shift_above = (angle >> 22) & 1;
  const uint shift_left = (angle >> 23) & 1;
  // An edge is upsampled only in blocks of w + h <= 16, and the corner is filtered only in those of 24 and more: a group
  // has blocks of one size, and never both.

  // The raw edges are pairs of samples, one a thread: first those of the row above, then those of the left column. More
  // threads than pairs go on with the left column. Nothing reads what they make of it, and it has words of its own.
  const uint wi = at & (THREADS - 1);
  const uint first = lane - wi;
  const uint pairs_above = flags & 127;
  const uint pairs = (block.bw + block.bh) >> 1;
  const bool from_left = wi >= pairs_above;
  const uint k = from_left ? wi - pairs_above : wi;
  const uint units = from_left ? block.left : block.above;

  // Without one edge all of it is the first sample of the other one, and so is the corner.
  const uint to_above = block.pixel - block.stride;
  const uint to_left = block.pixel - SAMPLE_BYTES;
  const uint start_above = (angle & ANGLE_ABOVE_IS_LEFT) ? to_left : to_above;
  const uint start_left = (angle & ANGLE_LEFT_IS_ABOVE) ? to_above : to_left;
  const uint corner_at = start_above - ((flags >> 15) & 1) * SAMPLE_BYTES;
  const bool none = (flags >> 16) != 0;
  const uint start = from_left ? start_left : start_above;
  const uint step = u24(from_left ? block.stride : SAMPLE_BYTES);
  const int last = max((int)(4 * units) - 1, 0);
  const uint low_at = start + (min((int)(2 * k), last) & 127) * step;
  const uint high_at = start + (min((int)(2 * k + 1), last) & 127) * step;
  const bool corner_filter = (angle & ANGLE_CORNER_FILTER) != 0;
  wait_for_step(block, (int2)uint2(low_at | corner_at, high_at));
  uint above_word = 0;
  uint left_word = 0;
  [branch] if (!small) {
    above_word = load_word(corner_filter ? start_above : corner_at);
    left_word = load_word(corner_filter ? start_left : corner_at);
  }
  const uint low_word = load_word(low_at);
  const uint high_word = load_word(high_at);
  const uint corner_word = load_word(corner_at);
  residual = load_residual(block);

  uint pair = PAIR(sample_of(low_word, low_at), sample_of(high_word, high_at));
  if (none) pair = from_left ? REPEAT(PIXEL_MID + 1) : REPEAT(PIXEL_MID - 1);
  uint corner = none ? PIXEL_MID : sample_of(corner_word, corner_at);
  [branch] if (!small) {  // 7.11.2.7 (without any edge the two others are the corner less and plus one)
    const uint sides = none ? 2 * PIXEL_MID : sample_of(above_word, start_above) + sample_of(left_word, start_left);
    corner = corner_filter ? (5 * sides + 6 * corner + 8) >> 4 : corner;
  }
  // In front of each edge is the corner, twice: the first thread of the edge writes it.
  const uint words = first * (RAW_WORDS + EDGE_WORDS);
  const uint slot = words + 1 + wi + (from_left ? 1 : 0);
  gs_words[k ? slot : slot - 1] = REPEAT(corner);
  gs_words[slot] = pair | hold(residual);
  GroupMemoryBarrierWithGroupSync();

  // The prepared edges, a sample a word: the row above, then the left column. The corner is in front of both, and behind
  // the last sample above there is a word for the predictor to read and not to use.
  const uint shift = from_left ? shift_left : shift_above;
  const uint edges = words + (RAW_WORDS << min(area_log, 6u)) + 2;
  const uint edges_left = edges + ((flags >> 7) & 255);
  const uint edge = (from_left ? edges_left : edges) + (k << (1 + shift));
  const bool ends = wi + 1 == (from_left ? pairs : pairs_above);
  const uint before = gs_words[slot - 1];
  const uint next = gs_words[ends ? slot : slot + 1];
  const uint behind = ends ? (pair >> 16) | (pair & 0xffff0000) : next;
  // Between 90 and 180 degrees the filter ends with the samples that are there (numPx of 7.11.2.4). In the other modes
  // all samples behind them are the same, and so is what the filter makes of them.
  const uint coded_strength = (angle >> (from_left ? 26 : 24)) & 3;
  const uint strength = (angle & ANGLE_BETWEEN) && k >= 2 * units ? 0 : coded_strength;
  const uint sum = filter_pair(before, pair, behind, strength);
  uint2 pixel_pair = uint2((sum >> 4) & 0xfff, sum >> 20);
  gs_words[k ? edge : edge - 1 - shift] = corner;
  [branch] if (small) {
    // Upsampled: the sample between, one of the pair, the next between, the other of the pair.
    const uint2 between = upsample_pair(before, pair, behind);
    gs_words[edge + 1 + shift] = shift ? pair >> 16 : pixel_pair.y;
    gs_words[edge - shift] = shift ? between.x : pixel_pair.x;
    pixel_pair = shift ? uint2(pair & 0xffff, between.y) : pixel_pair;
  }
  gs_words[edge] = pixel_pair.x;
  gs_words[edge + 1] = pixel_pair.y;
  GroupMemoryBarrierWithGroupSync();

  // A place on an edge, in 64ths of a word of the group's memory. All three ranges of angles (7.11.2.4) are the same: a
  // sample is between two of the row above unless that is in front of the corner, then between two of the left column.
  const int origin_above = (int)(edges << 6);
  const int origin_left = (int)(edges_left << 6);
  const int first_above = origin_above + (((int)(block.x << 8) + ((int)(block.y & 63) + 1) * dx) << shift_above);
  const int first_left = origin_left + (((int)(block.y << 6) + ((int)(4 * (block.x & 15)) + 1) * dy) << shift_left);
  const int step_above = 64 << shift_above;
  const int step_left = dy << shift_left;
  // The first place on the row above: from the corner on; none above 180 degrees. The last one: the end of the only edge
  // that is used, or of the second one (between 90 and 180 degrees no place comes near the end of the first).
  const int begin = pairs_above ? origin_above - step_above : 0x7fffffff;
  const int end = pairs_above == pairs ? origin_above + (int)((2 * pairs - 1) << (6 + shift_above))
                                       : origin_left + (int)((2 * (pairs - pairs_above) - 1) << (6 + shift_left));

  uint4 pixels = 0;
  [unroll] for (int i = 0; i < 4; ++i) {
    const int on_above = first_above + i * step_above;
    const int on_left = first_left + i * step_left;
    const uint place = (uint)min(on_above >= begin ? on_above : on_left, end);
    const uint word = place >> 6;
    const int p0 = (int)gs_words[word];
    const int p1 = (int)gs_words[word + 1];
    const int fraction = (int)((place >> 1) & 31);
    pixels[i] = (uint)(p0 + ((i24(p1 - p0) * fraction + 16) >> 5));
  }
  return pixels;
}

// ---------------------------------------------------------------------------------------------------------------------
// Filter intra
// ---------------------------------------------------------------------------------------------------------------------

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
void predict_filter(uint4 record, uint lane) {
  const uint width_log = record.z & 3;
  const uint above = (record.z >> 3) & 63;
  const uint left = (record.z >> 9) & 63;
  const uint flags = record.z >> 15;
  const uint columns = 1u << width_log;
  const uint rows = 2u << (flags & 3);
  const uint mode = (flags >> 2) & 7;
  const uint quads = columns * rows * 2;  // rows of four samples
  const uint pixel = record.x << 2;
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
      residual[r] = (int2)residuals.Load2((record.y << 3) + ((quad >> width_log) & 31) * residual_stride +
                                          (quad & (columns - 1)) * 8);
    }
  }
#ifdef INTRA_FLOW
  const int4 taps0 = cb_filter[mode][lane & 7][0];
  const int4 taps1 = cb_filter[mode][lane & 7][1];
  const uint held = hold(taps0.xy | taps1.xy | residual[0] | residual[1] | residual[2] | residual[3]);
  s_residual = 0;
  wait_for_records(taps0.xy | taps1.xy | residual[0] | residual[1] | residual[2] | residual[3] | (int2)uint2(sample_at, corner_at));
  const uint sample_word = load_word(sample_at);
  const uint corner_word = load_word(corner_at);
#else
  const uint sample_word = load_word(sample_at);
  const uint corner_word = load_word(corner_at);
  const int4 taps0 = cb_filter[mode][lane & 7][0];
  const int4 taps1 = cb_filter[mode][lane & 7][1];
  const uint held = hold(taps0.xy | taps1.xy | residual[0] | residual[1] | residual[2] | residual[3]);
#endif

  // The unit in row r and column c of the block is at (FILTER_FIRST_ROW + r) * FILTER_ROW + (c + 1) * FILTER_UNIT, its upper
  // four samples and then the lower ones. The edges are in the units around the block.
  const uint slot_above = (FILTER_FIRST_ROW - 1) * FILTER_ROW + FILTER_UNIT + 4 + k + (k & 28);
  const uint slot_left = FILTER_FIRST_ROW * FILTER_ROW + 3 + (k >> 1) * FILTER_ROW + (k & 1) * 4;
  const uint beside = none ? (from_left ? PIXEL_MID + 1 : PIXEL_MID - 1) : sample_of(sample_word, sample_at);
  gs_words[from_left ? slot_left : slot_above] = beside | held;
  int corner = (int)(none ? PIXEL_MID : sample_of(corner_word, corner_at));

  // A thread filters its sample of the unit in row (diagonal - column). Before the first row of the block it does the same
  // with whatever is there, and keeps the result to itself; from the row above the block it gets the corner of its first
  // unit that way. Behind the last row and the last column nobody reads what the threads make.
  const uint column = lane >> 3;
  uint at = FILTER_FIRST_ROW * FILTER_ROW + FILTER_UNIT - column * (FILTER_ROW - FILTER_UNIT);
  const uint diagonals = columns + rows - 1;
  [loop] for (uint diagonal = 0; diagonal < diagonals; ++diagonal) {
    GroupMemoryBarrierWithGroupSync();
    const int above0 = (int)gs_words[at - FILTER_ROW + 4];
    const int above1 = (int)gs_words[at - FILTER_ROW + 5];
    const int above2 = (int)gs_words[at - FILTER_ROW + 6];
    const int above3 = (int)gs_words[at - FILTER_ROW + 7];
    const int left0 = (int)gs_words[at - FILTER_UNIT + 3];
    const int left1 = (int)gs_words[at - FILTER_UNIT + 7];
#if INTRA_VARIANT == 8
    // Three sums next to each other instead of one behind the other.
    const int sum0 = mad(i24(taps0.y), i24(above0), i24(taps0.x) * i24(corner));
    const int sum1 = mad(i24(taps0.w), i24(above2), i24(taps0.z) * i24(above1));
    const int sum2 = mad(i24(taps1.y), i24(left0), mad(i24(taps1.x), i24(above3), 8));
    const int sum = mad(i24(taps1.z), i24(left1), sum0) + sum1 + sum2;
#else
    const int sum = 8 + i24(taps0.x) * i24(corner) + i24(taps0.y) * i24(above0) + i24(taps0.z) * i24(above1) +
                    i24(taps0.w) * i24(above2) + i24(taps1.x) * i24(above3) + i24(taps1.y) * i24(left0) +
                    i24(taps1.z) * i24(left1);
#endif
    // Round2Signed(sum, 4) with the clip behind it, which makes zero of all that is below.
    gs_words[diagonal >= column ? at + (lane & 7) : FILTER_WORDS + lane] = (uint)clamp(sum >> 4, 0, PIXEL_MAX);
    corner = left1;
    at += FILTER_ROW;
  }
  GroupMemoryBarrierWithGroupSync();

  [unroll] for (uint n = 0; n < 4; ++n) {
    [branch] if (quads > n * THREADS) {
      const uint quad = min(lane + n * THREADS, quads - 1);
      const uint row = (quad >> width_log) & 31;
      const uint x = quad & (columns - 1);
      const uint words =
          FILTER_FIRST_ROW * FILTER_ROW + FILTER_UNIT + (row >> 1) * FILTER_ROW + x * FILTER_UNIT + (row & 1) * 4;
      const uint4 predicted = uint4(gs_words[words], gs_words[words + 1], gs_words[words + 2], gs_words[words + 3]);
      if (lane + n * THREADS < quads) store_unit(pixel + row * stride + x * UNIT_BYTES, predicted, residual[n]);
    }
  }
}

// ---------------------------------------------------------------------------------------------------------------------

// Inter-intra: 7.11.3.14 with the mask at record.w.
uint4 blended(uint4 pixels, uint4 record, uint at, uint address) {
  [branch] if (record.x & RECORD_BLEND) {
    const uint masks = wedge_mask.Load((record.w << 6) + at * 4);
    const uint4 mask = uint4(masks & 255, (masks >> 8) & 255, (masks >> 16) & 255, masks >> 24);
    const uint4 inter = samples_of(load_unit(address));
    pixels = ((pixels & 0xffff) * mask + inter * (64 - mask) + 32) >> 6;
  }
  return pixels;
}

// The work of a thread group: blocks of 1 << area_log threads each, from `first` on; those from `behind` on are not its own.
// thread: of the thread among all threads of those blocks.
void predict(uint kind_of_group, uint first, uint behind_list, uint thread, uint area_log, uint lane) {
  const uint number = first + (thread >> area_log);
  // The threads behind the last block of a list do the work of that block again, and store nothing.
  const uint4 record = pred_blocks.Load4(min(number, behind_list - 1) << 4);
#if INTRA_VARIANT >= 5
  const uint kind = (kind_of_group == KIND_ANGLE && area_log <= 4 ? KIND_ANGLE_SMALL : kind_of_group) | hold((int2)record.xy);
#elif INTRA_VARIANT == 2 || INTRA_VARIANT == 3
  const uint kind = kind_of_group | hold((int2)record.xy);
#else
  const uint kind = kind_of_group;
#endif
#if INTRA_VARIANT == 0 || INTRA_VARIANT == 2 || INTRA_VARIANT == 4 || INTRA_VARIANT == 6
  [branch] if (kind == KIND_FILTER) {
    predict_filter(record, lane);
    return;
  }
#endif
  const uint at = thread & ((1u << area_log) - 1);

  Block block;
  const uint width_log = record.z & 7;
  const bool chroma = (record.x & RECORD_CHROMA) != 0;
  block.pixel = record.x << 2;
  block.stride = (uint)(chroma ? cb_planes[1].x : cb_planes[0].x);
  block.above = (record.z >> 3) & 63;
  block.left = (record.z >> 9) & 63;
  block.bw = 4u << width_log;
  block.bh = (1u << area_log) >> width_log;
  block.y = (at >> width_log) & 63;
  block.x = at & ((1u << width_log) - 1);
  block.residual = (record.y << 3) + block.y * u24((uint)(chroma ? cb_planes[1].z : cb_planes[0].z)) + block.x * 8;
  block.coded = (record.y & RECORD_CODED) != 0;
  const uint flags = record.z >> 15;
  const uint address = block.pixel + block.y * u24(block.stride) + block.x * UNIT_BYTES;

  uint4 pixels = 0;
  int2 residual = 0;
  bool stores = number < behind_list;
#if INTRA_VARIANT == 5
  [branch] if (kind == KIND_DC) {
    pixels = blended(predict_dc(block, lane, at, residual), record, at, address);
  } else [branch] if (kind == KIND_FILTER) {
    predict_filter(record, lane);
    stores = false;
  } else [branch] if (kind == KIND_CFL) {
    pixels = predict_cfl(block, flags, record.w << 2, lane, at, area_log, residual);
  } else [branch] if (kind == KIND_SMOOTH) {
    pixels = blended(predict_smooth(block, flags, residual), record, at, address);
  } else [branch] if (kind == KIND_ANGLE) {
    pixels = predict_angle(block, flags, record.w, lane, at, area_log, false, residual);
  } else [branch] if (kind == KIND_ANGLE_SMALL) {
    pixels = predict_angle(block, flags, record.w, lane, at, area_log, true, residual);
  } else [branch] if (kind == KIND_PAETH) {
    pixels = predict_paeth(block, residual);
  } else {
    pixels = blended(predict_copy(block, flags, record.w, residual), record, at, address);
  }
#elif INTRA_VARIANT >= 6
  [branch] if (kind - KIND_DC <= KIND_CFL - KIND_DC) {
    [branch] if (kind == KIND_DC) {
      pixels = blended(predict_dc(block, lane, at, residual), record, at, address);
    } else {
      pixels = predict_cfl(block, flags, record.w << 2, lane, at, area_log, residual);
    }
#if INTRA_VARIANT >= 7
  } else [branch] if (kind == KIND_FILTER) {
    predict_filter(record, lane);
    stores = false;
#endif
  } else [branch] if (kind >= KIND_ANGLE) {
    [branch] if (kind == KIND_ANGLE) {
      pixels = predict_angle(block, flags, record.w, lane, at, area_log, false, residual);
    } else {
      pixels = predict_angle(block, flags, record.w, lane, at, area_log, true, residual);
    }
  } else [branch] if (kind == KIND_SMOOTH) {
    pixels = blended(predict_smooth(block, flags, residual), record, at, address);
  } else [branch] if (kind == KIND_PAETH) {
    pixels = predict_paeth(block, residual);
  } else {
    pixels = blended(predict_copy(block, flags, record.w, residual), record, at, address);
  }
#elif INTRA_VARIANT & 1 || INTRA_VARIANT == 4
  [branch] switch (kind) {
    case KIND_ANGLE:
      pixels = predict_angle(block, flags, record.w, lane, at, area_log, block.bw + block.bh <= 16, residual);
      break;
    case KIND_PAETH:
      pixels = predict_paeth(block, residual);
      break;
    case KIND_CFL:
      pixels = predict_cfl(block, flags, record.w << 2, lane, at, area_log, residual);
      break;
    case KIND_DC:
      pixels = predict_dc(block, lane, at, residual);
      break;
    case KIND_SMOOTH:
      pixels = predict_smooth(block, flags, residual);
      break;
#if INTRA_VARIANT != 4
    case KIND_FILTER:
      predict_filter(record, lane);
      stores = false;
      break;
#endif
    default:
      pixels = predict_copy(block, flags, record.w, residual);
      break;
  }
  [branch] if (record.x & RECORD_BLEND) {  // inter-intra: 7.11.3.15 with the mask at record.w
    const uint masks = wedge_mask.Load((record.w << 6) + at * 4);
    const uint4 mask = uint4(masks & 255, (masks >> 8) & 255, (masks >> 16) & 255, masks >> 24);
    const uint4 inter = samples_of(load_unit(address));
    pixels = ((pixels & 0xffff) * mask + inter * (64 - mask) + 32) >> 6;
  }
#else
  [branch] if (kind == KIND_ANGLE) {
    pixels = predict_angle(block, flags, record.w, lane, at, area_log, block.bw + block.bh <= 16, residual);
  } else [branch] if (kind == KIND_PAETH) {
    pixels = predict_paeth(block, residual);
  } else [branch] if (kind == KIND_CFL) {
    pixels = predict_cfl(block, flags, record.w << 2, lane, at, area_log, residual);
  } else {
    [branch] if (kind == KIND_DC) {
      pixels = predict_dc(block, lane, at, residual);
    } else [branch] if (kind == KIND_SMOOTH) {
      pixels = predict_smooth(block, flags, residual);
    } else {
      pixels = predict_copy(block, flags, record.w, residual);
    }
    [branch] if (record.x & RECORD_BLEND) {  // inter-intra: 7.11.3.15 with the mask at record.w
      const uint masks = wedge_mask.Load((record.w << 6) + at * 4);
      const uint4 mask = uint4(masks & 255, (masks >> 8) & 255, (masks >> 16) & 255, masks >> 24);
      const uint4 inter = samples_of(load_unit(address));
      pixels = ((pixels & 0xffff) * mask + inter * (64 - mask) + 32) >> 6;
    }
  }
#endif

  if (stores) store_unit(address, pixels, residual);
}

#ifdef INTRA_FLOW
// The number of the next piece, for the thread 0 of a group.
uint take_piece() {
  uint taken;
  progress.InterlockedAdd(0, 1, taken);
  return taken - cb_first_ticket;
}

[numthreads(THREADS, 1, 1)] void main(uint lane
                                      : SV_GroupIndex) {
  uint next = 0;
  s_looks = 0;
  [branch] if (lane == 0) next = take_piece();
  [loop] for (uint turn = 0; turn <= cb_pieces; ++turn) {
    [branch] if (lane == 0) gs_ticket = next;
    GroupMemoryBarrierWithGroupSync();
    const uint ticket = WaveReadLaneFirst(gs_ticket);
    [branch] if (ticket >= cb_pieces) break;
    const uint4 piece = WaveReadLaneFirst(pieces.Load4(ticket << 4));
    // The next piece's number, which is there when this one is done. No piece waits for a later one, so a group may hold two.
    [branch] if (lane == 0) next = take_piece();
    s_wait = uint2(piece.z >> 16, piece.w);
    predict((piece.y >> 4) & 7, piece.x, piece.x + ((piece.y >> 11) & 31), (((piece.y >> 7) & 15) << 6) + lane, piece.y & 15,
            lane);
    // The samples are there for everybody before the piece counts as finished.
    DeviceMemoryBarrierWithGroupSync();
    [branch] if (lane == 0) {
      uint before;
      progress.InterlockedAdd(piece.z & 0xffff, 1, before);
    }
  }
}
#else
[numthreads(THREADS, 1, 1)] void main(uint3 group
                                      : SV_GroupID, uint lane
                                      : SV_GroupIndex) {
  // The list of the group and the block behind its last one: four halvings of the lists.
  const bool in8 = group.x >= (cb_lists[4].x & 0xffff);
  const uint4 lists0 = in8 ? cb_lists[4] : cb_lists[0];
  const uint4 lists1 = in8 ? cb_lists[5] : cb_lists[1];
  const uint4 lists2 = in8 ? cb_lists[6] : cb_lists[2];
  const uint4 lists3 = in8 ? cb_lists[7] : cb_lists[3];
  const uint end8 = in8 ? cb_end : cb_lists[4].y;
  const bool in4 = group.x >= (lists2.x & 0xffff);
  const uint4 half0 = in4 ? lists2 : lists0;
  const uint4 half1 = in4 ? lists3 : lists1;
  const uint end4 = in4 ? end8 : lists2.y;
  const bool in2 = group.x >= (half1.x & 0xffff);
  const uint4 quarter = in2 ? half1 : half0;
  const uint end2 = in2 ? end4 : half1.y;
  const bool in1 = group.x >= (quarter.z & 0xffff);
  const uint2 list = in1 ? quarter.zw : quarter.xy;
  const uint behind_list = in1 ? end2 : quarter.w;
  const uint area_log = (list.x >> 16) & 15;
  const uint kind = (list.x >> 20) & 7;
  const uint piece = group.x - (list.x & 0xffff);
  predict(kind, list.y, behind_list, (piece << 6) + lane, area_log, lane);
}
#endif
