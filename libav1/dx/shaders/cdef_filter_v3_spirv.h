// Uniform-control-flow CDEF body for __spirv__ / WGSL (included from cdef_filter_v3.hlsl).
  // Keep every GroupMemoryBarrierWithGroupSync in uniform control flow for WGSL.
  const bool do_cdef = (strength_y | strength_uv) != 0u && active_mask != 0u;
  if (!do_cdef) {
    const int x = gx + 4 * lx;
    const int y = gy + 8 * ly;
    const int uvx = (gx >> 1) + 4 * bx;
    const int uvy = (gy >> 1) + 4 * ly;
    const bool in_extent = x < extent_x;
#ifdef CDEF_OUTPUT_SP_TEX
    if (in_extent && (write_fb_y || out_luma)) {
      [loop] for (int r = 0; r < 8; r++) {
        const uint2 v = load_unit(data.pl.x, data.pl.y, w4_y, h_y, x >> 2, y + r);
        if (write_fb_y) store_unit(data.dst_offset_y, data.pl.x, x, y + r, v);
        if (out_luma) sp_store_luma(x, y + r, unpack4(v), crop_w, crop_h, data.hbd, int2(0, 0));
      }
    }
    copy_chroma_sp(uvx, uvy, side, w4_uv, h_uv, cwidth, cheight, in_extent, write_fb_uv, out_chroma, is_monochrome);
#else
    if (in_extent) {
      const int uv_src = side ? data.uv_offset_v : data.uv_offset_u;
      const int uv_dst = side ? data.dst_offset_v : data.dst_offset_u;
      copy_rows(data.pl.y, data.dst_offset_y, data.pl.x, w4_y, h_y, x, y, 8);
      copy_rows(uv_src, uv_dst, data.uv_stride, w4_uv, h_uv, uvx, uvy, 4);
    }
#endif
  }

  const int coeff_shift = data.bit_depth - 8;
  const int t_y = strength_y >> 2;
  const int t_uv = strength_uv >> 2;
  const bool need_dir = do_cdef && ((t_y | t_uv) != 0);

  int r;
  if (do_cdef) {
    [loop] for (r = 2 + ly; r < 34; r += 4) {
      load_luma_row(r, lx, gx, gy, w4_y, h_y);
    }
    if (!need_dir) {
      const int halo_r = ly < 2 ? ly : 32 + ly;
      load_luma_row(halo_r, lx, gx, gy, w4_y, h_y);
    }
  }
  GroupMemoryBarrierWithGroupSync();

  const int block_id = ly * 8 + bx;
  const bool in_extent = (gx + 4 * lx) < extent_x;
  const bool skip = ((active_mask >> (uint)block_id) & 1u) == 0u;
  const int luma_s0 = (2 + ly * 8) * LUMA_STRIDE + 2 + bx * 8;

  int2 dir_var = {0, 0};
  const bool search = need_dir && in_extent && !skip;
  int4 local = {0, 0, 0, 0};
  if (search) {
    local = direction_costs(luma_s0 >> 1, coeff_shift, side);
    if (side == 0) {
      const int cs = cost_slot(block_id);
      lds[cs + 0] = (uint)local.x;
      lds[cs + 1] = (uint)local.y;
      lds[cs + 2] = (uint)local.z;
      lds[cs + 3] = (uint)local.w;
    }
  }
  GroupMemoryBarrierWithGroupSync();

  if (search && side == 1) {
    const int cs = cost_slot(block_id);
    const int4 other = {(int)lds[cs + 0], (int)lds[cs + 1], (int)lds[cs + 2], (int)lds[cs + 3]};
    dir_var = choose_direction(other, local);
    lds[DIR_VAR_BASE + block_id] = (uint)dir_var.x | ((uint)dir_var.y << 4);
  }
  GroupMemoryBarrierWithGroupSync();

  if (need_dir) {
    const int halo_r = ly < 2 ? ly : 32 + ly;
    load_luma_row(halo_r, lx, gx, gy, w4_y, h_y);
  }
  GroupMemoryBarrierWithGroupSync();

  if (search && side == 0) {
    const uint packed = lds[DIR_VAR_BASE + block_id];
    dir_var.x = (int)(packed & 15u);
    dir_var.y = (int)(packed >> 4);
  }

  const int x = gx + 4 * lx;
  const int y = gy + 8 * ly;
  const int s_y = strength_y & 3;
  const int damping = data.pri_damping + coeff_shift;
  if (do_cdef && in_extent) {
    const int pri_y = skip ? 0 : adjust_strength(t_y << coeff_shift, dir_var.y);
    const int sec_y = skip ? 0 : (s_y + (s_y == 3)) << coeff_shift;
    const int s0 = luma_s0 + 4 * side;
    if ((pri_y | sec_y) == 0) {
      [loop] for (r = 0; r < 8; r++) {
        const int w = (s0 + r * LUMA_STRIDE) >> 1;
        const uint2 res = uint2(lds[w], lds[w + 1]);
#ifdef CDEF_OUTPUT_SP_TEX
        if (write_fb_y) store_unit(data.dst_offset_y, data.pl.x, x, y + r, res);
        if (out_luma) sp_store_luma(x, y + r, unpack4(res), crop_w, crop_h, data.hbd, int2(0, 0));
#else
        store_unit(data.dst_offset_y, data.pl.x, x, y + r, res);
#endif
      }
    } else {
      const BlockFilter f = block_filter(pri_y, sec_y, t_y ? dir_var.x : 0, damping, coeff_shift, LUMA_STRIDE);
      [loop] for (r = 0; r < 8; r++) {
        const uint2 res = filter_unit(s0 + r * LUMA_STRIDE, f);
#ifdef CDEF_OUTPUT_SP_TEX
        if (write_fb_y) store_unit(data.dst_offset_y, data.pl.x, x, y + r, res);
        if (out_luma) sp_store_luma(x, y + r, unpack4(res), crop_w, crop_h, data.hbd, int2(0, 0));
#else
        store_unit(data.dst_offset_y, data.pl.x, x, y + r, res);
#endif
      }
    }
  }

  const int guvx = gx >> 1;
  const int guvy = gy >> 1;
  const int uvx = guvx + 4 * bx;
  const int uvy = guvy + 4 * ly;
  const int uv_src = side ? data.uv_offset_v : data.uv_offset_u;
  const int uv_dst = side ? data.dst_offset_v : data.dst_offset_u;

#ifdef CDEF_OUTPUT_SP_TEX
  const bool do_uv = do_cdef && !(strength_uv == 0u || (is_monochrome && !write_fb_uv));
  if (do_cdef && !do_uv) {
    copy_chroma_sp(uvx, uvy, side, w4_uv, h_uv, cwidth, cheight, in_extent, write_fb_uv, out_chroma, is_monochrome);
  }
#else
  const bool do_uv = do_cdef && strength_uv != 0u;
  if (do_cdef && !do_uv && in_extent) {
    copy_rows(uv_src, uv_dst, data.uv_stride, w4_uv, h_uv, uvx, uvy, 4);
  }
#endif

  GroupMemoryBarrierWithGroupSync();

  const int chroma_base = side * CHROMA_WORDS;
  if (do_uv) {
    [loop] for (r = ly; r < CHROMA_ROWS; r += 4) {
      const int row_base = chroma_base + r * CHROMA_W_STRIDE;
      const int src_y = guvy - 2 + r;
      const uint2 v = load_unit(data.uv_stride, uv_src, w4_uv, h_uv, (guvx >> 2) + bx, src_y);
      lds[row_base + 1 + bx * 2] = v.x;
      lds[row_base + 2 + bx * 2] = v.y;
      if (bx == 0) {
        const uint2 left = load_unit(data.uv_stride, uv_src, w4_uv, h_uv, (guvx >> 2) - 1, src_y);
        lds[row_base] = left.y;
      } else if (bx == 1) {
        const uint2 right = load_unit(data.uv_stride, uv_src, w4_uv, h_uv, (guvx >> 2) + 8, src_y);
        lds[row_base + CHROMA_W_STRIDE - 1] = right.x;
      }
    }
  }
  GroupMemoryBarrierWithGroupSync();

  const int s_uv = strength_uv & 3;
  const int pri_uv = skip ? 0 : t_uv << coeff_shift;
  const int sec_uv = skip ? 0 : (s_uv + (s_uv == 3)) << coeff_shift;
  const int chroma_s0 = chroma_base * 2 + (2 + ly * 4) * CHROMA_STRIDE + 2 + bx * 4;

#ifdef CDEF_OUTPUT_SP_TEX
  const bool exch_uv = do_uv && out_chroma && !is_monochrome;
  if (do_uv && in_extent) {
    if ((pri_uv | sec_uv) == 0) {
      [loop] for (r = 0; r < 4; r++) {
        const int w = (chroma_s0 + r * CHROMA_STRIDE) >> 1;
        const uint2 res = uint2(lds[w], lds[w + 1]);
        if (write_fb_uv) store_unit(uv_dst, data.uv_stride, uvx, uvy + r, res);
        if (exch_uv) {
          lds[CHROMA_EXCH_BASE + tid * 8 + r * 2] = res.x;
          lds[CHROMA_EXCH_BASE + tid * 8 + r * 2 + 1] = res.y;
        }
      }
    } else {
      const BlockFilter f = block_filter(pri_uv, sec_uv, t_uv ? dir_var.x : 0, damping - 1, coeff_shift, CHROMA_STRIDE);
      [loop] for (r = 0; r < 4; r++) {
        const uint2 res = filter_unit(chroma_s0 + r * CHROMA_STRIDE, f);
        if (write_fb_uv) store_unit(uv_dst, data.uv_stride, uvx, uvy + r, res);
        if (exch_uv) {
          lds[CHROMA_EXCH_BASE + tid * 8 + r * 2] = res.x;
          lds[CHROMA_EXCH_BASE + tid * 8 + r * 2 + 1] = res.y;
        }
      }
    }
  }
  GroupMemoryBarrierWithGroupSync();
  if (exch_uv && in_extent) {
    const uint u_base = CHROMA_EXCH_BASE + (tid & ~1u) * 8u;
    const uint v_base = u_base + 8u;
    const int r0 = side * 2;
    [loop] for (int k = 0; k < 2; k++) {
      const uint rr = (uint)(r0 + k) * 2u;
      const uint2 u_pack = uint2(lds[u_base + rr], lds[u_base + rr + 1u]);
      const uint2 v_pack = uint2(lds[v_base + rr], lds[v_base + rr + 1u]);
      sp_store_chroma(uvx, uvy + r0 + k, unpack4(u_pack), unpack4(v_pack), cwidth, cheight, data.hbd, int2(0, 0));
    }
  } else if (do_uv && out_chroma && is_monochrome) {
    const int neutral = data.hbd ? 512 : 128;
    const int4 neu4 = int4(neutral, neutral, neutral, neutral);
    const int r0 = side * 2;
    [loop] for (int k = 0; k < 2; k++) {
      sp_store_chroma(uvx, uvy + r0 + k, neu4, neu4, cwidth, cheight, data.hbd, int2(0, 0));
    }
  }
#else
  if (do_uv && in_extent) {
    if ((pri_uv | sec_uv) == 0) {
      [loop] for (r = 0; r < 4; r++) {
        const int w = (chroma_s0 + r * CHROMA_STRIDE) >> 1;
        store_unit(uv_dst, data.uv_stride, uvx, uvy + r, uint2(lds[w], lds[w + 1]));
      }
    } else {
      const BlockFilter f = block_filter(pri_uv, sec_uv, t_uv ? dir_var.x : 0, damping - 1, coeff_shift, CHROMA_STRIDE);
      [loop] for (r = 0; r < 4; r++) {
        store_unit(uv_dst, data.uv_stride, uvx, uvy + r, filter_unit(chroma_s0 + r * CHROMA_STRIDE, f));
      }
    }
  }
#endif
