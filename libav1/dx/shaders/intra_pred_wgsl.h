/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// WebGPU / WGSL uniform-control-flow body for intra_pred_hbd.hlsl.
// Included only under -DRAV1G_WGSL so D3D12, shader-regs, and intra_check are unchanged.
// Uses a per-workgroup slice of gs_buf (RWByteAddressBuffer at u1) + DeviceMemoryBarrierWithGroupSync()
// instead of groupshared memory so Mali Vulkan does not allocate ~0.5 MiB of WLS RAM per dispatch.

const uint gs_base = group.x * (THREADS * (RAW_WORDS + EDGE_WORDS) * 4u);
#define GS_LOAD(idx) gs_buf.Load(gs_base + ((idx) << 2))
#define GS_STORE(idx, val) gs_buf.Store(gs_base + ((idx) << 2), (val))
#define GS_ADD(idx, val) gs_buf.InterlockedAdd(gs_base + ((idx) << 2), (val))

uint4 pixels = 0;
int2 residual = 0;

// State carried across the two top-level barriers for ANGLE, DC, and CFL.
const uint wi = at & (THREADS - 1);
const uint first = lane - wi;

// ANGLE state
int a_dx = 0;
int a_dy = 0;
uint a_shift_above = 0;
uint a_shift_left = 0;
uint a_pairs_above = 0;
uint a_pairs = 0;
bool a_small = false;
bool a_from_left = false;
uint a_k = 0;
uint a_units = 0;
uint a_pair = 0;
uint a_corner = 0;
uint a_words = 0;
uint a_slot = 0;
uint a_edges = 0;
uint a_edges_left = 0;

// CFL state
uint4 cfl_luma = 0;

// Phase 1: before barrier 1
[branch] if (kind == INTRA_ANGLE) {
  const uint angle = record.w;
  a_dx = ((int)angle << 21) >> 21;
  a_dy = ((int)angle << 10) >> 21;
  a_shift_above = (angle >> 22) & 1;
  a_shift_left = (angle >> 23) & 1;
  a_pairs_above = flags & 127;
  a_pairs = (block.bw + block.bh) >> 1;
  a_small = a_pairs <= 8;
  a_from_left = wi >= a_pairs_above;
  a_k = a_from_left ? wi - a_pairs_above : wi;
  a_units = a_from_left ? block.left : block.above;

  const uint to_above = block.pixel - block.stride;
  const uint to_left = block.pixel - SAMPLE_BYTES;
  const uint start_above = (angle & ANGLE_ABOVE_IS_LEFT) ? to_left : to_above;
  const uint start_left = (angle & ANGLE_LEFT_IS_ABOVE) ? to_above : to_left;
  const uint corner_at = start_above - ((flags >> 15) & 1) * SAMPLE_BYTES;
  const bool none = (flags >> 16) != 0;
  const uint start = a_from_left ? start_left : start_above;
  const uint step = u24(a_from_left ? block.stride : SAMPLE_BYTES);
  const int last = max((int)(4 * a_units) - 1, 0);
  const uint low_at = start + (min((int)(2 * a_k), last) & 127) * step;
  const uint high_at = start + (min((int)(2 * a_k + 1), last) & 127) * step;
  const bool corner_filter = (angle & ANGLE_CORNER_FILTER) != 0;
  uint above_word = 0;
  uint left_word = 0;
  [branch] if (!a_small) {
    above_word = load_word(corner_filter ? start_above : corner_at);
    left_word = load_word(corner_filter ? start_left : corner_at);
  }
  const uint low_word = load_word(low_at);
  const uint high_word = load_word(high_at);
  const uint corner_word = load_word(corner_at);
  residual = load_residual(block);

  a_pair = PAIR(sample_of(low_word, low_at), sample_of(high_word, high_at));
  if (none) a_pair = a_from_left ? REPEAT(PIXEL_MID + 1) : REPEAT(PIXEL_MID - 1);
  a_corner = none ? PIXEL_MID : sample_of(corner_word, corner_at);
  [branch] if (!a_small) {
    const uint sides = none ? 2 * PIXEL_MID : sample_of(above_word, start_above) + sample_of(left_word, start_left);
    a_corner = corner_filter ? (5 * sides + 6 * a_corner + 8) >> 4 : a_corner;
  }
  a_words = first * (RAW_WORDS + EDGE_WORDS);
  a_slot = a_words + 1 + wi + (a_from_left ? 1 : 0);
  GS_STORE(a_k ? a_slot : a_slot - 1, REPEAT(a_corner));
  GS_STORE(a_slot, a_pair | hold(residual));
} else [branch] if (kind == INTRA_CFL) {
  GS_STORE(lane * 2, 0);
  GS_STORE(lane * 2 + 1, 0);
} else [branch] if (kind == INTRA_DC) {
  GS_STORE(lane, 0);
}

DeviceMemoryBarrierWithGroupSync();

// Phase 2: between barrier 1 and barrier 2
[branch] if (kind == INTRA_ANGLE) {
  const uint angle = record.w;
  const uint shift = a_from_left ? a_shift_left : a_shift_above;
  a_edges = a_words + (RAW_WORDS << min(area_log, 6u)) + 2;
  a_edges_left = a_edges + ((flags >> 7) & 255);
  const uint edge = (a_from_left ? a_edges_left : a_edges) + (a_k << (1 + shift));
  const bool ends = wi + 1 == (a_from_left ? a_pairs : a_pairs_above);
  const uint before = GS_LOAD(a_slot - 1);
  const uint next = GS_LOAD(ends ? a_slot : a_slot + 1);
  const uint behind = ends ? (a_pair >> 16) | (a_pair & 0xffff0000) : next;
  const uint coded_strength = (angle >> (a_from_left ? 26 : 24)) & 3;
  const uint strength = (angle & ANGLE_BETWEEN) && a_k >= 2 * a_units ? 0 : coded_strength;
  const uint sum = filter_pair(before, a_pair, behind, strength);
  uint2 pixel_pair = uint2((sum >> 4) & 0xfff, sum >> 20);
  GS_STORE(a_k ? edge : edge - 1 - shift, a_corner);
  [branch] if (a_small) {
    const uint2 between = upsample_pair(before, a_pair, behind);
    GS_STORE(edge + 1 + shift, shift ? a_pair >> 16 : pixel_pair.y);
    GS_STORE(edge - shift, shift ? between.x : pixel_pair.x);
    pixel_pair = shift ? uint2(a_pair & 0xffff, between.y) : pixel_pair;
  }
  GS_STORE(edge, pixel_pair.x);
  GS_STORE(edge + 1, pixel_pair.y);
} else [branch] if (kind == INTRA_CFL) {
  const uint sums = first * 2;
  const Unit unit = load_unit(above_address(block, min(wi, (block.bw >> 2) - 1)));
  const uint word = dst_frame.Load(left_address(block, min(wi, block.bh - 1)));
  cfl_luma = load_luma(record.w << 2, uint2((flags >> 6) & 15, (flags >> 10) & 15), block.x, block.y);
  residual = load_residual(block);
  GS_ADD(sums, edge_part(block, wi, unit, word) + hold(residual));
  GS_ADD(sums + 1, cfl_luma.x + cfl_luma.y + cfl_luma.z + cfl_luma.w);
} else [branch] if (kind == INTRA_DC) {
  const Unit unit = load_unit(above_address(block, min(wi, (block.bw >> 2) - 1)));
  const uint word = dst_frame.Load(left_address(block, min(wi, block.bh - 1)));
  residual = load_residual(block);
  GS_ADD(first, edge_part(block, wi, unit, word) + hold(residual));
}

DeviceMemoryBarrierWithGroupSync();

// Phase 3: after barrier 2
[branch] if (kind == INTRA_ANGLE) {
  const int origin_above = (int)(a_edges << 6);
  const int origin_left = (int)(a_edges_left << 6);
  const int first_above = origin_above + (((int)(block.x << 8) + ((int)(block.y & 63) + 1) * a_dx) << a_shift_above);
  const int first_left = origin_left + (((int)(block.y << 6) + ((int)(4 * (block.x & 15)) + 1) * a_dy) << a_shift_left);
  const int step_above = 64 << a_shift_above;
  const int step_left = a_dy << a_shift_left;
  const int begin = a_pairs_above ? origin_above - step_above : 0x7fffffff;
  const int end = a_pairs_above == a_pairs ? origin_above + (int)((2 * a_pairs - 1) << (6 + a_shift_above))
                                           : origin_left + (int)((2 * (a_pairs - a_pairs_above) - 1) << (6 + a_shift_left));

  [unroll] for (int i = 0; i < 4; ++i) {
    const int on_above = first_above + i * step_above;
    const int on_left = first_left + i * step_left;
    const uint place = (uint)min(on_above >= begin ? on_above : on_left, end);
    const uint word = place >> 6;
    const int p0 = (int)GS_LOAD(word);
    const int p1 = (int)GS_LOAD(word + 1);
    const int fraction = (int)((place >> 1) & 31);
    pixels[i] = (uint)(p0 + ((i24(p1 - p0) * fraction + 16) >> 5));
  }
} else [branch] if (kind == INTRA_PAETH) {
  pixels = predict_paeth(block, residual);
} else [branch] if (kind == INTRA_CFL) {
  const uint sums = first * 2;
  const uint dc = mean_of_edges(block, GS_LOAD(sums));
  const int mean = (int)((GS_LOAD(sums + 1) + (2u << area_log)) >> (area_log + 2));
  const int alpha = (int)(flags & 63) - 16;
  pixels = uint4(chroma_from_luma(dc, cfl_luma.x, mean, alpha), chroma_from_luma(dc, cfl_luma.y, mean, alpha),
                 chroma_from_luma(dc, cfl_luma.z, mean, alpha), chroma_from_luma(dc, cfl_luma.w, mean, alpha));
} else {
  [branch] if (kind == INTRA_DC) {
    pixels = mean_of_edges(block, GS_LOAD(first));
  } else [branch] if (kind == INTRA_SMOOTH) {
    pixels = predict_smooth(block, flags, residual);
  } else {
    pixels = predict_copy(block, flags, record.w, residual);
  }
  [branch] if (record.x & RECORD_BLEND) {
    const uint masks = wedge_mask.Load((record.w << 6) + at * 4);
    const uint4 mask = uint4(masks & 255, (masks >> 8) & 255, (masks >> 16) & 255, masks >> 24);
    const uint4 inter = samples_of(load_unit(address));
    pixels = ((pixels & 0xffff) * mask + inter * (64 - mask) + 32) >> 6;
  }
}

#undef GS_LOAD
#undef GS_STORE
#undef GS_ADD
