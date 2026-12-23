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

// A group filters the vertical edges of an area of 64x64 samples: sixteen blocks of four rows, a lane a row. One
// dispatch filters all areas of a plane, in any order: the filter of an edge is no longer than the transforms on both
// sides allow, so it uses no sample that the filter of another vertical edge writes (AV1 7.14.1, 7.14.3).
//
// The samples go through shared memory. When every lane loads and stores the samples of its own row, each access of
// the group touches 64 lines of the cache, and an edge takes two to six of them. So the lanes load the area together
// instead, eight rows at a time and each lane a piece of eight samples, then every lane filters its row in shared
// memory, and then they store the pieces that have changed, again eight rows at a time.
//
// The first edge of the next area changes samples of the last piece of this one, and the first edge of this area some
// of the area on the left. There a lane stores just the words its edge has changed, in the filter.
#if LfSampleBits == 8
#define LfPiece uint2
#define LfLoadPiece Load2
#define LfStorePiece Store2
#define LfPieceWords 2
#define LfRowPitch 21
#else
#define LfPiece uint4
#define LfLoadPiece Load4
#define LfStorePiece Store4
#define LfPieceWords 4
#define LfRowPitch 37
#endif
#define LfLastPiece 7
#define LfTurns 8  // of eight rows

groupshared uint input_edges[64 * 4];
groupshared uint edge_masks[64];
groupshared uint block_edges[16];
// A row: the piece left of the area, for a filter at its start, and the eight of the area. The pitch is larger than
// that and odd: so 32 lanes with a row each access 32 different banks. With a piece each they do too, with 10 bits;
// with 8 bits some banks are accessed by two of them.
groupshared uint row_words[64 * LfRowPitch];
groupshared uint changed_pieces[64];

// Where the samples of a row of the area begin in row_words.
uint lf_row_start(uint row) { return row * LfRowPitch + LfPieceWords; }

void piece_to_shared(uint at, LfPiece words) {
  [unroll] for (uint i = 0; i < LfPieceWords; ++i) row_words[at + i] = words[i];
}

LfPiece piece_from_shared(uint at) {
#if LfSampleBits == 8
  return uint2(row_words[at], row_words[at + 1]);
#else
  return uint4(row_words[at], row_words[at + 1], row_words[at + 2], row_words[at + 3]);
#endif
}

#if LfSampleBits == 8
int4 unpack_lf_word(uint word) {
  return int4(word & 255, (word >> 8) & 255, (word >> 16) & 255, word >> 24);
}

uint pack_lf_word(int4 samples) {
  return samples.x | (samples.y << 8) | (samples.z << 16) | (samples.w << 24);
}

// Filters the edge in front of the word `at`. Returns whether a sample has changed.
bool filter_shared_edge(uint at, uint edge, uint col, uint row_addr) {
  const uint type = edge & 3;
  const uint old_p1 = row_words[at - 1];
  const uint old_q0 = row_words[at];
  LfSamples samples;
  samples.p0 = unpack_lf_word(type == 3 ? row_words[at - 2] : 0);
  samples.p1 = unpack_lf_word(old_p1);
  samples.q0 = unpack_lf_word(old_q0);
  samples.q1 = unpack_lf_word(type == 3 ? row_words[at + 1] : 0);
  const uint radius = filter_lf_samples(samples, lf_edge_limits(edge), type);
  if (radius == 0) return false;

  const uint p1 = pack_lf_word(samples.p1);
  const uint q0 = pack_lf_word(samples.q0);
  row_words[at - 1] = p1;
  row_words[at] = q0;
  if (radius == 6) {
    row_words[at - 2] = pack_lf_word(samples.p0);
    row_words[at + 1] = pack_lf_word(samples.q1);
  }

  // The edges on both sides of a transform 4 wide have the filter of 4 taps, which writes 2 samples a side: two halves
  // of one word. When that transform is the last of its area, two groups write the word. Then only the two bytes of
  // this edge are changed, whatever the other group does to the other two, before or after: the exclusive or has
  // zeros there.
  if (col == 0) {
    [branch] if (type == 0) {
      dst_frame.InterlockedXor(row_addr - 4, old_p1 ^ p1);
    } else {
      dst_frame.Store(row_addr - 4, p1);
      if (radius == 6) dst_frame.Store(row_addr - 8, pack_lf_word(samples.p0));
    }
  } else if (col == 14) {
    dst_frame.Store(row_addr + 56, q0);
  } else if (col == 15) {
    dst_frame.Store(row_addr + 56, p1);
    dst_frame.InterlockedXor(row_addr + 60, old_q0 ^ q0);
  }
  return true;
}
#else
int4 unpack_lf_words(uint2 words) {
  return int4(words.x & 0xffff, words.x >> 16, words.y & 0xffff, words.y >> 16);
}

uint2 pack_lf_words(int4 samples) {
  return uint2(samples.x | (samples.y << 16), samples.z | (samples.w << 16));
}

// Filters the edge in front of the word `at`. Returns whether a sample has changed.
bool filter_shared_edge(uint at, uint edge, uint col, uint row_addr) {
  const uint type = edge & 3;
  uint2 p0 = uint2(0, 0);
  uint2 q1 = uint2(0, 0);
  if (type == 3) {
    p0 = uint2(row_words[at - 4], row_words[at - 3]);
    q1 = uint2(row_words[at + 2], row_words[at + 3]);
  }
  LfSamples samples;
  samples.p0 = unpack_lf_words(p0);
  samples.p1 = unpack_lf_words(uint2(row_words[at - 2], row_words[at - 1]));
  samples.q0 = unpack_lf_words(uint2(row_words[at], row_words[at + 1]));
  samples.q1 = unpack_lf_words(q1);
  const uint radius = filter_lf_samples(samples, lf_edge_limits(edge), type);
  if (radius == 0) return false;

  p0 = pack_lf_words(samples.p0);
  const uint2 p1 = pack_lf_words(samples.p1);
  const uint2 q0 = pack_lf_words(samples.q0);
  q1 = pack_lf_words(samples.q1);
  row_words[at - 1] = p1.y;
  row_words[at] = q0.x;
  if (radius >= 3) {
    row_words[at - 2] = p1.x;
    row_words[at + 1] = q0.y;
  }
  if (radius == 6) {
    row_words[at - 3] = p0.y;
    row_words[at + 2] = q1.x;
  }

  // No word has samples of two edges here: with two samples in a word, two groups never write the same one.
  if (col == 0) {
    dst_frame.Store(row_addr - 4, p1.y);
    if (radius >= 3) dst_frame.Store(row_addr - 8, p1.x);
    if (radius == 6) dst_frame.Store(row_addr - 12, p0.y);
  } else if (col >= 14) {
    const uint addr = row_addr + col * 8;
    if (col == 15) dst_frame.Store(addr - 4, p1.y);
    dst_frame.Store(addr, q0.x);
    if (radius >= 3) dst_frame.Store(addr + 4, q0.y);
  }
  return true;
}
#endif

[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint lane : SV_GroupIndex) {
  const uint block_x = group.x % cb_block_cols;
  const uint block_y = group.x / cb_block_cols * 16;
  const uint stride = cb_planes[cb_plane].x;
  const uint area_addr = cb_planes[cb_plane].y + block_x * 64 * LfSampleBytes + block_y * 4 * stride;

  // A lane prepares four edges for the four rows of its block. The generator leaves a zero at every position outside
  // its transform walk, so a bitmap can skip all the holes and level-zero edges.
  const uint quarter = lane & 3;
  const uint block_lane = lane - quarter;
  const uint block_id = (block_y + (lane >> 2)) * cb_block_cols + block_x;
  uint mask = 0;
  if (block_id < cb_wicount) {
    uint2 pairs = lf_blocks.Load2((cb_offset_base + block_id) * 32 + quarter * 8);
    uint4 edges = uint4(prepare_lf_edge(pairs.x), prepare_lf_edge(pairs.x >> 16),
                        prepare_lf_edge(pairs.y), prepare_lf_edge(pairs.y >> 16));
    input_edges[lane * 4 + 0] = edges.x;
    input_edges[lane * 4 + 1] = edges.y;
    input_edges[lane * 4 + 2] = edges.z;
    input_edges[lane * 4 + 3] = edges.w;
    mask = (edges.x != 0) | ((edges.y != 0) << 1) | ((edges.z != 0) << 2) | ((edges.w != 0) << 3);
  }
  edge_masks[lane] = mask << (quarter * 4);
  GroupMemoryBarrierWithGroupSync();
  uint remaining = edge_masks[block_lane + 0] | edge_masks[block_lane + 1] |
                   edge_masks[block_lane + 2] | edge_masks[block_lane + 3];
  if (quarter == 0) block_edges[lane >> 2] = remaining;
  GroupMemoryBarrierWithGroupSync();

  // The lane's pieces: the same one of eight rows, which are eight rows apart. A filter uses the piece its edge is in,
  // and one at the start of a piece the piece before it too. All loads are on their way before the first is used.
  const uint piece = lane & 7;
  const uint first_row = lane >> 3;
  const uint piece_addr = area_addr + first_row * stride + piece * LfPieceWords * 4;
  const uint piece_word = lf_row_start(first_row) + piece * LfPieceWords;
  uint needed[LfTurns];
  [unroll] for (uint i = 0; i < LfTurns; ++i) {
    needed[i] = block_edges[i * 2 + (first_row >> 2)] & (7u << (piece * 2));
  }
  LfPiece pieces[LfTurns];
  [unroll] for (uint load = 0; load < LfTurns; ++load) {
    pieces[load] = (LfPiece)0;
    if (needed[load]) pieces[load] = dst_frame.LfLoadPiece(piece_addr + load * 8 * stride);
  }
  const uint row_addr = area_addr + lane * stride;
  const uint row_word = lf_row_start(lane);
  LfPiece left_piece = (LfPiece)0;
  if (remaining & 1) left_piece = dst_frame.LfLoadPiece(row_addr - LfPieceWords * 4);
  [unroll] for (uint turn = 0; turn < LfTurns; ++turn) {
    if (needed[turn]) piece_to_shared(piece_word + turn * 8 * LfRowPitch, pieces[turn]);
  }
  if (remaining & 1) piece_to_shared(row_word - LfPieceWords, left_piece);
  GroupMemoryBarrierWithGroupSync();

  uint changed = 0;
  while (remaining != 0) {
    const uint col = firstbitlow(remaining);
    if (filter_shared_edge(row_word + col * LfSampleBytes, input_edges[block_lane * 4 + col], col, row_addr)) {
      changed |= (col & 1) ? 2u << (col >> 1) : 3u << (col >> 1);  // bit 0: the piece left of the area
    }
    remaining &= remaining - 1;
  }
  changed_pieces[lane] = changed >> 1;
  GroupMemoryBarrierWithGroupSync();

  if (piece == LfLastPiece) return;
  uint stores[LfTurns];
  [unroll] for (uint j = 0; j < LfTurns; ++j) stores[j] = (changed_pieces[j * 8 + first_row] >> piece) & 1;
  [unroll] for (uint store = 0; store < LfTurns; ++store) {
    if (stores[store]) {
      dst_frame.LfStorePiece(piece_addr + store * 8 * stride, piece_from_shared(piece_word + store * 8 * LfRowPitch));
    }
  }
}
