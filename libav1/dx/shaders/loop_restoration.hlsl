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
#include "restoration.h"

#define Round2(value, n) (((value) + (((1 << (n)) >> 1))) >> (n))
#define STRIPE_SIZE 64
#define RESTORE_NONE 0
#define RESTORE_WIENER 1
#define RESTORE_SGRPROJ 2
#define WIENER_ROUND0_BITS 3
#define FILTER_BITS 7
#define InterRound0 WIENER_ROUND0_BITS
#define InterRound1 (2 * FILTER_BITS - WIENER_ROUND0_BITS)

ByteAddressBuffer src : register(t0);        // SRV
ByteAddressBuffer LrTypeSgr : register(t1);  // SRV
ByteAddressBuffer LrWiener : register(t2);   // SRV
RWByteAddressBuffer dst : register(u0);      // UAV

#ifdef LR_OUTPUT_SP_TEX
#define SP_TEXTURE
#define SP_LUMA_REGISTER u1
#define SP_CHROMA_REGISTER u2
#include "output_sp.h"

#define LR_FLAG_WRITE_FB 1
#define LR_FLAG_OUT_LUMA 2
#define LR_FLAG_OUT_CHROMA 4
#define LR_FLAG_MONOCHROME 8
#define LR_FLAG_COMBINED_CHROMA 16
#endif

cbuffer PlaneRestorationData : register(b0) {
  struct {
    int4 Sgr_Params[16];
    uint4 Sgr_A2Packed[16];
  } data;
};

struct PlaneInfo {
  int stride;
  int offset;
  int width;
  int height;
};

struct UnitsInfo {
  int Rows;
  int Cols;
  int Size;
  int Stride;
};

struct PlaneRestorationData {
  PlaneInfo plane;
  UnitsInfo units;

  int pp_offset;
  int dst_offset;
  int Lr_buffer_offset;
  int subsampling;
  int hbd;
  int bit_depth;
  int unit_shift;  // log2(units.Size), in the first word of padding in the legacy layout
  int pad;
};
cbuffer PlaneRestorationConstBuffer : register(b1) { PlaneRestorationData pl[3]; };

cbuffer cb_loop_rest_data : register(b2) {
  int do_restoration;
  int plane_id;
#ifdef LR_OUTPUT_SP_TEX
  int out_flags;
#endif
}

#define WG_WIDTH 16
#define WG_HEIGHT 4
#define WG_THREADS (WG_WIDTH * WG_HEIGHT)
#define INPUT_WIDTH (WG_WIDTH + 8)
#define INPUT_HEIGHT (WG_HEIGHT + 6)
#define INPUT_WORDS (INPUT_WIDTH * INPUT_HEIGHT)

#ifdef LR_WIENER_ONLY
#define WORK_WORDS (INPUT_WORDS + WG_WIDTH * INPUT_HEIGHT)
#else
#define BOX_WIDTH (WG_WIDTH + 2)
#define BOX_HEIGHT (WG_HEIGHT + 2)
#define COLUMN5_WIDTH (BOX_WIDTH + 4)
#define COLUMN3_WIDTH (BOX_WIDTH + 2)
#define COLUMN5_COUNT (BOX_HEIGHT / 2 * COLUMN5_WIDTH)
#define COLUMN3_COUNT (BOX_HEIGHT * COLUMN3_WIDTH)
#define COLUMN5_BASE INPUT_WORDS
#define COLUMN3_BASE (COLUMN5_BASE + 2 * COLUMN5_COUNT)
#define A2_BASE (COLUMN3_BASE + 2 * COLUMN3_COUNT)
#define WORK_WORDS (A2_BASE + 64)
#define BOX3_COUNT (BOX_HEIGHT * BOX_WIDTH)
#endif

// The first region holds the input tile. The space after it holds the Wiener intermediate
// or the SGR column sums and lookup table. SGR can recycle the input once all columns are ready.
groupshared uint work[WORK_WORDS];
groupshared int output[WG_HEIGHT][WG_WIDTH];
#undef WORK_WORDS

int input_sample(uint x, uint y) {
  return int(work[y * INPUT_WIDTH + x]);
}

uint wiener_index(uint x, uint y) {
  return INPUT_WORDS + y * WG_WIDTH + x;
}

int wiener_sample(uint x, uint y) {
  return int(work[wiener_index(x, y)]);
}


int wiener_filter(uint lx, uint ly, int unit_id, int bit_depth) {
  const int limit = (1 << (bit_depth + 1 + FILTER_BITS - InterRound0)) - 1;
  const int horizontal_bias = 1 << (bit_depth + FILTER_BITS - 1);
  const int offset = unit_id * 64;
  const int4 hfilter0 = i24((int4)LrWiener.Load4(offset + 0));
  const int4 hfilter1 = i24((int4)LrWiener.Load4(offset + 16));

  for (uint r = ly; r < INPUT_HEIGHT; r += WG_HEIGHT) {
    int s = (input_sample(lx + 4, r) << 7) + horizontal_bias;
    s += hfilter0.x * i24(input_sample(lx + 1, r));
    s += hfilter0.y * i24(input_sample(lx + 2, r));
    s += hfilter0.z * i24(input_sample(lx + 3, r));
    s += hfilter0.w * i24(input_sample(lx + 4, r));
    s += hfilter1.x * i24(input_sample(lx + 5, r));
    s += hfilter1.y * i24(input_sample(lx + 6, r));
    s += hfilter1.z * i24(input_sample(lx + 7, r));
    work[wiener_index(lx, r)] = clamp(Round2(s, InterRound0), 0, limit);
  }

  GroupMemoryBarrierWithGroupSync();

  const int4 vfilter0 = i24((int4)LrWiener.Load4(offset + 32));
  const int4 vfilter1 = i24((int4)LrWiener.Load4(offset + 48));
  int s = (wiener_sample(lx, ly + 3) << 7) - (1 << (bit_depth + InterRound1 - 1));
  s += vfilter0.x * i24(wiener_sample(lx, ly + 0));
  s += vfilter0.y * i24(wiener_sample(lx, ly + 1));
  s += vfilter0.z * i24(wiener_sample(lx, ly + 2));
  s += vfilter0.w * i24(wiener_sample(lx, ly + 3));
  s += vfilter1.x * i24(wiener_sample(lx, ly + 4));
  s += vfilter1.y * i24(wiener_sample(lx, ly + 5));
  s += vfilter1.z * i24(wiener_sample(lx, ly + 6));
  return Round2(s, InterRound1);
}

#ifdef __spirv__
int wiener_filter_uniform(uint lx, uint ly, int unit_id, int bit_depth, bool active) {
  const int horizontal_bias = 1 << (bit_depth + 6 - InterRound0 + InterRound0);
  const int limit = (1 << (bit_depth + 1 + 7 - InterRound0)) - 1;
  const int offset = unit_id * 64;
  if (active) {
    const int4 hfilter0 = LrWiener.Load4(offset + 0);
    const int4 hfilter1 = LrWiener.Load4(offset + 16);

    for (uint r = ly; r < INPUT_HEIGHT; r += WG_HEIGHT) {
      int s = (input_sample(lx + 4, r) << 7) + horizontal_bias;
      s += hfilter0.x * input_sample(lx + 1, r);
      s += hfilter0.y * input_sample(lx + 2, r);
      s += hfilter0.z * input_sample(lx + 3, r);
      s += hfilter0.w * input_sample(lx + 4, r);
      s += hfilter1.x * input_sample(lx + 5, r);
      s += hfilter1.y * input_sample(lx + 6, r);
      s += hfilter1.z * input_sample(lx + 7, r);
      work[wiener_index(lx, r)] = clamp(Round2(s, InterRound0), 0, limit);
    }
  }

  GroupMemoryBarrierWithGroupSync();

  if (!active) return 0;
  const int4 vfilter0 = LrWiener.Load4(offset + 32);
  const int4 vfilter1 = LrWiener.Load4(offset + 48);
  int s = (wiener_sample(lx, ly + 3) << 7) - (1 << (bit_depth + InterRound1 - 1));
  s += vfilter0.x * wiener_sample(lx, ly + 0);
  s += vfilter0.y * wiener_sample(lx, ly + 1);
  s += vfilter0.z * wiener_sample(lx, ly + 2);
  s += vfilter0.w * wiener_sample(lx, ly + 3);
  s += vfilter1.x * wiener_sample(lx, ly + 4);
  s += vfilter1.y * wiener_sample(lx, ly + 5);
  s += vfilter1.z * wiener_sample(lx, ly + 6);
  return Round2(s, InterRound1);
}
#endif

#ifndef LR_WIENER_ONLY
// round(2^SGRPROJ_RECIP_BITS / n), where n is the area of the box.
static const uint SGR_RECIP_5X5 = ((1 << SGRPROJ_RECIP_BITS) + 12) / 25;
static const uint SGR_RECIP_3X3 = ((1 << SGRPROJ_RECIP_BITS) + 4) / 9;

uint lookup_sgr_a2(uint z) {
  const uint word = work[A2_BASE + (z >> 2)];
  return ((word >> ((z & 3) * 8)) & 255) + 1;
}

uint2 source_column3(uint x, uint y) {
  const uint3 samples = uint3(input_sample(x, y), input_sample(x, y + 1), input_sample(x, y + 2));
  const uint3 squares = u24(samples) * u24(samples);
  return uint2(samples.x + samples.y + samples.z, squares.x + squares.y + squares.z);
}

void store_column(uint at, uint count, uint2 sums) {
  work[at] = sums.x;
  work[at + count] = sums.y;
}

uint2 load_column(uint at, uint count) {
  return uint2(work[at], work[at + count]);
}

void vertical_sums(uint id, bool use3) {
  // The radius-two filter consumes only coefficient rows centered at -1, 1 and 3.
  // Build their five-row column sums and reuse the middle three rows for radius one.
  for (uint idx = id; idx < COLUMN5_COUNT; idx += WG_THREADS) {
    const uint row = idx / COLUMN5_WIDTH;
    const uint x = idx - row * COLUMN5_WIDTH;
    const uint y = 2 * row;
    const uint2 middle = source_column3(x + 1, y + 1);
    const uint above = input_sample(x + 1, y);
    const uint below = input_sample(x + 1, y + 4);
    const uint2 outer = uint2(above + below, u24(above) * u24(above) + u24(below) * u24(below));
    store_column(COLUMN5_BASE + idx, COLUMN5_COUNT, middle + outer);
    if (use3 && x > 0 && x < COLUMN5_WIDTH - 1) {
      store_column(COLUMN3_BASE + y * COLUMN3_WIDTH + x - 1, COLUMN3_COUNT, middle);
    }
  }
  // The remaining radius-one centers are 0, 2 and 4. Their tile has one less halo column on each side.
  if (use3 && id < COLUMN3_COUNT / 2) {
    const uint row = id / COLUMN3_WIDTH;
    const uint x = id - row * COLUMN3_WIDTH;
    const uint y = 2 * row + 1;
    store_column(COLUMN3_BASE + y * COLUMN3_WIDTH + x, COLUMN3_COUNT, source_column3(x + 2, y + 1));
  }
}

uint pack_box(uint2 sums, uint area, uint reciprocal, uint strength, uint2 shifts, uint2 rounding) {
  const uint2 normalized = (sums + rounding) >> shifts;
  const uint variance = max(0, int(u24(normalized.y) * area - u24(normalized.x) * u24(normalized.x)));
  const uint z = Round2(u24(variance) * u24(strength), SGRPROJ_MTABLE_BITS);
  const uint a2 = lookup_sgr_a2(min(z, 255u));
  // The first product fits 24 bits up to 10 bits a sample, the depths of the decoder: at most 255 * 25 * 1023.
  // With 12 bits it would not.
  const uint b2 = u24(u24((1 << SGRPROJ_SGR_BITS) - a2) * u24(sums.x)) * reciprocal;
  // a2 can equal 256. Rounded b2 is bounded by 256 times the largest sample and fits above it.
  return a2 | (Round2(b2, SGRPROJ_RECIP_BITS) << 9);
}

uint2 load_box(uint at) {
  const uint packed = work[at];
  return uint2(packed & 511, packed >> 9);
}

void box_sums5(uint id, uint strength, uint2 shifts, uint2 rounding) {
  if (id < BOX3_COUNT / 2) {
    const uint y = id / BOX_WIDTH;
    const uint x = id - y * BOX_WIDTH;
    const uint column = COLUMN5_BASE + y * COLUMN5_WIDTH + x;
    uint2 sums = uint2(0, 0);
    [unroll] for (uint dx = 0; dx < 5; ++dx) {
      sums += load_column(column + dx, COLUMN5_COUNT);
    }
    work[BOX3_COUNT + id] = pack_box(sums, 25u, SGR_RECIP_5X5, strength, shifts, rounding);
  }
}

void box_sums3(uint id, bool reuse_columns, uint box_base, uint strength, uint2 shifts, uint2 rounding) {
  for (uint idx = id; idx < BOX3_COUNT; idx += WG_THREADS) {
    const uint y = idx / BOX_WIDTH;
    const uint x = idx - y * BOX_WIDTH;
    uint2 sums = uint2(0, 0);
    [branch] if (reuse_columns) {
      const uint column = COLUMN3_BASE + y * COLUMN3_WIDTH + x;
      [unroll] for (uint dx = 0; dx < 3; ++dx) {
        sums += load_column(column + dx, COLUMN3_COUNT);
      }
    } else {
      [unroll] for (uint dx = 0; dx < 3; ++dx) {
        sums += source_column3(x + dx + 2, y + 1);
      }
    }
    work[box_base + idx] = pack_box(sums, 9u, SGR_RECIP_3X3, strength, shifts, rounding);
  }
}

uint2 filter5_row(uint row, uint x) {
  const uint at = BOX3_COUNT + row * BOX_WIDTH + x;
  return 5u * (load_box(at) + load_box(at + 2)) + 6u * load_box(at + 1);
}

int box_filter5(uint x, uint y, uint sample) {
  const uint row = y / 2;
  const bool even = (y & 1) == 0;
  uint2 coefficients = filter5_row(row + 1, x);
  if (even) {
    coefficients += filter5_row(row, x);
  }
  const uint shift = even ? 5 : 4;
  const uint v = u24(coefficients.x) * u24(sample) + coefficients.y;
  return Round2(v, SGRPROJ_SGR_BITS + shift - SGRPROJ_RST_BITS);
}

int box_filter3(uint x, uint y, uint sample, uint box_base) {
  uint2 coefficients = uint2(0, 0);
  [unroll] for (uint dy = 0; dy < 3; ++dy) {
    [unroll] for (uint dx = 0; dx < 3; ++dx) {
      const uint2 box = load_box(box_base + (y + dy) * BOX_WIDTH + x + dx);
      coefficients += (dx == 1 || dy == 1 ? 4u : 3u) * box;
    }
  }
  const uint v = u24(coefficients.x) * u24(sample) + coefficients.y;
  return Round2(v, SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS);
}


int sgr_filter(uint lx, uint ly, uint id, int4 rType, int bit_depth) {
  const int4 params = data.Sgr_Params[rType.w];
  const int sample_shift = bit_depth - 8;
  const uint2 shifts = uint2(sample_shift, 2 * sample_shift);
  const uint2 rounding = (uint2(1, 1) << shifts) >> 1u;

  const bool use5 = params.x != 0;
  const bool use3 = params.y != 0;
  const int sample = input_sample(lx + 4, ly + 3);
  const int u = sample << SGRPROJ_RST_BITS;

  // With radius two, the column barrier also ends all input reads. Without it,
  // write radius-one coefficients into the unused column area.
  const uint box_base = use5 ? 0 : COLUMN5_BASE;
  if (use5) {
    vertical_sums(id, use3);
    GroupMemoryBarrierWithGroupSync();
    box_sums5(id, params.z, shifts, rounding);
  }
  if (use3) {
    box_sums3(id, use5, box_base, params.w, shifts, rounding);
  }
  GroupMemoryBarrierWithGroupSync();

  int filtered5 = u;
  int filtered3 = u;
  [branch] if (use5) {
    filtered5 = box_filter5(lx, ly, sample);
  }
  [branch] if (use3) {
    filtered3 = box_filter3(lx, ly, sample, box_base);
  }
  const int w0 = rType.y;
  const int w1 = rType.z;
  const int w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
  const int v = i24(w1) * i24(u) + i24(w0) * i24(filtered5) + i24(w2) * i24(filtered3);
  return Round2(v, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
}

#ifdef __spirv__
int sgr_filter_uniform(uint lx, uint ly, uint id, int4 rType, int bit_depth, bool active) {
  const int4 params = active ? data.Sgr_Params[rType.w] : int4(0, 0, 0, 0);
  const int sample_shift = bit_depth - 8;
  const uint2 shifts = uint2(sample_shift, 2 * sample_shift);
  const uint2 rounding = (uint2(1, 1) << shifts) >> 1u;

  const bool use5 = active && params.x != 0;
  const bool use3 = active && params.y != 0;
  const int sample = active ? input_sample(lx + 4, ly + 3) : 0;
  const int u = sample << SGRPROJ_RST_BITS;

  const uint box_base = use5 ? 0 : COLUMN5_BASE;
  if (use5) {
    vertical_sums(id, use3);
  }
  GroupMemoryBarrierWithGroupSync();
  if (use5) {
    box_sums5(id, params.z, shifts, rounding);
  }
  if (use3) {
    box_sums3(id, use5, box_base, params.w, shifts, rounding);
  }
  GroupMemoryBarrierWithGroupSync();

  if (!active) return 0;
  int filtered5 = u;
  int filtered3 = u;
  [branch] if (use5) {
    filtered5 = box_filter5(lx, ly, sample);
  }
  [branch] if (use3) {
    filtered3 = box_filter3(lx, ly, sample, box_base);
  }
  const int w0 = rType.y;
  const int w1 = rType.z;
  const int w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
  const int v = w1 * u + w0 * filtered5 + w2 * filtered3;
  return Round2(v, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
}
#endif
#endif

#ifdef LR_OUTPUT_SP_TEX
int4 unpack_src4(uint2 w_hbd, uint w_8, bool hbd) {
  if (hbd) {
    return int4((int)(w_hbd.x & 0xffffu), (int)(w_hbd.x >> 16), (int)(w_hbd.y & 0xffffu), (int)(w_hbd.y >> 16));
  }
  return int4((int)(w_8 & 255u), (int)((w_8 >> 8) & 255u), (int)((w_8 >> 16) & 255u), (int)(w_8 >> 24));
}

// Loads the 24x10 input halo for plane `pid` into `work[0..INPUT_WORDS)` and, for SGR, populates
// the a2 lookup table at `work[A2_BASE..A2_BASE+63]`. Must be followed by a group sync.
void load_plane_input(int pid, int gx, int gy, int lx, int ly, int rtype_x) {
  const int subsampling = pl[pid].subsampling;
  const bool hbd = pl[pid].hbd != 0;
  const PlaneInfo plane = pl[pid].plane;
  const int stripe_id = uint((gy << subsampling) + 8) / STRIPE_SIZE;
  const int StripeStartY = ((stripe_id * STRIPE_SIZE) - 8) >> subsampling;
  const int StripeEndY = StripeStartY + (STRIPE_SIZE >> subsampling) - 1;
  const int pp_offset = pl[pid].pp_offset;

  if (lx < WG_WIDTH / 4 + 2) {
    const int nc_x = (lx << 2) + gx - 4;
    const int c_x = clamp(nc_x, 0, plane.width - 1) & ~3;
    const int last_sample = nc_x < 0 ? 0 : plane.width - c_x - 1;
    const int first_sample = nc_x - c_x >= 4 ? last_sample : 0;
    for (int y = ly; y < INPUT_HEIGHT; y += WG_HEIGHT) {
      const int at = y * INPUT_WIDTH + 4 * lx;
      int c_y = clamp(y + gy - 3, StripeStartY - 2, StripeEndY + 2);
      c_y = clamp(c_y, 0, plane.height - 1);
      int offset = (c_y < StripeStartY || c_y > StripeEndY) ? pp_offset : plane.offset;
      offset += c_y * plane.stride;

      if (hbd) {
        int shift_max = last_sample * 16;
        int shift_min = first_sample * 16;
        uint2 input_char = src.Load2(offset + (c_x << 1));
        uint4 shift = uint4(clamp(0, shift_min, shift_max), clamp(16, shift_min, shift_max),
                            clamp(32, shift_min, shift_max), clamp(48, shift_min, shift_max));
        work[at + 0] = (shift.x > 16 ? (input_char.y >> (shift.x - 32)) : (input_char.x >> shift.x)) & 0xffff;
        work[at + 1] = (shift.y > 16 ? (input_char.y >> (shift.y - 32)) : (input_char.x >> shift.y)) & 0xffff;
        work[at + 2] = (shift.z > 16 ? (input_char.y >> (shift.z - 32)) : (input_char.x >> shift.z)) & 0xffff;
        work[at + 3] = (shift.w > 16 ? (input_char.y >> (shift.w - 32)) : (input_char.x >> shift.w)) & 0xffff;
      } else {
        int shift_max = last_sample * 8;
        int shift_min = first_sample * 8;
        uint input_char = src.Load(offset + c_x);
        work[at + 0] = (input_char >> clamp(0, shift_min, shift_max)) & 255;
        work[at + 1] = (input_char >> clamp(8, shift_min, shift_max)) & 255;
        work[at + 2] = (input_char >> clamp(16, shift_min, shift_max)) & 255;
        work[at + 3] = (input_char >> clamp(24, shift_min, shift_max)) & 255;
      }
    }
  }

#ifndef LR_WIENER_ONLY
  if (rtype_x == RESTORE_SGRPROJ && ly == 0) {
    const uint4 packed = data.Sgr_A2Packed[lx];
    work[A2_BASE + 4 * lx] = packed.x;
    work[A2_BASE + 4 * lx + 1] = packed.y;
    work[A2_BASE + 4 * lx + 2] = packed.z;
    work[A2_BASE + 4 * lx + 3] = packed.w;
  }
#endif
}

int restore_chroma_plane(int pid, bool do_rst, int gx, int gy, int lx, int ly, uint id, bool write_fb, bool pre_sync,
                         out bool used_work) {
  const int subsampling = pl[pid].subsampling;
  const bool hbd = pl[pid].hbd != 0;
  const PlaneInfo plane = pl[pid].plane;
  const int dst_offset = pl[pid].dst_offset;

  int unitId = 0;
  int4 rType = int4(RESTORE_NONE, 0, 0, 0);
  [branch] if (do_rst) {
    UnitsInfo units = pl[pid].units;
    int shift = pl[pid].unit_shift;
    int unitCol = min(units.Cols - 1, uint(gx + 1) >> shift);
    int unitRow = min(units.Rows - 1, uint(gy + 1 + (8 >> subsampling)) >> shift);
    unitId = unitRow * units.Stride + unitCol + pl[pid].Lr_buffer_offset;
#ifdef LR_WIENER_ONLY
    rType.x = LrTypeSgr.Load(unitId * 16);
#else
    rType = LrTypeSgr.Load4(unitId * 16);
#endif
  }

  if (rType.x == RESTORE_NONE) {
    used_work = false;
    const int px4 = (gx + lx) & ~3;
    const int lane4 = lx & 3;
    const int row_offset = (gy + ly) * plane.stride;
    if (hbd) {
      const int at = row_offset + (px4 << 1);
      const uint2 w = src.Load2(plane.offset + at);
      if (write_fb && lane4 == 0) dst.Store2(dst_offset + at, w);
      return (int)((lane4 >= 2 ? (w.y >> ((lane4 - 2) * 16)) : (w.x >> (lane4 * 16))) & 0xffffu);
    } else {
      const int at = row_offset + px4;
      const uint w = src.Load(plane.offset + at);
      if (write_fb && lane4 == 0) dst.Store(dst_offset + at, w);
      return (int)((w >> (lane4 * 8)) & 255u);
    }
  }

  used_work = true;
  if (pre_sync) {
    // Ensure all threads finish reading work[] for U before V loads its halo into work[].
    GroupMemoryBarrierWithGroupSync();
  }
  load_plane_input(pid, gx, gy, lx, ly, rType.x);
  GroupMemoryBarrierWithGroupSync();

  const int bit_depth = pl[pid].bit_depth;
  const int sample_max = (1 << bit_depth) - 1;
#ifdef LR_WIENER_ONLY
#ifndef __spirv__
  (void)id;
#endif
  const int filtered = wiener_filter(lx, ly, unitId, bit_depth);
#else
  int filtered = 0;
  [branch] if (rType.x == RESTORE_WIENER) {
    filtered = wiener_filter(lx, ly, unitId, bit_depth);
  } else if (rType.x == RESTORE_SGRPROJ) {
    filtered = sgr_filter(lx, ly, id, rType, bit_depth);
  }
#endif
  const int val = clamp(filtered, 0, sample_max);
  if (write_fb) {
    output[ly][lx] = val;
    GroupMemoryBarrierWithGroupSync();
    if (lx < WG_WIDTH / 4) {
      if (hbd) {
        dst.Store2(dst_offset + (gy + ly) * plane.stride + (gx + lx * 4) * 2,
                   uint2((output[ly][lx * 4 + 0] << 0) | (output[ly][lx * 4 + 1] << 16),
                         (output[ly][lx * 4 + 2] << 0) | (output[ly][lx * 4 + 3] << 16)));
      } else {
        dst.Store(dst_offset + (gy + ly) * plane.stride + gx + lx * 4,
                  (output[ly][lx * 4 + 0] << 0) | (output[ly][lx * 4 + 1] << 8) | (output[ly][lx * 4 + 2] << 16) |
                      (output[ly][lx * 4 + 3] << 24));
      }
    }
  }
  return val;
}
#endif

// One thread group restores 16x4 samples, one thread each. The work goes in passes, and a pass reads from
// the group memory what all threads of the group wrote in the pass before: the samples around the group,
// then the rows of the Wiener filter or the box sums of the self guided filter, then the restored samples,
// which one thread in four stores as words. The threads of a group run in no particular order, so there is
// a group sync between two passes. (Upstream had one plain group memory barrier, after the first pass,
// which makes no thread wait, and nothing between the others: that held only where the 64 threads of a
// group ran in lockstep, as one wave.) A group sync has to be reached by all threads of the group: which
// filter a group runs, and whether it leaves early, depends on the group only (the restoration unit it is
// in), not on the thread.
[numthreads(WG_WIDTH, WG_HEIGHT, 1)]
void main(uint3 local : SV_GroupThreadID, uint3 group : SV_GroupID, uint id : SV_GroupIndex) {
  const int gx = group.x * WG_WIDTH;
  const int gy = group.y * WG_HEIGHT;
  const int lx = local.x;
  const int ly = local.y;

#ifdef LR_OUTPUT_SP_TEX
  const bool write_fb = (out_flags & LR_FLAG_WRITE_FB) != 0;
  const bool out_luma = (out_flags & LR_FLAG_OUT_LUMA) != 0;
  const bool out_chroma = (out_flags & LR_FLAG_OUT_CHROMA) != 0;
  const bool is_monochrome = (out_flags & LR_FLAG_MONOCHROME) != 0;
  const bool combined_chroma = (out_flags & LR_FLAG_COMBINED_CHROMA) != 0;

  if (combined_chroma) {
    const bool hbd = pl[1].hbd != 0;
    const PlaneInfo plane_u = pl[1].plane;
    if (is_monochrome && !write_fb) {
      const int cx = gx + lx;
      const int cy = gy + ly;
      if (out_chroma && cx < plane_u.width && cy < plane_u.height) {
        const uint neu = (uint)(hbd ? 512 : 128) << (hbd ? 6u : 0u);
        sp_chroma[int2(cx, cy)] = uint2(neu, neu);
      }
      return;
    }
    bool used_work_u = false;
    const int u_val =
        restore_chroma_plane(1, (do_restoration & 1) != 0, gx, gy, lx, ly, id, write_fb, false, used_work_u);
    bool used_work_v = false;
    const int v_val = restore_chroma_plane(2, (do_restoration & 2) != 0, gx, gy, lx, ly, id, write_fb,
                                           used_work_u && !write_fb, used_work_v);
    if (out_chroma) {
      const int cx = gx + lx;
      const int cy = gy + ly;
      if (cx < plane_u.width && cy < plane_u.height) {
        const uint shift = hbd ? 6u : 0u;
        const uint neu = (uint)(hbd ? 512 : 128) << shift;
        sp_chroma[int2(cx, cy)] = is_monochrome ? uint2(neu, neu) : uint2((uint)u_val << shift, (uint)v_val << shift);
      }
    }
    return;
  }
#endif

  const int subsampling = pl[plane_id].subsampling;
  const bool hbd = pl[plane_id].hbd != 0;
  const PlaneInfo plane = pl[plane_id].plane;
  const int dst_offset = pl[plane_id].dst_offset;

  // Copy-only planes have a dummy grid. Skip their read of the root SRV.
  int unitId = 0;
  int4 rType = int4(RESTORE_NONE, 0, 0, 0);
  [branch] if (do_restoration) {
    UnitsInfo units = pl[plane_id].units;
    int shift = pl[plane_id].unit_shift;
    int unitCol = min(units.Cols - 1, uint(gx + 1) >> shift);
    int unitRow = min(units.Rows - 1, uint(gy + 1 + (8 >> subsampling)) >> shift);
    unitId = unitRow * units.Stride + unitCol + pl[plane_id].Lr_buffer_offset;
#ifdef LR_WIENER_ONLY
    rType.x = LrTypeSgr.Load(unitId * 16);
#else
    rType = LrTypeSgr.Load4(unitId * 16);
#endif
  }

#ifndef __spirv__
  if (rType.x == RESTORE_NONE) {
    if ((lx & 3) == 0) {
      const int row_offset = (gy + ly) * plane.stride;
      if (hbd) {
        int at = row_offset + ((gx + lx) << 1);
        uint2 v = src.Load2(plane.offset + at);
#ifdef LR_OUTPUT_SP_TEX
        if (write_fb) dst.Store2(dst_offset + at, v);
        if (out_luma) sp_store_luma(gx + lx, gy + ly, unpack_src4(v, 0u, true), plane.width, plane.height, 1, int2(0, 0));
#else
        dst.Store2(dst_offset + at, v);
#endif
      } else {
        int at = row_offset + gx + lx;
        uint v = src.Load(plane.offset + at);
#ifdef LR_OUTPUT_SP_TEX
        if (write_fb) dst.Store(dst_offset + at, v);
        if (out_luma) sp_store_luma(gx + lx, gy + ly, unpack_src4(uint2(0u, 0u), v, false), plane.width, plane.height, 0, int2(0, 0));
#else
        dst.Store(dst_offset + at, v);
#endif
      }
    }
    return;
  }

  const int stripe_id = uint((gy << subsampling) + 8) / STRIPE_SIZE;
  const int StripeStartY = ((stripe_id * STRIPE_SIZE) - 8) >> subsampling;
  const int StripeEndY = StripeStartY + (STRIPE_SIZE >> subsampling) - 1;
  const int pp_offset = pl[plane_id].pp_offset;
  const int bit_depth = pl[plane_id].bit_depth;
  const int sample_max = (1 << bit_depth) - 1;

  if (lx < WG_WIDTH / 4 + 2) {
    const int nc_x = (lx << 2) + gx - 4;
    const int c_x = clamp(nc_x, 0, plane.width - 1) & ~3;
    const int last_sample = nc_x < 0 ? 0 : plane.width - c_x - 1;
    const int first_sample = nc_x - c_x >= 4 ? last_sample : 0;
    for (int y = ly; y < INPUT_HEIGHT; y += WG_HEIGHT) {
      const int at = y * INPUT_WIDTH + 4 * lx;
      int c_y = clamp(y + gy - 3, StripeStartY - 2, StripeEndY + 2);
      c_y = clamp(c_y, 0, plane.height - 1);
      int offset = (c_y < StripeStartY || c_y > StripeEndY) ? pp_offset : plane.offset;
      offset += c_y * plane.stride;

      if (hbd) {
        int shift_max = last_sample * 16;
        int shift_min = first_sample * 16;
        uint2 input_char = src.Load2(offset + (c_x << 1));
        uint4 shift = uint4(clamp(0, shift_min, shift_max), clamp(16, shift_min, shift_max),
                            clamp(32, shift_min, shift_max), clamp(48, shift_min, shift_max));
        work[at + 0] = (shift.x > 16 ? (input_char.y >> (shift.x - 32)) : (input_char.x >> shift.x)) & 0xffff;
        work[at + 1] = (shift.y > 16 ? (input_char.y >> (shift.y - 32)) : (input_char.x >> shift.y)) & 0xffff;
        work[at + 2] = (shift.z > 16 ? (input_char.y >> (shift.z - 32)) : (input_char.x >> shift.z)) & 0xffff;
        work[at + 3] = (shift.w > 16 ? (input_char.y >> (shift.w - 32)) : (input_char.x >> shift.w)) & 0xffff;
      } else {
        int shift_max = last_sample * 8;
        int shift_min = first_sample * 8;
        uint input_char = src.Load(offset + c_x);
        work[at + 0] = (input_char >> clamp(0, shift_min, shift_max)) & 255;
        work[at + 1] = (input_char >> clamp(8, shift_min, shift_max)) & 255;
        work[at + 2] = (input_char >> clamp(16, shift_min, shift_max)) & 255;
        work[at + 3] = (input_char >> clamp(24, shift_min, shift_max)) & 255;
      }
    }
  }

#ifndef LR_WIENER_ONLY
  // The first group sync also publishes the a2 table. Lookups in the box passes use group memory.
  if (rType.x == RESTORE_SGRPROJ && ly == 0) {
    const uint4 packed = data.Sgr_A2Packed[lx];
    work[A2_BASE + 4 * lx] = packed.x;
    work[A2_BASE + 4 * lx + 1] = packed.y;
    work[A2_BASE + 4 * lx + 2] = packed.z;
    work[A2_BASE + 4 * lx + 3] = packed.w;
  }
#endif

  GroupMemoryBarrierWithGroupSync();

#ifdef LR_WIENER_ONLY
#ifndef __spirv__
  (void)id;
#endif
  const int filtered = wiener_filter(lx, ly, unitId, bit_depth);
#else
  int filtered;
  [branch] if (rType.x == RESTORE_WIENER) {
    filtered = wiener_filter(lx, ly, unitId, bit_depth);
  } else if (rType.x == RESTORE_SGRPROJ) {
    filtered = sgr_filter(lx, ly, id, rType, bit_depth);
  } else {
    return;
  }
#endif
  const int val = clamp(filtered, 0, sample_max);

#ifdef LR_OUTPUT_SP_TEX
  if (out_luma) {
    const int px = gx + lx;
    const int py = gy + ly;
    if (px < plane.width && py < plane.height) {
      const uint s = (uint)val << (hbd ? 6u : 0u);
      sp_luma[int2(px, py)] = s;
      const bool rep_x = ((plane.width & 1) != 0) && (px == plane.width - 1);
      const bool rep_y = ((plane.height & 1) != 0) && (py == plane.height - 1);
      if (rep_x) sp_luma[int2(px + 1, py)] = s;
      if (rep_y) sp_luma[int2(px, py + 1)] = s;
      if (rep_x && rep_y) sp_luma[int2(px + 1, py + 1)] = s;
    }
  }
  if (!write_fb) return;
#endif

  output[ly][lx] = val;
  GroupMemoryBarrierWithGroupSync();

  if (lx < WG_WIDTH / 4) {
    if (hbd) {
      dst.Store2(dst_offset + (gy + ly) * plane.stride + (gx + lx * 4) * 2,
                 uint2((output[ly][lx * 4 + 0] << 0) | (output[ly][lx * 4 + 1] << 16),
                       (output[ly][lx * 4 + 2] << 0) | (output[ly][lx * 4 + 3] << 16)));
    } else {
      dst.Store(dst_offset + (gy + ly) * plane.stride + gx + lx * 4,
                (output[ly][lx * 4 + 0] << 0) | (output[ly][lx * 4 + 1] << 8) | (output[ly][lx * 4 + 2] << 16) |
                    (output[ly][lx * 4 + 3] << 24));
    }
  }
#else
  // Keep every GroupMemoryBarrierWithGroupSync in uniform control flow for WGSL.
  const bool do_restore = rType.x != RESTORE_NONE;
  if (!do_restore) {
    if ((lx & 3) == 0) {
      const int row_offset = (gy + ly) * plane.stride;
      if (hbd) {
        int at = row_offset + ((gx + lx) << 1);
        uint2 v = src.Load2(plane.offset + at);
#ifdef LR_OUTPUT_SP_TEX
        if (write_fb) dst.Store2(dst_offset + at, v);
        if (out_luma) sp_store_luma(gx + lx, gy + ly, unpack_src4(v, 0u, true), plane.width, plane.height, 1, int2(0, 0));
#else
        dst.Store2(dst_offset + at, v);
#endif
      } else {
        int at = row_offset + gx + lx;
        uint v = src.Load(plane.offset + at);
#ifdef LR_OUTPUT_SP_TEX
        if (write_fb) dst.Store(dst_offset + at, v);
        if (out_luma) sp_store_luma(gx + lx, gy + ly, unpack_src4(uint2(0u, 0u), v, false), plane.width, plane.height, 0, int2(0, 0));
#else
        dst.Store(dst_offset + at, v);
#endif
      }
    }
  }

  const int stripe_id = uint((gy << subsampling) + 8) / STRIPE_SIZE;
  const int StripeStartY = ((stripe_id * STRIPE_SIZE) - 8) >> subsampling;
  const int StripeEndY = StripeStartY + (STRIPE_SIZE >> subsampling) - 1;
  const int pp_offset = pl[plane_id].pp_offset;
  const int bit_depth = pl[plane_id].bit_depth;
  const int sample_max = (1 << bit_depth) - 1;

  if (do_restore && lx < WG_WIDTH / 4 + 2) {
    const int nc_x = (lx << 2) + gx - 4;
    const int c_x = clamp(nc_x, 0, plane.width - 1) & ~3;
    const int last_sample = nc_x < 0 ? 0 : plane.width - c_x - 1;
    const int first_sample = nc_x - c_x >= 4 ? last_sample : 0;
    for (int y = ly; y < INPUT_HEIGHT; y += WG_HEIGHT) {
      const int at = y * INPUT_WIDTH + 4 * lx;
      int c_y = clamp(y + gy - 3, StripeStartY - 2, StripeEndY + 2);
      c_y = clamp(c_y, 0, plane.height - 1);
      int offset = (c_y < StripeStartY || c_y > StripeEndY) ? pp_offset : plane.offset;
      offset += c_y * plane.stride;

      if (hbd) {
        int shift_max = last_sample * 16;
        int shift_min = first_sample * 16;
        uint2 input_char = src.Load2(offset + (c_x << 1));
        uint4 shift = uint4(clamp(0, shift_min, shift_max), clamp(16, shift_min, shift_max),
                            clamp(32, shift_min, shift_max), clamp(48, shift_min, shift_max));
        work[at + 0] = (shift.x > 16 ? (input_char.y >> (shift.x - 32)) : (input_char.x >> shift.x)) & 0xffff;
        work[at + 1] = (shift.y > 16 ? (input_char.y >> (shift.y - 32)) : (input_char.x >> shift.y)) & 0xffff;
        work[at + 2] = (shift.z > 16 ? (input_char.y >> (shift.z - 32)) : (input_char.x >> shift.z)) & 0xffff;
        work[at + 3] = (shift.w > 16 ? (input_char.y >> (shift.w - 32)) : (input_char.x >> shift.w)) & 0xffff;
      } else {
        int shift_max = last_sample * 8;
        int shift_min = first_sample * 8;
        uint input_char = src.Load(offset + c_x);
        work[at + 0] = (input_char >> clamp(0, shift_min, shift_max)) & 255;
        work[at + 1] = (input_char >> clamp(8, shift_min, shift_max)) & 255;
        work[at + 2] = (input_char >> clamp(16, shift_min, shift_max)) & 255;
        work[at + 3] = (input_char >> clamp(24, shift_min, shift_max)) & 255;
      }
    }
  }

#ifndef LR_WIENER_ONLY
  if (do_restore && rType.x == RESTORE_SGRPROJ && ly == 0) {
    const uint4 packed = data.Sgr_A2Packed[lx];
    work[A2_BASE + 4 * lx] = packed.x;
    work[A2_BASE + 4 * lx + 1] = packed.y;
    work[A2_BASE + 4 * lx + 2] = packed.z;
    work[A2_BASE + 4 * lx + 3] = packed.w;
  }
#endif

  GroupMemoryBarrierWithGroupSync();

#ifdef LR_WIENER_ONLY
  const bool do_write = do_restore;
  const int filtered = wiener_filter_uniform(lx, ly, unitId, bit_depth, do_restore);
#else
  const bool do_wiener = do_restore && rType.x == RESTORE_WIENER;
  const bool do_sgr = do_restore && rType.x == RESTORE_SGRPROJ;
  const bool do_write = do_wiener || do_sgr;
  const int fw = wiener_filter_uniform(lx, ly, unitId, bit_depth, do_wiener);
  const int fs = sgr_filter_uniform(lx, ly, id, rType, bit_depth, do_sgr);
  const int filtered = do_wiener ? fw : fs;
#endif
  const int val = clamp(filtered, 0, sample_max);

#ifdef LR_OUTPUT_SP_TEX
  if (do_write && out_luma) {
    const int px = gx + lx;
    const int py = gy + ly;
    if (px < plane.width && py < plane.height) {
      const uint s = (uint)val << (hbd ? 6u : 0u);
      sp_luma[int2(px, py)] = s;
      const bool rep_x = ((plane.width & 1) != 0) && (px == plane.width - 1);
      const bool rep_y = ((plane.height & 1) != 0) && (py == plane.height - 1);
      if (rep_x) sp_luma[int2(px + 1, py)] = s;
      if (rep_y) sp_luma[int2(px, py + 1)] = s;
      if (rep_x && rep_y) sp_luma[int2(px + 1, py + 1)] = s;
    }
  }
  const bool do_fb_store = do_write && write_fb;
#else
  const bool do_fb_store = do_write;
#endif

  if (do_fb_store) {
    output[ly][lx] = val;
  }
  GroupMemoryBarrierWithGroupSync();

  if (do_fb_store && lx < WG_WIDTH / 4) {
    if (hbd) {
      dst.Store2(dst_offset + (gy + ly) * plane.stride + (gx + lx * 4) * 2,
                 uint2((output[ly][lx * 4 + 0] << 0) | (output[ly][lx * 4 + 1] << 16),
                       (output[ly][lx * 4 + 2] << 0) | (output[ly][lx * 4 + 3] << 16)));
    } else {
      dst.Store(dst_offset + (gy + ly) * plane.stride + gx + lx * 4,
                (output[ly][lx * 4 + 0] << 0) | (output[ly][lx * 4 + 1] << 8) | (output[ly][lx * 4 + 2] << 16) |
                    (output[ly][lx * 4 + 3] << 24));
    }
  }
#endif
}
