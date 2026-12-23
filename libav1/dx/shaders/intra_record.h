/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// The record of an intra transform block, which gen_pred_blocks.hlsl writes once and every thread of the block in
// intra_pred_hbd.hlsl reads: what the threads would all compute from the block's place, its mode and the frame's layout.
//
// x  bits 0 to 29: the address of the block's first sample in the pool of the frames, in words
//    30: a chroma plane   31: inter-intra
// y  bits 0 to 27: the address of its residuals, in units of 8 bytes   28 to 30: the kind of its prediction (INTRA_*)
//    31: it has residuals
// z  bits 0 to 2: the logarithm of its width in units of four samples
//    3 to 8: units of four samples of the row above that are there   9 to 14: of the left column
//    15 and up, and all of w: by the kind of prediction
//
// kind           z from bit 15 on                          w
// copy           0: the left column (H), not the row       block copy: the place of the sample the block's first one is
//                above (V)   1: intra block copy           copied from, in samples
//                2, 3: from half a sample further right,
//                further down
// DC, Paeth      -                                         -
// CFL            0 to 5: alpha + 16   6 to 9, 10 to 13:    the address of the luma under the block, in words
//                units of four luma samples under the
//                block that are there, in x and in y
// smooth         1: along the columns  2: along the rows   -
//                3: both
// angle          0 to 6: pairs of samples of the row       0 to 10, 11 to 21: dx and dy of 7.11.2.4, signed; negative
//                above the predictor uses   7 to 14: the   between 90 and 180 degrees   22, 23: the row above, the left
//                words between the two prepared edges      column are upsampled   24, 25 and 26, 27: the strengths of
//                15: the corner is a sample of its own     their filters   28: the corner is filtered   29: the row above
//                16: there is no edge                      is the first sample of the left column   30: the left column
//                                                          that of the row above   31: between 90 and 180 degrees
//                In the bits 3 to 14 an edge that is all one sample, or that the predictor does not use, has 0 units.
// filter intra   0, 1: the logarithm of its height in      -
//                units of four samples   2 to 4: the filter
// inter-intra    as copy, DC, smooth                       the mask of the blend, in units of 64 bytes

#define RECORD_CHROMA (1u << 30)
#define RECORD_BLEND (1u << 31)
#define RECORD_CODED (1u << 31)
#define RECORD_RESIDUAL_BITS 28

// The kinds of prediction: what the shader does for one of them it does not do for another. All blocks of a list are of one
// kind (crates/rav1g/src/host/blocks.rs, intra_kind()).
#define INTRA_COPY 0  // V and H without an angle delta, intra block copy
#define INTRA_DC 1
#define INTRA_CFL 2  // chroma from luma
#define INTRA_SMOOTH 3
#define INTRA_PAETH 4
#define INTRA_ANGLE 5   // the other directional modes
#define INTRA_FILTER 6  // filter intra: a thread group for each block, of any size

#define COPY_HORIZONTAL 1
#define COPY_BLOCK 2
#define COPY_HALF_RIGHT 4
#define COPY_HALF_DOWN 8

#define ANGLE_CORNER_FILTER (1u << 28)
#define ANGLE_ABOVE_IS_LEFT (1u << 29)
#define ANGLE_LEFT_IS_ABOVE (1u << 30)
#define ANGLE_BETWEEN (1u << 31)

// place: the block's column and row (in the upper half) in units of four samples of its plane. flags: the logarithm of its
// width in those (bits 0 to 2), its plane (3, 4), whether it has residuals (5), its mode (6 to 9: the directional modes in
// the order of 6.10.8, smooth, smooth V, smooth H, Paeth, 12 intra block copy, 13 filter intra, 14 DC, 15 chroma from luma),
// the units that are there of the row above (10 to 15) and of the left column (16 to 21), for a directional mode the
// upsampling of the edges (22, 23), their filters (24 to 27) and the angle delta + 3 (28 to 30), for chroma from luma
// alpha + 16 (22 to 27); inter-intra (31). info: the motion vector of an intra block copy, the mask of inter-intra, the ends
// of the luma for chroma from luma, or filter_intra_mode << 4 with the logarithm of the height. plane, luma: stride and
// offset, those of the residuals (bytes) of the block's plane and of luma.
// sample_log: the logarithm of the bytes of a sample. steps: dx and dy of the angle. edge_filter: enable_intra_edge_filter.
uint4 intra_record(uint place, uint flags, uint info, uint height_log, int4 plane, int4 luma, uint sample_log, int2 steps,
                   bool edge_filter) {
  const uint width_log = flags & 7;
  const uint mode = (flags >> 6) & 15;
  uint above = (flags >> 10) & 63;
  uint left = (flags >> 16) & 63;
  const bool none = (above | left) == 0;
  const int x = (int)((place & 0xffff) << 2);
  const int y = (int)((place >> 16) << 2);

  uint kind = mode == 14 ? INTRA_DC : mode == 11 ? INTRA_PAETH : INTRA_COPY;
  uint special = 0;
  uint4 record;
  record.x = ((uint)(plane.y + y * plane.x + (x << sample_log)) >> 2) | (((flags >> 3) & 3) ? RECORD_CHROMA : 0) |
             (flags & RECORD_BLEND);
  record.y = ((uint)(plane.w + y * plane.z + x * 2) >> 3) | ((flags & 32) ? RECORD_CODED : 0);
  record.w = info;
  if (mode == 12) {
    // The motion vector is in 1/16 of a sample, whole or half ones.
    const int mv = (int)info;
    const uint from = (uint)(plane.y + (y + ((mv << 16) >> 20)) * plane.x);
    special = COPY_BLOCK | (((mv >> 19) & 1) ? COPY_HALF_RIGHT : 0) | (((mv >> 3) & 1) ? COPY_HALF_DOWN : 0);
    record.w = (from >> sample_log) + (uint)(x + (mv >> 20));
  } else if (mode == 15) {
    kind = INTRA_CFL;
    const int units_x = (int)((info & 0xffff) >> 2) - (x >> 1);
    const int units_y = (int)(info >> 18) - (y >> 1);
    special = ((flags >> 22) & 63) | ((uint)clamp(units_x, 1, 15) << 6) | ((uint)clamp(units_y, 1, 15) << 10);
    record.w = (uint)(luma.y + 2 * y * luma.x + ((2 * x) << sample_log)) >> 2;
  } else if (mode == 13) {
    kind = INTRA_FILTER;
    special = (info & 3) | (((info >> 4) & 7) << 2);
  } else if (mode >= 8 && mode <= 10) {
    kind = INTRA_SMOOTH;
    special = mode == 8 ? 3 : mode - 8;
  } else if (mode == 1 && ((flags >> 28) & 7) == 3) {
    special = COPY_HORIZONTAL;
  } else if (mode < 8 && !(mode == 0 && ((flags >> 28) & 7) == 3)) {
    kind = INTRA_ANGLE;
    const uint width = 1u << width_log;
    const uint height = 1u << height_log;
    // Up to 90 degrees dy is 0, from 180 on dx is.
    const bool uses_above = steps.x != 0;
    const bool uses_left = steps.y != 0;
    const bool both = above && left;
    const uint pairs = uses_above ? (uses_left ? width : width + height) << 1 : 0;
    const uint words = (pairs << (1 + ((flags >> 22) & 1))) + 2;
    const bool corner_filter = uses_above && uses_left && width + height >= 6 && edge_filter;
    special = pairs | (words << 7) | (both ? 1u << 15 : 0) | (none ? 1u << 16 : 0);
    // The threads for a left column that the predictor does not use take the first sample of the row above, if that is
    // there: they read nothing the block does not wait for.
    const bool above_is_left = !above;
    const bool left_is_above = !left || (!uses_left && above);
    record.w = ((uint)steps.x & 0x7ff) | (((uint)steps.y & 0x7ff) << 11) | (((flags >> 22) & 63) << 22) |
               (corner_filter ? ANGLE_CORNER_FILTER : 0) | (above_is_left ? ANGLE_ABOVE_IS_LEFT : 0) |
               (left_is_above ? ANGLE_LEFT_IS_ABOVE : 0) | (uses_above && uses_left ? ANGLE_BETWEEN : 0);
    // The left column ends with the last sample the predictor uses, also when more of it is there: the threads without a
    // sample to prepare load that one, which has to be one that the block waits for.
    above = uses_above ? above : 0;
    left = uses_left && !left_is_above ? min(left, uses_above ? height : width + height) : 0;
  }
  record.y |= kind << RECORD_RESIDUAL_BITS;
  record.z = width_log | (above << 3) | (left << 9) | (special << 15);
  return record;
}
