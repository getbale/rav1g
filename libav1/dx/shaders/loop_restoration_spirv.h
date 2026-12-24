// Uniform-control-flow loop restoration helpers and main body for __spirv__ / WGSL
// (included from loop_restoration.hlsl).

#ifdef LR_SPIRV_WIENER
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

#ifdef LR_SPIRV_SGR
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

#ifdef LR_SPIRV_MAIN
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
