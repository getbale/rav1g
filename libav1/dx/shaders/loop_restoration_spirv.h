// Uniform-control-flow loop restoration helpers and main body for __spirv__ / WGSL
// (included from loop_restoration.hlsl).

#ifdef LR_SPIRV_WIENER
int2 wiener_filter_uniform(uint lx, uint ly, int unit_id, int bit_depth, uint tile_h, bool active) {
  const uint input_h = tile_h + 6;
  const int horizontal_bias = 1 << (bit_depth + 6 - InterRound0 + InterRound0);
  const int limit = (1 << (bit_depth + 1 + 7 - InterRound0)) - 1;
  const int offset = unit_id * 64;
  if (active) {
    const int4 hfilter = LrWiener.Load4(offset + 0);

    for (uint r = ly; r < input_h; r += WG_HEIGHT) {
      const int center = input_sample(lx + 4, r);
      int s = (center << 7) + horizontal_bias;
      s += hfilter.x * (input_sample(lx + 1, r) + input_sample(lx + 7, r));
      s += hfilter.y * (input_sample(lx + 2, r) + input_sample(lx + 6, r));
      s += hfilter.z * (input_sample(lx + 3, r) + input_sample(lx + 5, r));
      s += hfilter.w * center;
      work[wiener_index(lx, r)] = clamp(Round2(s, InterRound0), 0, limit);
    }
  }

  GroupMemoryBarrierWithGroupSync();

  if (!active) return int2(0, 0);
  const int4 vfilter = LrWiener.Load4(offset + 32);
  const int vbias = 1 << (bit_depth + InterRound1 - 1);
  const int r0 = wiener_sample(lx, ly + 0);
  const int r1 = wiener_sample(lx, ly + 1);
  const int r2 = wiener_sample(lx, ly + 2);
  const int r3 = wiener_sample(lx, ly + 3);
  const int r4 = wiener_sample(lx, ly + 4);
  const int r5 = wiener_sample(lx, ly + 5);
  const int r6 = wiener_sample(lx, ly + 6);
  int s0 = (r3 << 7) - vbias;
  s0 += vfilter.x * (r0 + r6);
  s0 += vfilter.y * (r1 + r5);
  s0 += vfilter.z * (r2 + r4);
  s0 += vfilter.w * r3;
  int out0 = Round2(s0, InterRound1);
  int out1 = 0;
  if (tile_h > WG_HEIGHT) {
    const int r7 = wiener_sample(lx, ly + 7);
    const int r8 = wiener_sample(lx, ly + 8);
    const int r9 = wiener_sample(lx, ly + 9);
    const int r10 = wiener_sample(lx, ly + 10);
    int s1 = (r7 << 7) - vbias;
    s1 += vfilter.x * (r4 + r10);
    s1 += vfilter.y * (r5 + r9);
    s1 += vfilter.z * (r6 + r8);
    s1 += vfilter.w * r7;
    out1 = Round2(s1, InterRound1);
  }
  return int2(out0, out1);
}
#endif

#ifdef LR_SPIRV_SGR
int2 sgr_filter_uniform(uint lx, uint ly, uint id, int4 rType, int bit_depth, uint tile_h, bool active) {
  const int4 params = active ? data.Sgr_Params[rType.w] : int4(0, 0, 0, 0);
  const int sample_shift = bit_depth - 8;
  const uint2 shifts = uint2(sample_shift, 2 * sample_shift);
  const uint2 rounding = (uint2(1, 1) << shifts) >> 1u;

  const bool use5 = active && params.x != 0;
  const bool use3 = active && params.y != 0;
  const uint box_h = tile_h + 2;
  const int sample0 = active ? input_sample(lx + 4, ly + 3) : 0;
  const int sample1 = (active && tile_h > WG_HEIGHT) ? input_sample(lx + 4, ly + WG_HEIGHT + 3) : 0;
  const int u0 = sample0 << SGRPROJ_RST_BITS;
  const int u1 = sample1 << SGRPROJ_RST_BITS;

  if (use5) {
    vertical_sums5(id, (box_h / 2) * COLUMN5_WIDTH);
  }
  GroupMemoryBarrierWithGroupSync();
  if (use5) {
    box_sums5(id, (box_h / 2) * BOX_WIDTH, params.z, shifts, rounding);
  }
  if (use3) {
    box_sums3(id, box_h * BOX_WIDTH, params.w, shifts, rounding);
  }
  GroupMemoryBarrierWithGroupSync();

  if (!active) return int2(0, 0);
  int filtered5_0 = u0;
  int filtered3_0 = u0;
  int filtered5_1 = u1;
  int filtered3_1 = u1;
  [branch] if (use5) {
    filtered5_0 = box_filter5(lx, ly, sample0);
    if (tile_h > WG_HEIGHT) filtered5_1 = box_filter5(lx, ly + WG_HEIGHT, sample1);
  }
  [branch] if (use3) {
    filtered3_0 = box_filter3(lx, ly, sample0);
    if (tile_h > WG_HEIGHT) filtered3_1 = box_filter3(lx, ly + WG_HEIGHT, sample1);
  }
  const int w0 = rType.y;
  const int w1 = rType.z;
  const int w2 = (1 << SGRPROJ_PRJ_BITS) - w0 - w1;
  const int v0 = w1 * u0 + w0 * filtered5_0 + w2 * filtered3_0;
  int out0 = Round2(v0, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
  int out1 = 0;
  if (tile_h > WG_HEIGHT) {
    const int v1 = w1 * u1 + w0 * filtered5_1 + w2 * filtered3_1;
    out1 = Round2(v1, SGRPROJ_RST_BITS + SGRPROJ_PRJ_BITS);
  }
  return int2(out0, out1);
}
#endif

#ifdef LR_SPIRV_MAIN
  // Keep every GroupMemoryBarrierWithGroupSync in uniform control flow for WGSL.
  const bool do_restore = rType.x != RESTORE_NONE;
  if (!do_restore) {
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
  }

  const int stripe_id = uint((gy << subsampling) + 8) / STRIPE_SIZE;
  const int StripeStartY = ((stripe_id * STRIPE_SIZE) - 8) >> subsampling;
  const int StripeEndY = StripeStartY + (STRIPE_SIZE >> subsampling) - 1;
  const int pp_offset = pl[plane_id].pp_offset;
  const int bit_depth = pl[plane_id].bit_depth;
  const int sample_max = (1 << bit_depth) - 1;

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
  const int2 filtered = wiener_filter_uniform(lx, ly, unitId, bit_depth, tile_h, do_restore);
#else
  const bool do_wiener = do_restore && rType.x == RESTORE_WIENER;
  const bool do_sgr = do_restore && rType.x == RESTORE_SGRPROJ;
  const bool do_write = do_wiener || do_sgr;
  const int2 fw = wiener_filter_uniform(lx, ly, unitId, bit_depth, tile_h, do_wiener);
  const int2 fs = sgr_filter_uniform(lx, ly, id, rType, bit_depth, tile_h, do_sgr);
  const int2 filtered = do_wiener ? fw : fs;
#endif
  const int val0 = clamp(filtered.x, 0, sample_max);
  const int val1 = clamp(filtered.y, 0, sample_max);

#ifdef LR_OUTPUT_SP_TEX
  if (do_write && out_luma) {
    const int px = gx + lx;
    const bool rep_x = ((plane.width & 1) != 0) && (px == plane.width - 1);
    if (px < plane.width) {
      const int py0 = gy + ly;
      if (py0 < plane.height) {
        const uint s = (uint)val0 << (hbd ? 6u : 0u);
        sp_luma[int2(px, py0)] = s;
        const bool rep_y = ((plane.height & 1) != 0) && (py0 == plane.height - 1);
        if (rep_x) sp_luma[int2(px + 1, py0)] = s;
        if (rep_y) sp_luma[int2(px, py0 + 1)] = s;
        if (rep_x && rep_y) sp_luma[int2(px + 1, py0 + 1)] = s;
      }
      if (tile_h > WG_HEIGHT) {
        const int py1 = gy + ly + WG_HEIGHT;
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
    work[ly * WG_WIDTH + lx] = (uint)val0;
    if (tile_h > WG_HEIGHT) {
      work[(ly + WG_HEIGHT) * WG_WIDTH + lx] = (uint)val1;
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
