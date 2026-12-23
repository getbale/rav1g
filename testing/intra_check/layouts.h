/*
 * The frames intra_check.cpp runs the shader on: their sizes, tiles and samples, a partition of each tile into blocks as
 * AV1 has them, and what the decoder's host and gen_pred_blocks.hlsl make of the intra ones.
 */
#ifndef INTRA_CHECK_LAYOUTS_H_
#define INTRA_CHECK_LAYOUTS_H_

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>
#include <vector>

#include "shader_api.h"
#include "spec_intra.h"
#include "tables.gen.h"

struct Rng {
  uint64_t state;
  uint32_t u32() {
    state += 0x9e3779b97f4a7c15ull;
    uint64_t z = state;
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
    z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
    return (uint32_t)((z ^ (z >> 31)) >> 16);
  }
  int below(int n) { return (int)(u32() % (uint32_t)n); }
  int chance(int percent) { return below(100) < percent; }
};

enum {
  DC_PRED,
  V_PRED,
  H_PRED,
  D45_PRED,
  D135_PRED,
  D113_PRED,
  D157_PRED,
  D203_PRED,
  D67_PRED,
  SMOOTH_PRED,
  SMOOTH_V_PRED,
  SMOOTH_H_PRED,
  PAETH_PRED,
  UV_CFL_PRED,
};

enum { FilterBucket = 9 };

struct Block {
  uint32_t place, flags, flags_v, info;  // what intra_record() takes of it; flags_v: of the V block of a chroma one
  int is_uv;
  int bucket;  // 8 - log2(width / 4) - log2(height / 4), or FilterBucket
  int step;    // of the wavefront (Generator::step_of)
  spec::Block text[2] = {};  // the same for the specification's processes: Y, or U and V
};

struct Tile {
  int c0, c1, r0, r1;  // in 4x4 units
};

struct Coverage {
  long frames, multi_tile, blocks, luma_mode[16], chroma_mode[16], sizes[FilterBucket + 1];
  long inter_intra, top_right, bottom_left, upsample, edge_filter, residual, clipped;
  // Transform blocks of a directional mode between 90 and 180 degrees whose row above is only partly in the frame (it
  // crosses maxX of 7.11.2), filtered with strength 3: where an edge filter that takes more samples of the row above than
  // numPx (7.11.2.4) gives other samples.
  long partial_above;
  long steps, dispatches, groups, kinds[7];
};

// The sizes of everything that depends on the frame size only.
struct Geometry {
  int hbd;
  int mi_cols, mi_rows;    // frame size in 4x4 units, even
  int pad_cols, pad_rows;  // padded to 128 pixels
  int sb_log;              // log2 of the superblock size in 4x4 units: 4 or 5
  std::vector<Tile> tiles;
  int stride[3], offset[3], height[3];
  int res_stride[3], res_offset[3];
  size_t pool_size, res_size;
};

struct Frame {
  IntraConsts consts;
  std::vector<uint8_t> pixels;  // the frame buffer before intra prediction
  std::vector<uint8_t> residuals;
  std::vector<uint8_t> wedge;
  std::vector<Block> blocks;  // in decode order
  int edge_filter;
};

enum { kWedgeEntries = 64 };

class Generator {
 public:
  // edge_layout: the layout of the right frame edge (make_geometry): a block that crosses maxX is not split where the
  // partition allows it whole, and is intra with a directional mode between 90 and 180 degrees, so that its transform
  // blocks have a row above only partly in the frame (7.11.2.4).
  Generator(const Geometry &geo, bool edge_layout, Rng *rng, Coverage *cov, Frame *frame)
      : geo_(geo), edge_layout_(edge_layout), rng_(*rng), cov_(cov), frame_(frame) {
    for (int k = 0; k < 2; ++k) {
      stride_[k] = (geo.pad_cols >> k) + 2;
      steps_[k].assign((size_t)stride_[k] * ((geo.pad_rows >> k) + 2), -1);
    }
    done_y_.assign((size_t)geo.pad_cols * geo.pad_rows, 0);
    done_uv_.assign((size_t)(geo.pad_cols >> 1) * (geo.pad_rows >> 1), 0);
  }

  void run(int p_intra, int p_inter_intra, int p_split) {
    p_intra_ = p_intra;
    p_inter_intra_ = p_inter_intra;
    p_split_ = p_split;
    for (const Tile &tile : geo_.tiles) {
      tile_ = tile;
      const int sb = 1 << geo_.sb_log;
      for (int row = tile_.r0; row < tile_.r1; row += sb) {
        for (int col = tile_.c0; col < tile_.c1; col += sb) partition(row, col, geo_.sb_log);
      }
    }
  }

 private:
  const Geometry &geo_;
  const bool edge_layout_;
  Rng &rng_;
  Coverage *cov_;
  Frame *frame_;
  int p_intra_ = 100, p_inter_intra_ = 0, p_split_ = 50;

  bool crosses_right_edge(int mi_col, int bw) const { return edge_layout_ && mi_col + bw > geo_.mi_cols; }
  int zone2_mode() { static const int modes[3] = { D135_PRED, D113_PRED, D157_PRED }; return modes[rng_.below(3)]; }
  Tile tile_ = {};
  int stride_[2];              // of steps_
  std::vector<int> steps_[2];  // the grids of the wavefront, of luma and of chroma
  std::vector<uint8_t> done_y_, done_uv_;  // cells decoded so far

  int done(int is_uv, int col, int row) const {
    return is_uv ? done_uv_[(size_t)col + (size_t)row * (geo_.pad_cols >> 1)]
                 : done_y_[(size_t)col + (size_t)row * geo_.pad_cols];
  }
  void mark(int is_uv, int col, int row, int w, int h) {
    const int cols = geo_.pad_cols >> is_uv;
    const int rows = geo_.pad_rows >> is_uv;
    std::vector<uint8_t> &map = is_uv ? done_uv_ : done_y_;
    for (int y = row; y < std::min(row + h, rows); ++y) {
      for (int x = col; x < std::min(col + w, cols); ++x) map[(size_t)x + (size_t)y * cols] = 1;
    }
  }

  // The step of a transform block in the wavefront of the decoder (crates/rav1g/src/host/blocks.rs): the first one behind
  // all blocks with samples that its prediction uses (AV1 7.11.2). A shader that reads any others has a race.
  int step_of(int is_uv, int col, int row, int w, int h, uint32_t flags, int above_count, int left_count) {
    const int stride = stride_[is_uv];
    int *blk = steps_[is_uv].data() + col + row * stride;
    int step = -1;
    // An edge that is not there is the first sample of the other one.
    const auto above = [&](int units) {
      if (!above_count && left_count) step = std::max(step, blk[stride]);
      for (int it = 1; it <= std::min(units, above_count); ++it) step = std::max(step, blk[it]);
    };
    const auto left = [&](int units) {
      if (!left_count && above_count) step = std::max(step, blk[1]);
      for (int it = 1; it <= std::min(units, left_count); ++it) step = std::max(step, blk[it * stride]);
    };
    const auto corner = [&] {
      if (above_count || left_count) step = std::max(step, blk[!left_count ? 1 : !above_count ? stride : 0]);
    };
    const int mode = (flags >> 6) & 15;
    if (mode < 8) {
      static const int nominal[8] = { 90, 180, 45, 135, 113, 157, 203, 67 };
      const int angle = nominal[mode] + ((int)((flags >> 28) & 7) - 3) * 3;
      if (angle < 180) above(angle < 90 ? w + h : w);
      if (angle > 90) left(angle > 180 ? w + h : h);
      if (angle != 90 && angle != 180) corner();
    } else {
      above(w);
      left(h);
      if (mode == 11 || mode == 13) corner();  // Paeth, filter intra
    }
    if (mode == 15) {
      const int *luma = steps_[0].data() + (col << 1) + (row << 1) * stride_[0];
      for (int y = 1; y <= (h << 1); ++y) {
        for (int x = 1; x <= (w << 1); ++x) step = std::max(step, luma[x + y * stride_[0]]);
      }
    }
    ++step;
    for (int it = 1; it <= h; ++it) blk[it * stride + w] = step;
    for (int it = 1; it <= w; ++it) blk[it + h * stride] = step;
    return step;
  }

  // One transform block.
  void push(int is_uv, int col, int row, int txw, int txh, int above_count, int left_count, int bucket, uint32_t flags,
            uint32_t flags_v, uint32_t info, const spec::Block &text) {
    const int w = 1 << txw;
    const int h = 1 << txh;
    Block b;
    b.place = (uint32_t)col | ((uint32_t)row << 16);
    b.flags = flags;
    b.flags_v = flags_v;
    b.info = info;
    b.is_uv = is_uv;
    b.bucket = bucket;
    b.step = step_of(is_uv, col, row, w, h, flags, above_count, left_count);
    const int mode = (flags >> 6) & 15;
    const bool coded = (flags >> 5) & 1;
    for (int k = 0; k <= is_uv; ++k) {
      spec::Block &t = b.text[k];
      t = text;
      t.plane = is_uv + k;
      t.x = 4 * col;
      t.y = 4 * row;
      t.log2W = txw + 2;
      t.log2H = txh + 2;
      if (mode == 15) t.alpha = (int)(((k ? flags_v : flags) >> 22) & 63) - 16;
      t.residual_stride = geo_.res_stride[t.plane];
      if (coded) t.Residual = &frame_->residuals[geo_.res_offset[t.plane] + (size_t)t.y * t.residual_stride + 2 * t.x];
    }
    frame_->blocks.push_back(b);
    mark(is_uv, col, row, w, h);

    cov_->blocks++;
    cov_->sizes[bucket]++;
    (is_uv ? cov_->chroma_mode : cov_->luma_mode)[mode]++;
    cov_->inter_intra += flags >> 31;
    cov_->residual += coded;
    if (mode < 8) {
      cov_->upsample += (flags & (3 << 22)) != 0;
      cov_->edge_filter += (flags & (15 << 24)) != 0;
    }
  }

  // A transform block whose row above crosses the right edge of the frame (maxX), in zone 2, with the
  // strongest edge filter (Coverage::partial_above). above_available and w are in 4x4 units.
  void count_partial_above(int mode, int delta, int have_top, int above_available, int w, int strength) {
    static const int mode_to_angle_map[] = { 0, 90, 180, 45, 135, 113, 157, 203, 67 };
    if (mode < V_PRED || mode > D67_PRED || !have_top) return;
    const int angle = mode_to_angle_map[mode] + delta * 3;
    if (angle > 90 && angle < 180 && above_available < w && strength == 3) cov_->partial_above++;
  }

  // The edge bits of a directional mode, as gen_pred_blocks.hlsl sets them.
  uint32_t direction_flags(int mode, int delta, int txw, int txh, int *filter_above, int *filter_left,
                           int *filter_type) {
    static const int mode_to_angle_map[] = { 0, 90, 180, 45, 135, 113, 157, 203, 67 };
    int upsample_above = 0;
    int upsample_left = 0;
    const int angle = mode_to_angle_map[mode] + delta * 3;
    if (frame_->edge_filter) {
      const int filt_type = rng_.below(2);  // whether a neighbour block is smooth
      *filter_type = filt_type;
      const int d90 = abs(angle - 90);
      const int d180 = abs(angle - 180);
      const int blk_wh = (4 << txw) + (4 << txh);
      upsample_above = d90 != 0 && d90 < 40 && blk_wh <= (16 >> filt_type);
      upsample_left = d180 != 0 && d180 < 40 && blk_wh <= (16 >> filt_type);
      *filter_above = intra_edge_filter_strength(blk_wh, d90, filt_type);
      *filter_left = intra_edge_filter_strength(blk_wh, d180, filt_type);
    }
    return ((uint32_t)upsample_above << 22) | ((uint32_t)upsample_left << 23) | ((uint32_t)(delta + 3) << 28);
  }

  void luma(int mi_row, int mi_col, int bwl, int bhl, int txw, int txh, int mode, int delta, int use_filter,
            int inter_intra, int nonskip) {
    const int need_above = (NeedAboveLut >> mode) & 1;
    const int need_left = (NeedLeftLut >> mode) & 1;
    const int need_right = (NeedRightLut >> mode) & 1;
    const int need_bot = (NeedBotLut >> mode) & 1;
    const int max_cnt_x = (geo_.mi_cols - mi_col + (1 << txw) - 1) >> txw;
    const int max_cnt_y = (geo_.mi_rows - mi_row + (1 << txh) - 1) >> txh;
    const int unit_x_log = bwl == 5;
    const int unit_y_log = bhl == 5;
    int cnt_y = 1 << (bhl - txh);
    int cnt_x = 1 << (bwl - txw);
    if (cnt_x > max_cnt_x || cnt_y > max_cnt_y) cov_->clipped++;

    const int mode_gpu = use_filter ? 13 : mode ? (mode - 1) : 14;
    uint32_t flags = (uint32_t)txw | ((uint32_t)nonskip << 5) | ((uint32_t)mode_gpu << 6);
    int filter_above = 0;
    int filter_left = 0;
    spec::Block text = {};
    text.mode = mode;
    text.angleDelta = delta;
    if (mode >= V_PRED && mode <= D67_PRED)
      flags |= direction_flags(mode, delta, txw, txh, &filter_above, &filter_left, &text.filterType);
    flags |= (uint32_t)inter_intra << 31;
    uint32_t z = 0;
    if (inter_intra)
      z = (uint32_t)rng_.below(kWedgeEntries);
    else if (use_filter)
      z = (uint32_t)txh | ((uint32_t)rng_.below(5) << 4);
    if (inter_intra) text.Mask = &frame_->wedge[(size_t)z << 6];
    text.use_filter_intra = use_filter;
    text.filter_intra_mode = use_filter ? (int)(z >> 4) : 0;
    const int bucket = use_filter ? FilterBucket : 8 - txw - txh;

    cnt_x >>= unit_x_log;
    cnt_y >>= unit_y_log;
    for (int unit_y = 0; unit_y <= unit_y_log; ++unit_y) {
      for (int unit_x = 0; unit_x <= unit_x_log; ++unit_x) {
        const int x_start = unit_x * cnt_x;
        const int x_end = std::min(x_start + cnt_x, max_cnt_x);
        const int y_start = unit_y * cnt_y;
        const int y_end = std::min(y_start + cnt_y, max_cnt_y);
        for (int y = y_start; y < y_end; ++y) {
          for (int x = x_start; x < x_end; ++x) {
            const int col = mi_col + (x << txw);
            const int row = mi_row + (y << txh);
            const int subblk_w = 1 << txw;
            const int subblk_h = 1 << txh;
            const int have_top = y || (mi_row > tile_.r0);
            const int have_left = x || (mi_col > tile_.c0);
            const int xr = geo_.mi_cols - col - subblk_w;
            const int yd = geo_.mi_rows - row - subblk_h;
            text.haveAbove = have_top;
            text.haveLeft = have_left;
            text.haveAboveRight = have_top && col + subblk_w < tile_.c1;
            for (int i = 0; i < std::min(subblk_w, xr); ++i)
              text.haveAboveRight = text.haveAboveRight && done(0, col + subblk_w + i, row - 1);
            text.haveBelowLeft = have_left && row + subblk_h < tile_.r1;
            for (int i = 0; i < std::min(subblk_h, yd); ++i)
              text.haveBelowLeft = text.haveBelowLeft && done(0, col - 1, row + subblk_h + i);
            int above_available = have_top;
            if (need_above) {
              const int have_top_right = need_right && text.haveAboveRight;
              cov_->top_right += have_top_right;
              above_available =
                  (have_top ? std::min(subblk_w, subblk_w + xr) : 0) + (have_top_right ? std::min(subblk_w, xr) : 0);
            }
            int left_available = have_left;
            if (need_left) {
              const int have_bottom_left = need_bot && text.haveBelowLeft;
              cov_->bottom_left += have_bottom_left;
              left_available =
                  (have_left ? std::min(subblk_h, subblk_h + yd) : 0) + (have_bottom_left ? std::min(subblk_h, yd) : 0);
            }
            count_partial_above(mode, delta, have_top, above_available, subblk_w, filter_above);
            const uint32_t word = flags | ((uint32_t)above_available << 10) | ((uint32_t)left_available << 16) |
                                  (above_available ? ((uint32_t)filter_above << 24) : 0) |
                                  (left_available ? ((uint32_t)filter_left << 26) : 0);
            push(0, col, row, txw, txh, above_available, left_available, bucket, word, 0, z, text);
          }
        }
      }
    }
  }

  void chroma(int mi_row, int mi_col, int bwl, int bhl, int mode, int delta, int inter_intra, int nonskip,
              uint32_t cfl_limits) {
    const int bw = 1 << bwl;
    const int bh = 1 << bhl;
    const int bwl_uv = std::max(0, bwl - 1);
    const int bhl_uv = std::max(0, bhl - 1);
    const int mi_col_uv = mi_col >> 1;
    const int mi_row_uv = mi_row >> 1;
    const int mi_col1 = mi_col & ~1;
    const int mi_row1 = mi_row & ~1;
    const int need_above = (NeedAboveLut >> mode) & 1;
    const int need_left = (NeedLeftLut >> mode) & 1;
    const int need_right = (NeedRightLut >> mode) & 1;
    const int need_bot = (NeedBotLut >> mode) & 1;
    const int txw = std::min(bwl_uv, 3);
    const int txh = std::min(bhl_uv, 3);
    const int unit_x_log = bwl == 5;
    const int unit_y_log = bhl == 5;
    const int cnt_y = 1 << (bhl_uv - txh - unit_y_log);
    const int cnt_x = 1 << (bwl_uv - txw - unit_x_log);

    const int mode_gpu = mode == UV_CFL_PRED ? 15 : mode ? (mode - 1) : 14;
    uint32_t flags = (uint32_t)txw | ((uint32_t)nonskip << 5) | ((uint32_t)mode_gpu << 6);
    int filter_above = 0;
    int filter_left = 0;
    spec::Block text = {};
    text.mode = mode;
    text.angleDelta = delta;
    if (mode >= V_PRED && mode <= D67_PRED)
      flags |= direction_flags(mode, delta, txw, txh, &filter_above, &filter_left, &text.filterType);
    flags |= (uint32_t)inter_intra << 31;
    uint32_t mode_u = 1 << 3;
    uint32_t mode_v = 2 << 3;
    uint32_t z = 0;
    if (mode == UV_CFL_PRED) {
      mode_u |= (uint32_t)(rng_.below(33)) << 22;  // alpha index + 16
      mode_v |= (uint32_t)(rng_.below(33)) << 22;
      z = cfl_limits;
      text.MaxLumaW = (int)(cfl_limits & 0xffff);
      text.MaxLumaH = (int)(cfl_limits >> 16);
    }
    if (inter_intra) {
      z = (uint32_t)rng_.below(kWedgeEntries);
      text.Mask = &frame_->wedge[(size_t)z << 6];
    }
    const int bucket = 8 - txw - txh;

    for (int unit_y = 0; unit_y <= unit_y_log; ++unit_y) {
      for (int unit_x = 0; unit_x <= unit_x_log; ++unit_x) {
        for (int suby = 0; suby < cnt_y; ++suby) {
          for (int subx = 0; subx < cnt_x; ++subx) {
            const int x = subx + unit_x * cnt_x;
            const int y = suby + unit_y * cnt_y;
            const int col = mi_col_uv + (x << txw);
            const int row = mi_row_uv + (y << txh);
            const int subblk_w = 1 << txw;
            const int subblk_h = 1 << txh;
            const int have_top = y || (mi_row1 > tile_.r0);
            const int have_left = x || (mi_col1 > tile_.c0);
            const int xr = ((geo_.mi_cols - mi_col - bw) + (2 << bwl_uv) - ((x + 1) << (txw + 1))) >> 1;
            const int yd = ((geo_.mi_rows - mi_row - bh) + (2 << bhl_uv) - ((y + 1) << (txh + 1))) >> 1;
            text.haveAbove = have_top;
            text.haveLeft = have_left;
            text.haveAboveRight = have_top && xr > 0 && mi_col + (((x << txw) + subblk_w) << 1) < tile_.c1;
            for (int i = 0; i < std::min(subblk_w, xr); ++i)
              text.haveAboveRight = text.haveAboveRight && done(1, col + subblk_w + i, row - 1);
            text.haveBelowLeft = have_left && yd > 0 && mi_row + (((y << txh) + subblk_h) << 1) < tile_.r1;
            for (int i = 0; i < std::min(subblk_h, yd); ++i)
              text.haveBelowLeft = text.haveBelowLeft && done(1, col - 1, row + subblk_h + i);
            int above_available = have_top;
            if (need_above) {
              const int have_top_right = need_right && text.haveAboveRight;
              cov_->top_right += have_top_right;
              above_available =
                  (have_top ? std::min(subblk_w, subblk_w + xr) : 0) + (have_top_right ? std::min(subblk_w, xr) : 0);
            }
            int left_available = have_left;
            if (need_left) {
              const int have_bottom_left = need_bot && text.haveBelowLeft;
              cov_->bottom_left += have_bottom_left;
              left_available =
                  (have_left ? std::min(subblk_h, subblk_h + yd) : 0) + (have_bottom_left ? std::min(subblk_h, yd) : 0);
            }
            count_partial_above(mode, delta, have_top, above_available, subblk_w, filter_above);
            const uint32_t word = flags | ((uint32_t)above_available << 10) | ((uint32_t)left_available << 16) |
                                  (above_available ? ((uint32_t)filter_above << 24) : 0) |
                                  (left_available ? ((uint32_t)filter_left << 26) : 0);
            push(1, col, row, txw, txh, above_available, left_available, bucket, word | mode_u, word | mode_v, z, text);
          }
        }
      }
    }
  }

  // One coding block of 4 << bwl by 4 << bhl pixels.
  void block(int mi_row, int mi_col, int bwl, int bhl) {
    static const int interintra_to_intra_mode[4] = { DC_PRED, V_PRED, H_PRED, SMOOTH_PRED };
    const int bw = 1 << bwl;
    const int bh = 1 << bhl;
    const bool edge = crosses_right_edge(mi_col, bw);
    const int is_intra = edge || rng_.chance(p_intra_);
    const int inter_intra =
        !is_intra && bwl >= 1 && bwl <= 3 && bhl >= 1 && bhl <= 3 && abs(bwl - bhl) <= 1 && rng_.chance(p_inter_intra_);
    const int interintra_mode = rng_.below(4);
    const int nonskip = rng_.chance(70);
    const int palette_allowed = is_intra && bwl >= 1 && bhl >= 1 && bwl <= 4 && bhl <= 4;
    const int y_use_palette = !edge && palette_allowed && rng_.chance(4);
    const int uv_use_palette = !edge && palette_allowed && rng_.chance(4);
    const int angles = bwl >= 1 && bhl >= 1;  // angle deltas from 8x8

    // Luma transform size: the largest of the block, split up to twice.
    int txw = std::min(bwl, 4);
    int txh = std::min(bhl, 4);
    // (A block of the edge layout keeps its transform size: a split leaves no transform block across maxX
    // for chroma from luma to read past it.)
    if (!inter_intra && !edge) {
      for (int depth = rng_.below(3); depth > 0; --depth) {
        if (txw > txh) {
          --txw;
        } else if (txh > txw) {
          --txh;
        } else if (txw > 0) {
          --txw;
          --txh;
        }
      }
    }
    const int max_cnt_x = (geo_.mi_cols - mi_col + (1 << txw) - 1) >> txw;
    const int max_cnt_y = (geo_.mi_rows - mi_row + (1 << txh) - 1) >> txh;
    const uint32_t cfl_max_x = (uint32_t)(mi_col + (std::min(1 << (bwl - txw), max_cnt_x) << txw)) << 2;
    const uint32_t cfl_max_y = (uint32_t)(mi_row + (std::min(1 << (bhl - txh), max_cnt_y) << txh)) << 2;

    if ((is_intra || inter_intra) && !y_use_palette) {
      const int mode = edge ? zone2_mode() : inter_intra ? interintra_to_intra_mode[interintra_mode] : rng_.below(13);
      const int use_filter = is_intra && mode == DC_PRED && bwl <= 3 && bhl <= 3 && rng_.chance(35);
      const int delta = (is_intra && angles) ? rng_.below(7) - 3 : 0;
      luma(mi_row, mi_col, bwl, bhl, txw, txh, mode, delta, use_filter, inter_intra, nonskip);
    }
    mark(0, mi_col, mi_row, bw, bh);

    // A block narrower or lower than 8 pixels carries the chroma of its 8x8
    // only when it is the last one there.
    const int no_chroma = ((mi_row & 1) == 0 && (bh & 1) == 1) || ((mi_col & 1) == 0 && (bw & 1) == 1);
    if (no_chroma) return;
    if ((is_intra || inter_intra) && !uv_use_palette) {
      const int cfl_allowed = is_intra && bwl <= 3 && bhl <= 3;
      int mode = edge ? zone2_mode() : inter_intra ? interintra_to_intra_mode[interintra_mode] : rng_.below(13);
      if (cfl_allowed && rng_.chance(edge ? 100 : 25)) mode = UV_CFL_PRED;
      const int delta = (is_intra && angles) ? rng_.below(7) - 3 : 0;
      chroma(mi_row, mi_col, bwl, bhl, mode, delta, inter_intra, nonskip, cfl_max_x | (cfl_max_y << 16));
    }
    mark(1, mi_col >> 1, mi_row >> 1, 1 << std::max(0, bwl - 1), 1 << std::max(0, bhl - 1));
  }

  // The partition tree of AV1, with its forced splits at the frame edges.
  void partition(int mi_row, int mi_col, int bsl) {
    if (mi_row >= geo_.mi_rows || mi_col >= geo_.mi_cols) return;
    enum { None, Horz, Vert, Split, Horz4, Vert4 };
    const int hbs = (1 << bsl) >> 1;
    const int qbs = (1 << bsl) >> 2;
    const int has_rows = mi_row + hbs < geo_.mi_rows;
    const int has_cols = mi_col + hbs < geo_.mi_cols;
    int type = Split;
    if (has_rows && has_cols && bsl >= 3 && crosses_right_edge(mi_col, 1 << bsl)) {
      type = None;
    } else if (has_rows && has_cols) {
      if (!rng_.chance(std::min(95, p_split_ + 8 * (bsl - 1)))) {
        const int r = rng_.below(10);
        type = r < 5 ? None : r < 7 ? Horz : r < 9 ? Vert : (bsl >= 2 && bsl <= 4) ? (rng_.below(2) ? Horz4 : Vert4) : None;
      }
    } else if (has_cols) {
      type = rng_.below(2) ? Horz : Split;
    } else if (has_rows) {
      type = rng_.below(2) ? Vert : Split;
    }
    switch (type) {
      case None: block(mi_row, mi_col, bsl, bsl); break;
      case Horz:
        block(mi_row, mi_col, bsl, bsl - 1);
        if (has_rows) block(mi_row + hbs, mi_col, bsl, bsl - 1);
        break;
      case Vert:
        block(mi_row, mi_col, bsl - 1, bsl);
        if (has_cols) block(mi_row, mi_col + hbs, bsl - 1, bsl);
        break;
      case Horz4:
        for (int i = 0; i < 4; ++i) {
          if (i > 0 && mi_row + i * qbs >= geo_.mi_rows) break;
          block(mi_row + i * qbs, mi_col, bsl, bsl - 2);
        }
        break;
      case Vert4:
        for (int i = 0; i < 4; ++i) {
          if (i > 0 && mi_col + i * qbs >= geo_.mi_cols) break;
          block(mi_row, mi_col + i * qbs, bsl - 2, bsl);
        }
        break;
      default:
        if (bsl == 1) {
          block(mi_row, mi_col, 0, 0);
          block(mi_row, mi_col + 1, 0, 0);
          block(mi_row + 1, mi_col, 0, 0);
          block(mi_row + 1, mi_col + 1, 0, 0);
        } else {
          partition(mi_row, mi_col, bsl - 1);
          partition(mi_row, mi_col + hbs, bsl - 1);
          partition(mi_row + hbs, mi_col, bsl - 1);
          partition(mi_row + hbs, mi_col + hbs, bsl - 1);
        }
        break;
    }
  }
};

// edge_layout: a frame 216 samples wide (54 units: the last superblock column of 64 has 24 in the frame,
// that of 128 has 88), of one tile column, for the Generator's edge_layout.
static Geometry make_geometry(Rng *rng, int hbd, int fixed_cells = 0, bool edge_layout = false) {
  Geometry g;
  g.hbd = hbd;
  g.sb_log = 4 + rng->below(2);
  const int max_cells = rng->chance(25) ? 96 : 48;
  g.mi_cols = edge_layout ? 54 : fixed_cells ? fixed_cells : 2 * (1 + rng->below(max_cells / 2));
  g.mi_rows = fixed_cells ? fixed_cells : 2 * (1 + rng->below(max_cells / 2));
  g.pad_cols = (g.mi_cols + 31) & ~31;
  g.pad_rows = (g.mi_rows + 31) & ~31;

  // Up to 2 x 2 tiles, cut at superblock boundaries.
  const int sb = 1 << g.sb_log;
  int col_cut = 0;
  int row_cut = 0;
  if (!edge_layout && g.mi_cols > sb && rng->chance(50)) col_cut = sb * (1 + rng->below((g.mi_cols - 1) / sb));
  if (g.mi_rows > sb && rng->chance(50)) row_cut = sb * (1 + rng->below((g.mi_rows - 1) / sb));
  for (int r = 0; r <= (row_cut != 0); ++r) {
    for (int c = 0; c <= (col_cut != 0); ++c) {
      Tile t;
      t.c0 = c ? col_cut : 0;
      t.c1 = (col_cut && !c) ? col_cut : g.mi_cols;
      t.r0 = r ? row_cut : 0;
      t.r1 = (row_cut && !r) ? row_cut : g.mi_rows;
      g.tiles.push_back(t);
    }
  }

  // Planes with some room around them. 8-bit: one byte per pixel, 10-bit: two.
  const int bytes = 1 + hbd;
  size_t at = 256;
  size_t res_at = 256;
  for (int p = 0; p < 3; ++p) {
    const int w = (g.pad_cols * 4) >> (p > 0);
    const int h = (g.pad_rows * 4) >> (p > 0);
    g.stride[p] = w * bytes;
    g.height[p] = h;
    at += g.stride[p];  // the frames of the decoder have borders: there is a row above the first one
    g.offset[p] = (int)at;
    at += (size_t)g.stride[p] * h + 256;
    g.res_stride[p] = w * 2;
    g.res_offset[p] = (int)res_at;
    res_at += (size_t)g.res_stride[p] * h + 256;
  }
  g.pool_size = at;
  g.res_size = res_at;
  return g;
}

static void make_frame_data(const Geometry &g, Rng *rng, Frame *f) {
  const int pixel_max = g.hbd ? 1023 : 255;
  memset(&f->consts, 0, sizeof(f->consts));
  f->edge_filter = rng->chance(80);
  f->consts.flags[0] = f->edge_filter;
  for (int p = 0; p < 3; ++p) {
    f->consts.planes[p][0] = g.stride[p];
    f->consts.planes[p][1] = g.offset[p];
    f->consts.planes[p][2] = g.res_stride[p];
    f->consts.planes[p][3] = g.res_offset[p];
  }
  for (int m = 0; m < 5; ++m) {
    for (int k = 0; k < 8; ++k) {
      for (int i = 0; i < 8; ++i) f->consts.filter[m][k][i] = av1_filter_intra_taps[m][k][i];
    }
  }
  for (int i = 0; i < 128; ++i) {
    f->consts.sm_weight_arrays[i][0] = sm_weight_arrays[i];
    f->consts.smooth_rows[i / 4][i % 4] = sm_weight_arrays[i];
  }

  // Flat areas, gradients and noise: all give different edge cases.
  f->pixels.assign(g.pool_size, 0);
  f->residuals.assign(g.res_size, 0);
  const int flat = rng->chance(15);
  const int base = rng->below(pixel_max + 1);
  const int extreme = rng->chance(20);
  for (int p = 0; p < 3; ++p) {
    for (int y = 0; y < g.height[p]; ++y) {
      for (int x = 0; x < (g.stride[p] >> g.hbd); ++x) {
        int v = flat ? base + rng->below(5) - 2 : rng->below(pixel_max + 1);
        if (extreme && rng->chance(30)) v = rng->below(2) ? 0 : pixel_max;
        v = std::min(std::max(v, 0), pixel_max);
        const size_t at = (size_t)g.offset[p] + (size_t)y * g.stride[p] + ((size_t)x << g.hbd);
        f->pixels[at] = (uint8_t)v;
        if (g.hbd) f->pixels[at + 1] = (uint8_t)(v >> 8);
        int r = rng->below(pixel_max + 1) - (pixel_max >> 1);
        if (rng->chance(60)) r = rng->below(33) - 16;
        if (rng->chance(2)) r = rng->below(2) ? 32767 : -32768;
        const size_t res_at = (size_t)g.res_offset[p] + (size_t)y * g.res_stride[p] + (size_t)x * 2;
        f->residuals[res_at] = (uint8_t)r;
        f->residuals[res_at + 1] = (uint8_t)(r >> 8);
      }
    }
  }
  f->wedge.resize((kWedgeEntries << 6) + 32 * 32 + 4);
  for (size_t i = 0; i < f->wedge.size(); ++i) f->wedge[i] = (uint8_t)rng->below(65);
}

#endif  // INTRA_CHECK_LAYOUTS_H_
