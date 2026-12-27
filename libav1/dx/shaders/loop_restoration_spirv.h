// Uniform-control-flow loop restoration helpers and main body for __spirv__ / WGSL
// (included from loop_restoration.hlsl).

#ifdef LR_SPIRV_WIENER
#ifdef WIENER_WGSL_DIRECT
void load_wiener_row_src(int gx, int x0, int row_y, int StripeStartY, int StripeEndY,
                         int pp_offset, PlaneInfo plane, bool hbd, bool interior,
                         out int p0, out int p1, out int p2, out int p3,
                         out int p4, out int p5, out int p6, out int p7) {
  int c_y = clamp(row_y, StripeStartY - 2, StripeEndY + 2);
  c_y = clamp(c_y, 0, plane.height - 1);
  int row_off = ((c_y < StripeStartY || c_y > StripeEndY) ? pp_offset : plane.offset) + c_y * plane.stride;
  const int sx = gx + x0 - 3;
  if (interior) {
    if (hbd) {
      // sx is always odd (gx multiple of 16, x0 even), so (sx - 1) is even and 4-byte aligned.
      const int base = row_off + ((sx - 1) << 1);
      const uint4 a = src.Load4(base);
      const uint a4 = src.Load(base + 16);
      p0 = int(a.x >> 16);
      p1 = int(a.y & 0xffffu);
      p2 = int(a.y >> 16);
      p3 = int(a.z & 0xffffu);
      p4 = int(a.z >> 16);
      p5 = int(a.w & 0xffffu);
      p6 = int(a.w >> 16);
      p7 = int(a4 & 0xffffu);
    } else {
      // sx is odd so sh is 8 or 24 (never 0).
      const int base = row_off + (sx & ~3);
      const uint sh = uint((sx & 3) * 8);
      const uint3 w = src.Load3(base);
      const uint lo = (w.x >> sh) | ((w.y << (24u - sh)) << 8u);
      const uint hi = (w.y >> sh) | ((w.z << (24u - sh)) << 8u);
      p0 = int((lo >> 0) & 255u);
      p1 = int((lo >> 8) & 255u);
      p2 = int((lo >> 16) & 255u);
      p3 = int((lo >> 24) & 255u);
      p4 = int((hi >> 0) & 255u);
      p5 = int((hi >> 8) & 255u);
      p6 = int((hi >> 16) & 255u);
      p7 = int((hi >> 24) & 255u);
    }
  } else {
    const int wmax = plane.width - 1;
    int s[8];
    [unroll] for (int k = 0; k < 8; ++k) {
      const int cx = clamp(sx + k, 0, wmax);
      if (hbd) {
        const uint word = src.Load(row_off + ((cx & ~1) << 1));
        s[k] = int(((cx & 1) != 0 ? (word >> 16) : (word & 0xffffu)));
      } else {
        const uint word = src.Load(row_off + (cx & ~3));
        s[k] = int((word >> uint((cx & 3) * 8)) & 255u);
      }
    }
    p0 = s[0]; p1 = s[1]; p2 = s[2]; p3 = s[3];
    p4 = s[4]; p5 = s[5]; p6 = s[6]; p7 = s[7];
  }
}

#ifdef LR_WIENER_HBD_ONLY
void wiener_filter_direct_hbd(uint id, int gx, int gy, int StripeStartY, int StripeEndY,
                              int pp_offset, PlaneInfo plane, int dst_offset, int unit_id,
                              int bit_depth, int sample_max, uint tile_h, bool active) {
  const int horizontal_bias = 1 << (bit_depth + FILTER_BITS - 1);
  const int limit = (1 << (bit_depth + 1 + FILTER_BITS - InterRound0)) - 1;
  const int offset = unit_id * 64;
  const uint tx = id & 7u;
  const uint ty = id >> 3;
  const uint x0 = tx << 1;
  if (active) {
    const int4 hfilter = LrWiener.Load4(offset + 0);
    const bool interior = gx >= 4 && (gx + 20) <= plane.width;
    int p0, p1, p2, p3, p4, p5, p6, p7;
    load_wiener_row_src(gx, int(x0), gy + int(ty) - 3, StripeStartY, StripeEndY,
                        pp_offset, plane, true, interior, p0, p1, p2, p3, p4, p5, p6, p7);
    const int s00 = (p3 << 7) + horizontal_bias
                  + hfilter.x * (p0 + p6)
                  + hfilter.y * (p1 + p5)
                  + hfilter.z * (p2 + p4)
                  + hfilter.w * p3;
    const int s10 = (p4 << 7) + horizontal_bias
                  + hfilter.x * (p1 + p7)
                  + hfilter.y * (p2 + p6)
                  + hfilter.z * (p3 + p5)
                  + hfilter.w * p4;
    const uint v00 = uint(clamp(Round2(s00, InterRound0), 0, limit));
    const uint v10 = uint(clamp(Round2(s10, InterRound0), 0, limit));
    work[ty * 8u + tx] = v00 | (v10 << 16);

    if (ty + 8u < tile_h + 6u) {
      int q0, q1, q2, q3, q4, q5, q6, q7;
      load_wiener_row_src(gx, int(x0), gy + int(ty + 8u) - 3, StripeStartY, StripeEndY,
                          pp_offset, plane, true, interior, q0, q1, q2, q3, q4, q5, q6, q7);
      const int s01 = (q3 << 7) + horizontal_bias
                    + hfilter.x * (q0 + q6)
                    + hfilter.y * (q1 + q5)
                    + hfilter.z * (q2 + q4)
                    + hfilter.w * q3;
      const int s11 = (q4 << 7) + horizontal_bias
                    + hfilter.x * (q1 + q7)
                    + hfilter.y * (q2 + q6)
                    + hfilter.z * (q3 + q5)
                    + hfilter.w * q4;
      const uint v01 = uint(clamp(Round2(s01, InterRound0), 0, limit));
      const uint v11 = uint(clamp(Round2(s11, InterRound0), 0, limit));
      work[(ty + 8u) * 8u + tx] = v01 | (v11 << 16);
    }
  }

  GroupMemoryBarrierWithGroupSync();

  if (active && ty < tile_h) {
    const int4 vfilter = LrWiener.Load4(offset + 32);
    const int vbias = 1 << (bit_depth + InterRound1 - 1);
    const uint base = ty * 8u + tx;
    const uint w0 = work[base + 0u];
    const uint w1 = work[base + 8u];
    const uint w2 = work[base + 16u];
    const uint w3 = work[base + 24u];
    const uint w4 = work[base + 32u];
    const uint w5 = work[base + 40u];
    const uint w6 = work[base + 48u];

    const int a0 = int(w0 & 0xffffu), b0 = int(w0 >> 16);
    const int a1 = int(w1 & 0xffffu), b1 = int(w1 >> 16);
    const int a2 = int(w2 & 0xffffu), b2 = int(w2 >> 16);
    const int a3 = int(w3 & 0xffffu), b3 = int(w3 >> 16);
    const int a4 = int(w4 & 0xffffu), b4 = int(w4 >> 16);
    const int a5 = int(w5 & 0xffffu), b5 = int(w5 >> 16);
    const int a6 = int(w6 & 0xffffu), b6 = int(w6 >> 16);

    int sa = (a3 << 7) - vbias
           + vfilter.x * (a0 + a6)
           + vfilter.y * (a1 + a5)
           + vfilter.z * (a2 + a4)
           + vfilter.w * a3;
    int sb = (b3 << 7) - vbias
           + vfilter.x * (b0 + b6)
           + vfilter.y * (b1 + b5)
           + vfilter.z * (b2 + b4)
           + vfilter.w * b3;
    const uint out0 = uint(clamp(Round2(sa, InterRound1), 0, sample_max));
    const uint out1 = uint(clamp(Round2(sb, InterRound1), 0, sample_max));
    dst.Store(dst_offset + (gy + int(ty)) * plane.stride + (gx + int(x0)) * 2, out0 | (out1 << 16));
  }
}
#endif

int2 wiener_filter_direct(uint lx, uint ly, uint id, int gx, int gy, int StripeStartY, int StripeEndY,
                          int pp_offset, PlaneInfo plane, bool hbd, int unit_id, int bit_depth,
                          uint tile_h, bool active) {
  const uint pairs_y = (tile_h + 6u) >> 1;
  const int horizontal_bias = 1 << (bit_depth + FILTER_BITS - 1);
  const int limit = (1 << (bit_depth + 1 + FILTER_BITS - InterRound0)) - 1;
  const int offset = unit_id * 64;
  if (active && id < 8u * pairs_y) {
    const int4 hfilter = LrWiener.Load4(offset + 0);
    const uint ty = id >> 3;
    const uint tx = id & 7u;
    const uint x0 = tx << 1;
    const bool interior = gx >= 4 && (gx + 20) <= plane.width;

    int p0, p1, p2, p3, p4, p5, p6, p7;
    load_wiener_row_src(gx, int(x0), gy + int(ty << 1) - 3, StripeStartY, StripeEndY,
                        pp_offset, plane, hbd, interior, p0, p1, p2, p3, p4, p5, p6, p7);
    const int s00 = (p3 << 7) + horizontal_bias
                  + hfilter.x * (p0 + p6)
                  + hfilter.y * (p1 + p5)
                  + hfilter.z * (p2 + p4)
                  + hfilter.w * p3;
    const int s10 = (p4 << 7) + horizontal_bias
                  + hfilter.x * (p1 + p7)
                  + hfilter.y * (p2 + p6)
                  + hfilter.z * (p3 + p5)
                  + hfilter.w * p4;
    const uint v00 = uint(clamp(Round2(s00, InterRound0), 0, limit));
    const uint v10 = uint(clamp(Round2(s10, InterRound0), 0, limit));

    int q0, q1, q2, q3, q4, q5, q6, q7;
    load_wiener_row_src(gx, int(x0), gy + int(ty << 1) - 2, StripeStartY, StripeEndY,
                        pp_offset, plane, hbd, interior, q0, q1, q2, q3, q4, q5, q6, q7);
    const int s01 = (q3 << 7) + horizontal_bias
                  + hfilter.x * (q0 + q6)
                  + hfilter.y * (q1 + q5)
                  + hfilter.z * (q2 + q4)
                  + hfilter.w * q3;
    const int s11 = (q4 << 7) + horizontal_bias
                  + hfilter.x * (q1 + q7)
                  + hfilter.y * (q2 + q6)
                  + hfilter.z * (q3 + q5)
                  + hfilter.w * q4;
    const uint v01 = uint(clamp(Round2(s01, InterRound0), 0, limit));
    const uint v11 = uint(clamp(Round2(s11, InterRound0), 0, limit));

    const uint dst_base = WIENER_BASE + ty * WG_WIDTH + x0;
    work[dst_base + 0u] = v00 | (v01 << 16);
    work[dst_base + 1u] = v10 | (v11 << 16);
  }

  GroupMemoryBarrierWithGroupSync();

  if (!active) return int2(0, 0);
  const int4 vfilter = LrWiener.Load4(offset + 32);
  const int vbias = 1 << (bit_depth + InterRound1 - 1);
  const bool two_rows = tile_h > WG_HEIGHT;
  const uint yp = two_rows ? ly : (ly >> 1);
  const uint base = WIENER_BASE + yp * WG_WIDTH + lx;
  const uint w0 = work[base + 0u * WG_WIDTH];
  const uint w1 = work[base + 1u * WG_WIDTH];
  const uint w2 = work[base + 2u * WG_WIDTH];
  const uint w3 = work[base + 3u * WG_WIDTH];
  const bool odd_y = !two_rows && ((ly & 1u) != 0u);
  const int r0 = int(odd_y ? (w0 >> 16) : (w0 & 0xffffu));
  const int r1 = int(odd_y ? (w1 & 0xffffu) : (w0 >> 16));
  const int r2 = int(odd_y ? (w1 >> 16) : (w1 & 0xffffu));
  const int r3 = int(odd_y ? (w2 & 0xffffu) : (w1 >> 16));
  const int r4 = int(odd_y ? (w2 >> 16) : (w2 & 0xffffu));
  const int r5 = int(odd_y ? (w3 & 0xffffu) : (w2 >> 16));
  const int r6 = int(odd_y ? (w3 >> 16) : (w3 & 0xffffu));
  int s0 = (r3 << 7) - vbias;
  s0 += vfilter.x * (r0 + r6);
  s0 += vfilter.y * (r1 + r5);
  s0 += vfilter.z * (r2 + r4);
  s0 += vfilter.w * r3;
  int out0 = Round2(s0, InterRound1);
  int out1 = 0;
  if (two_rows) {
    const int r7 = int(w3 >> 16);
    int s1 = (r4 << 7) - vbias;
    s1 += vfilter.x * (r1 + r7);
    s1 += vfilter.y * (r2 + r6);
    s1 += vfilter.z * (r3 + r5);
    s1 += vfilter.w * r4;
    out1 = Round2(s1, InterRound1);
  }
  return int2(out0, out1);
}
#else
int2 wiener_filter_uniform(uint lx, uint ly, uint id, int unit_id, int bit_depth, uint tile_h, bool active) {
  const uint pairs_y = (tile_h + 6u) >> 1;
  const int horizontal_bias = 1 << (bit_depth + FILTER_BITS - 1);
  const int limit = (1 << (bit_depth + 1 + FILTER_BITS - InterRound0)) - 1;
  const int offset = unit_id * 64;
  // Each active thread filters a 2x2 block of horizontal intermediates (56 threads for luma,
  // 40 for chroma, no loop) and packs row-pairs (2*ty, 2*ty+1) into one u32 word (limit <= 32767).
  if (active && id < 8u * pairs_y) {
    const int4 hfilter = LrWiener.Load4(offset + 0);
    const uint ty = id >> 3;
    const uint tx = id & 7u;
    const uint x0 = tx << 1;

    const uint rb0 = (ty << 1) * INPUT_W_PAIRS + tx;
    const uint a0 = work[rb0 + 0u];
    const uint a1 = work[rb0 + 1u];
    const uint a2 = work[rb0 + 2u];
    const uint a3 = work[rb0 + 3u];
    const uint a4 = work[rb0 + 4u];
    const int p0 = int(a0 >> 16);
    const int p1 = int(a1 & 0xffffu);
    const int p2 = int(a1 >> 16);
    const int p3 = int(a2 & 0xffffu);
    const int p4 = int(a2 >> 16);
    const int p5 = int(a3 & 0xffffu);
    const int p6 = int(a3 >> 16);
    const int p7 = int(a4 & 0xffffu);
    const int s00 = (p3 << 7) + horizontal_bias
                  + hfilter.x * (p0 + p6)
                  + hfilter.y * (p1 + p5)
                  + hfilter.z * (p2 + p4)
                  + hfilter.w * p3;
    const int s10 = (p4 << 7) + horizontal_bias
                  + hfilter.x * (p1 + p7)
                  + hfilter.y * (p2 + p6)
                  + hfilter.z * (p3 + p5)
                  + hfilter.w * p4;
    const uint v00 = uint(clamp(Round2(s00, InterRound0), 0, limit));
    const uint v10 = uint(clamp(Round2(s10, InterRound0), 0, limit));

    const uint rb1 = rb0 + INPUT_W_PAIRS;
    const uint b0 = work[rb1 + 0u];
    const uint b1 = work[rb1 + 1u];
    const uint b2 = work[rb1 + 2u];
    const uint b3 = work[rb1 + 3u];
    const uint b4 = work[rb1 + 4u];
    const int q0 = int(b0 >> 16);
    const int q1 = int(b1 & 0xffffu);
    const int q2 = int(b1 >> 16);
    const int q3 = int(b2 & 0xffffu);
    const int q4 = int(b2 >> 16);
    const int q5 = int(b3 & 0xffffu);
    const int q6 = int(b3 >> 16);
    const int q7 = int(b4 & 0xffffu);
    const int s01 = (q3 << 7) + horizontal_bias
                  + hfilter.x * (q0 + q6)
                  + hfilter.y * (q1 + q5)
                  + hfilter.z * (q2 + q4)
                  + hfilter.w * q3;
    const int s11 = (q4 << 7) + horizontal_bias
                  + hfilter.x * (q1 + q7)
                  + hfilter.y * (q2 + q6)
                  + hfilter.z * (q3 + q5)
                  + hfilter.w * q4;
    const uint v01 = uint(clamp(Round2(s01, InterRound0), 0, limit));
    const uint v11 = uint(clamp(Round2(s11, InterRound0), 0, limit));

    const uint dst_base = INPUT_WORDS + ty * WG_WIDTH + x0;
    work[dst_base + 0u] = v00 | (v01 << 16);
    work[dst_base + 1u] = v10 | (v11 << 16);
  }

  GroupMemoryBarrierWithGroupSync();

  if (!active) return int2(0, 0);
  const int4 vfilter = LrWiener.Load4(offset + 32);
  const int vbias = 1 << (bit_depth + InterRound1 - 1);
  const bool two_rows = tile_h > WG_HEIGHT;
  const uint yp = two_rows ? ly : (ly >> 1);
  const uint base = INPUT_WORDS + yp * WG_WIDTH + lx;
  const uint w0 = work[base + 0u * WG_WIDTH];
  const uint w1 = work[base + 1u * WG_WIDTH];
  const uint w2 = work[base + 2u * WG_WIDTH];
  const uint w3 = work[base + 3u * WG_WIDTH];
  const bool odd_y = !two_rows && ((ly & 1u) != 0u);
  const int r0 = int(odd_y ? (w0 >> 16) : (w0 & 0xffffu));
  const int r1 = int(odd_y ? (w1 & 0xffffu) : (w0 >> 16));
  const int r2 = int(odd_y ? (w1 >> 16) : (w1 & 0xffffu));
  const int r3 = int(odd_y ? (w2 & 0xffffu) : (w1 >> 16));
  const int r4 = int(odd_y ? (w2 >> 16) : (w2 & 0xffffu));
  const int r5 = int(odd_y ? (w3 & 0xffffu) : (w2 >> 16));
  const int r6 = int(odd_y ? (w3 >> 16) : (w3 & 0xffffu));
  int s0 = (r3 << 7) - vbias;
  s0 += vfilter.x * (r0 + r6);
  s0 += vfilter.y * (r1 + r5);
  s0 += vfilter.z * (r2 + r4);
  s0 += vfilter.w * r3;
  int out0 = Round2(s0, InterRound1);
  int out1 = 0;
  if (two_rows) {
    const int r7 = int(w3 >> 16);
    int s1 = (r4 << 7) - vbias;
    s1 += vfilter.x * (r1 + r7);
    s1 += vfilter.y * (r2 + r6);
    s1 += vfilter.z * (r3 + r5);
    s1 += vfilter.w * r4;
    out1 = Round2(s1, InterRound1);
  }
  return int2(out0, out1);
}
#endif
#endif

#ifdef LR_SPIRV_SGR
void box_sums5_opt(uint id, uint rows5, uint strength, uint2 shifts, uint2 rounding) {
  // BOX_WIDTH = 18 = 9 pairs of width 2; 9 * 5 = 45 threads for luma (no loop).
  if (id < 9u * rows5) {
    const uint y = id / 9u;
    const uint x = (id - y * 9u) * 2u;
    const uint col = COLUMN5_BASE + u24(y) * COLUMN5_WIDTH + x;
    const uint2 c0 = load_column(col + 0u, MAX_COLUMN5_COUNT);
    const uint2 c1 = load_column(col + 1u, MAX_COLUMN5_COUNT);
    const uint2 c2 = load_column(col + 2u, MAX_COLUMN5_COUNT);
    const uint2 c3 = load_column(col + 3u, MAX_COLUMN5_COUNT);
    const uint2 c4 = load_column(col + 4u, MAX_COLUMN5_COUNT);
    const uint2 c5 = load_column(col + 5u, MAX_COLUMN5_COUNT);
    const uint2 mid = c1 + c2 + c3 + c4;
    const uint dst_idx = BOX5_BASE + u24(y) * BOX_WIDTH + x;
    work[dst_idx + 0u] = pack_box(c0 + mid, 25u, SGR_RECIP_5X5, strength, shifts, rounding);
    work[dst_idx + 1u] = pack_box(mid + c5, 25u, SGR_RECIP_5X5, strength, shifts, rounding);
  }
}

void box_sums3_opt(uint id, uint box_h, uint strength, uint2 shifts, uint2 rounding) {
  // BOX_WIDTH = 18 = 6 triples of width 3; 6 * 10 = 60 threads for luma (no loop).
  // Five consecutive samples per row sit in 3 packed u32 words (9 WLS reads vs 27).
  if (id < 6u * box_h) {
    const uint y = id / 6u;
    const uint x = (id - y * 6u) * 3u;
    const uint pair_base = (x + 2u) >> 1;
    const bool odd = (x & 1u) != 0u;
    uint2 c0 = uint2(0u, 0u);
    uint2 c1 = uint2(0u, 0u);
    uint2 c2 = uint2(0u, 0u);
    uint2 c3 = uint2(0u, 0u);
    uint2 c4 = uint2(0u, 0u);
    [unroll] for (uint dy = 0u; dy < 3u; ++dy) {
      const uint row_base = u24(y + 1u + dy) * INPUT_W_PAIRS + pair_base;
      const uint w0 = work[row_base + 0u];
      const uint w1 = work[row_base + 1u];
      const uint w2 = work[row_base + 2u];
      const uint s0 = odd ? (w0 >> 16) : (w0 & 0xffffu);
      const uint s1 = odd ? (w1 & 0xffffu) : (w0 >> 16);
      const uint s2 = odd ? (w1 >> 16) : (w1 & 0xffffu);
      const uint s3 = odd ? (w2 & 0xffffu) : (w1 >> 16);
      const uint s4 = odd ? (w2 >> 16) : (w2 & 0xffffu);
      c0 += uint2(s0, u24(s0) * u24(s0));
      c1 += uint2(s1, u24(s1) * u24(s1));
      c2 += uint2(s2, u24(s2) * u24(s2));
      c3 += uint2(s3, u24(s3) * u24(s3));
      c4 += uint2(s4, u24(s4) * u24(s4));
    }
    const uint dst_idx = BOX3_BASE + u24(y) * BOX_WIDTH + x;
    work[dst_idx + 0u] = pack_box(c0 + c1 + c2, 9u, SGR_RECIP_3X3, strength, shifts, rounding);
    work[dst_idx + 1u] = pack_box(c1 + c2 + c3, 9u, SGR_RECIP_3X3, strength, shifts, rounding);
    work[dst_idx + 2u] = pack_box(c2 + c3 + c4, 9u, SGR_RECIP_3X3, strength, shifts, rounding);
  }
}

uint4 filter3_row_sums(uint row, uint x) {
  const uint at = BOX3_BASE + u24(row) * BOX_WIDTH + x;
  const uint2 b0 = load_box(at + 0u);
  const uint2 b1 = load_box(at + 1u);
  const uint2 b2 = load_box(at + 2u);
  const uint2 sides = b0 + b2;
  // xy: outer row weights (3, 4, 3); zw: middle row weights (4, 4, 4).
  return uint4(3u * sides + 4u * b1, 4u * (sides + b1));
}

int2 sgr_filter_uniform(uint lx, uint ly, uint id, int4 rType, int bit_depth, uint tile_h, bool active) {
  const int4 params = active ? data.Sgr_Params[rType.w] : int4(0, 0, 0, 0);
  const int sample_shift = bit_depth - 8;
  const uint2 shifts = uint2(sample_shift, 2 * sample_shift);
  const uint2 rounding = (uint2(1, 1) << shifts) >> 1u;

  const bool use5 = active && params.x != 0;
  const bool use3 = active && params.y != 0;
  const bool two_rows = tile_h > WG_HEIGHT;
  const uint y0 = two_rows ? (ly * 2u) : ly;
  const uint box_h = tile_h + 2;
  const int sample0 = active ? input_sample(lx + 4, y0 + 3u) : 0;
  const int sample1 = (active && two_rows) ? input_sample(lx + 4, y0 + 4u) : 0;
  const int u0 = sample0 << SGRPROJ_RST_BITS;
  const int u1 = sample1 << SGRPROJ_RST_BITS;

  if (use5) {
    vertical_sums5(id, (box_h / 2) * COLUMN5_WIDTH);
  }
  GroupMemoryBarrierWithGroupSync();
  if (use5) {
    box_sums5_opt(id, box_h / 2u, params.z, shifts, rounding);
  }
  if (use3) {
    box_sums3_opt(id, box_h, params.w, shifts, rounding);
  }
  GroupMemoryBarrierWithGroupSync();

  if (!active) return int2(0, 0);
  int filtered5_0 = u0;
  int filtered3_0 = u0;
  int filtered5_1 = u1;
  int filtered3_1 = u1;
  [branch] if (use5) {
    if (two_rows) {
      const uint2 row_a = filter5_row(ly, lx);
      const uint2 row_b = filter5_row(ly + 1u, lx);
      const uint2 c0 = row_a + row_b;
      const uint v0 = u24(c0.x) * u24(sample0) + c0.y;
      const uint v1 = u24(row_b.x) * u24(sample1) + row_b.y;
      filtered5_0 = Round2(v0, SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS);
      filtered5_1 = Round2(v1, SGRPROJ_SGR_BITS + 4 - SGRPROJ_RST_BITS);
    } else {
      filtered5_0 = box_filter5(lx, ly, sample0);
    }
  }
  [branch] if (use3) {
    if (two_rows) {
      const uint4 r0 = filter3_row_sums(y0 + 0u, lx);
      const uint4 r1 = filter3_row_sums(y0 + 1u, lx);
      const uint4 r2 = filter3_row_sums(y0 + 2u, lx);
      const uint4 r3 = filter3_row_sums(y0 + 3u, lx);
      const uint2 c0 = r0.xy + r1.zw + r2.xy;
      const uint2 c1 = r1.xy + r2.zw + r3.xy;
      const uint v0 = u24(c0.x) * u24(sample0) + c0.y;
      const uint v1 = u24(c1.x) * u24(sample1) + c1.y;
      filtered3_0 = Round2(v0, SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS);
      filtered3_1 = Round2(v1, SGRPROJ_SGR_BITS + 5 - SGRPROJ_RST_BITS);
    } else {
      filtered3_0 = box_filter3(lx, ly, sample0);
    }
  }
  const int w0 = rType.y;
  const int w1 = rType.z;
  const int w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
  const int v0 = w1 * u0 + w0 * filtered5_0 + w2 * filtered3_0;
  int out0 = Round2(v0, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
  int out1 = 0;
  if (two_rows) {
    const int v1 = w1 * u1 + w0 * filtered5_1 + w2 * filtered3_1;
    out1 = Round2(v1, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
  }
  return int2(out0, out1);
}
#endif

#ifdef LR_SPIRV_MAIN
  // Keep every GroupMemoryBarrierWithGroupSync in uniform control flow for WGSL.
#ifdef LR_WIENER_ONLY
  const bool do_copy = rType.x == RESTORE_NONE;
  const bool do_restore = rType.x == RESTORE_WIENER;
#elif defined(LR_OUTPUT_SP_TEX)
  const bool do_copy = rType.x == RESTORE_NONE;
  const bool do_restore = rType.x != RESTORE_NONE;
#else
  // Under RAV1G_WGSL without LR_OUTPUT_SP_TEX, loop_restoration handles SGR tiles only;
  // loop_restoration_wiener handles Wiener and unfiltered (copy) tiles in a separate
  // barrier-free dispatch so Wiener tiles stay on the 32-register, 1120 B WLS shader.
  const bool do_copy = false;
  const bool do_restore = rType.x == RESTORE_SGRPROJ;
#endif
  if (do_copy) {
#ifdef LR_WIENER_HBD_ONLY
    const uint tx = id & 7u;
    const uint ty = id >> 3;
    if (ty < tile_h) {
      const int at = (gy + int(ty)) * plane.stride + ((gx + int(tx << 1)) << 1);
      dst.Store(dst_offset + at, src.Load(plane.offset + at));
    }
    return;
#else
    if ((lx & 3) == 0) {
      for (uint r = 0; r < tile_h; r += WG_HEIGHT) {
        const int py = gy + ly + (int)r;
        const int row_offset = py * plane.stride;
        if (hbd) {
          int at = row_offset + ((gx + lx) << 1);
          uint2 v = src.Load2(plane.offset + at);
#ifdef LR_OUTPUT_SP_TEX
          if (write_fb) dst.Store2(dst_offset + at, v);
          if (out_luma) sp_store_luma(gx + lx, py, unpack_src4(v, 0u, true), plane.width, plane.height, 1, int2(0, 0));
#else
          dst.Store2(dst_offset + at, v);
#endif
        } else {
          int at = row_offset + gx + lx;
          uint v = src.Load(plane.offset + at);
#ifdef LR_OUTPUT_SP_TEX
          if (write_fb) dst.Store(dst_offset + at, v);
          if (out_luma) sp_store_luma(gx + lx, py, unpack_src4(uint2(0u, 0u), v, false), plane.width, plane.height, 0, int2(0, 0));
#else
          dst.Store(dst_offset + at, v);
#endif
        }
      }
    }
#endif
  }

  const int stripe_id = uint((gy << subsampling) + 8) / STRIPE_SIZE;
  const int StripeStartY = ((stripe_id * STRIPE_SIZE) - 8) >> subsampling;
  const int StripeEndY = StripeStartY + (STRIPE_SIZE >> subsampling) - 1;
  const int pp_offset = pl[plane_id].pp_offset;
  const int bit_depth = pl[plane_id].bit_depth;
  const int sample_max = (1 << bit_depth) - 1;

#ifdef WIENER_WGSL_DIRECT
#ifdef LR_WIENER_HBD_ONLY
  wiener_filter_direct_hbd(id, gx, gy, StripeStartY, StripeEndY,
                           pp_offset, plane, dst_offset, unitId, bit_depth, sample_max, tile_h, do_restore);
  return;
#endif
  const bool do_write = do_restore;
  const int2 filtered = wiener_filter_direct(lx, ly, id, gx, gy, StripeStartY, StripeEndY,
                                             pp_offset, plane, hbd, unitId, bit_depth, tile_h, do_restore);
#else
  if (do_restore) {
    const uint total_quads = INPUT_W_QUADS * (tile_h + 6);
    for (uint q = id; q < total_quads; q += WG_THREADS) {
      const uint qy = q / INPUT_W_QUADS;
      const uint qx = q - qy * INPUT_W_QUADS;
      const int nc_x = (int)(qx << 2) + gx - 4;
      const int c_x = clamp(nc_x, 0, plane.width - 1) & ~3;
      const int last_sample = nc_x < 0 ? 0 : plane.width - c_x - 1;
      const int first_sample = nc_x - c_x >= 4 ? last_sample : 0;
      const uint at = qy * INPUT_W_PAIRS + (qx << 1);
      int c_y = clamp((int)qy + gy - 3, StripeStartY - 2, StripeEndY + 2);
      c_y = clamp(c_y, 0, plane.height - 1);
      int offset = (c_y < StripeStartY || c_y > StripeEndY) ? pp_offset : plane.offset;
      offset += c_y * plane.stride;

      if (hbd) {
        int shift_max = last_sample * 16;
        int shift_min = first_sample * 16;
        uint2 input_char = src.Load2(offset + (c_x << 1));
        uint4 shift = uint4(clamp(0, shift_min, shift_max), clamp(16, shift_min, shift_max),
                            clamp(32, shift_min, shift_max), clamp(48, shift_min, shift_max));
        uint s0 = (shift.x > 16 ? (input_char.y >> (shift.x - 32)) : (input_char.x >> shift.x)) & 0xffffu;
        uint s1 = (shift.y > 16 ? (input_char.y >> (shift.y - 32)) : (input_char.x >> shift.y)) & 0xffffu;
        uint s2 = (shift.z > 16 ? (input_char.y >> (shift.z - 32)) : (input_char.x >> shift.z)) & 0xffffu;
        uint s3 = (shift.w > 16 ? (input_char.y >> (shift.w - 32)) : (input_char.x >> shift.w)) & 0xffffu;
        work[at + 0] = s0 | (s1 << 16);
        work[at + 1] = s2 | (s3 << 16);
      } else {
        int shift_max = last_sample * 8;
        int shift_min = first_sample * 8;
        uint input_char = src.Load(offset + c_x);
        uint s0 = (input_char >> clamp(0, shift_min, shift_max)) & 255u;
        uint s1 = (input_char >> clamp(8, shift_min, shift_max)) & 255u;
        uint s2 = (input_char >> clamp(16, shift_min, shift_max)) & 255u;
        uint s3 = (input_char >> clamp(24, shift_min, shift_max)) & 255u;
        work[at + 0] = s0 | (s1 << 16);
        work[at + 1] = s2 | (s3 << 16);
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
  const int2 filtered = wiener_filter_uniform(lx, ly, id, unitId, bit_depth, tile_h, do_restore);
#elif defined(LR_OUTPUT_SP_TEX)
  const bool do_wiener = do_restore && rType.x == RESTORE_WIENER;
  const bool do_sgr = do_restore && rType.x == RESTORE_SGRPROJ;
  const bool do_write = do_wiener || do_sgr;
  const int2 fw = wiener_filter_uniform(lx, ly, id, unitId, bit_depth, tile_h, do_wiener);
  const int2 fs = sgr_filter_uniform(lx, ly, id, rType, bit_depth, tile_h, do_sgr);
  const int2 filtered = do_wiener ? fw : fs;
#else
  const bool do_write = do_restore;
  const int2 filtered = sgr_filter_uniform(lx, ly, id, rType, bit_depth, tile_h, do_restore);
#endif
#endif
  const int val0 = clamp(filtered.x, 0, sample_max);
  const int val1 = clamp(filtered.y, 0, sample_max);

#ifdef LR_OUTPUT_SP_TEX
  if (do_write && out_luma) {
    const int px = gx + lx;
    const bool rep_x = ((plane.width & 1) != 0) && (px == plane.width - 1);
    if (px < plane.width) {
      const int py0 = gy + (tile_h > WG_HEIGHT ? (int)(ly * 2u) : (int)ly);
      if (py0 < plane.height) {
        const uint s = (uint)val0 << (hbd ? 6u : 0u);
        sp_luma[int2(px, py0)] = s;
        const bool rep_y = ((plane.height & 1) != 0) && (py0 == plane.height - 1);
        if (rep_x) sp_luma[int2(px + 1, py0)] = s;
        if (rep_y) sp_luma[int2(px, py0 + 1)] = s;
        if (rep_x && rep_y) sp_luma[int2(px + 1, py0 + 1)] = s;
      }
      if (tile_h > WG_HEIGHT) {
        const int py1 = py0 + 1;
        if (py1 < plane.height) {
          const uint s = (uint)val1 << (hbd ? 6u : 0u);
          sp_luma[int2(px, py1)] = s;
          const bool rep_y = ((plane.height & 1) != 0) && (py1 == plane.height - 1);
          if (rep_x) sp_luma[int2(px + 1, py1)] = s;
          if (rep_y) sp_luma[int2(px, py1 + 1)] = s;
          if (rep_x && rep_y) sp_luma[int2(px + 1, py1 + 1)] = s;
        }
      }
    }
  }
  const bool do_fb_store = do_write && write_fb;
#else
  const bool do_fb_store = do_write;
#endif

  if (do_fb_store) {
    if (tile_h > WG_HEIGHT) {
      work[(ly * 2u) * WG_WIDTH + lx] = (uint)val0;
      work[(ly * 2u + 1u) * WG_WIDTH + lx] = (uint)val1;
    } else {
      work[ly * WG_WIDTH + lx] = (uint)val0;
    }
  }
  GroupMemoryBarrierWithGroupSync();

  if (do_fb_store && lx < WG_WIDTH / 4) {
    for (uint r = 0; r < tile_h; r += WG_HEIGHT) {
      const uint base = (ly + r) * WG_WIDTH + lx * 4;
      const int py = gy + ly + (int)r;
      if (hbd) {
        dst.Store2(dst_offset + py * plane.stride + (gx + lx * 4) * 2,
                   uint2((work[base + 0] << 0) | (work[base + 1] << 16),
                         (work[base + 2] << 0) | (work[base + 3] << 16)));
      } else {
        dst.Store(dst_offset + py * plane.stride + gx + lx * 4,
                  (work[base + 0] << 0) | (work[base + 1] << 8) | (work[base + 2] << 16) | (work[base + 3] << 24));
      }
    }
  }
#endif
