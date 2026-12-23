/*
 * Runs the default and legacy intra main kernels (one dispatch pair per
 * wavefront iteration), intra_pred (one dispatch per step of the wavefront
 * for all kinds of prediction, with the lists of intra_dispatch.rs) and
 * intra_v2 (scheduled by intra_v2_sched.h; both test-only files of this
 * directory since the decoder's -intrav2 path was retired) as C++ on
 * generated frames and compares the whole frame buffer byte for byte, with
 * each other and with the text of the specification (spec_intra.h). 8-bit
 * and 10-bit.
 *
 * What is real: the shader code (converted by run.sh), the scheduler header
 * the decoder used, the lookup tables (pulled from the decoder sources by
 * run.sh). What is modelled here: the block records (a port of the intra
 * part of gen_pred_blocks.hlsl), the iteration grid of av1_mi_push_block,
 * the dispatch loops of av1_prediction_run_all, and the GPU itself.
 *
 * A thread group is emulated with one fiber per thread (testing/common/group_sched.h):
 *   - a group sync blocks a thread until all threads of the group are there;
 *   - between two group syncs every thread runs alone, from the one to the
 *     other, and the threads take their turns in an order drawn anew at every
 *     sync. A plain GroupMemoryBarrier() makes no thread wait, here as on a
 *     GPU. So a shader passes only if it does not depend on how the threads of
 *     a group are interleaved: not on lockstep execution of a wave (which
 *     upstream's intra_main and intra_filter relied on), nor on any order;
 *   - the group memory records its readers and writers: a thread that reads
 *     what another thread wrote since the last group sync, or changes what
 *     another read or wrote since then, is a race, and fails the check;
 *   - the group memory starts as garbage, different in every run. The default
 *     main kernels and 8-bit filter intra also check that every word read
 *     has been written by the group.
 * Thread groups run one after the other, so the frame buffer is watched for
 * reads that would depend on the order of groups or threads on a GPU (see
 * AccessTracker in hlsl_shim.h).
 */
#define GROUP_SCHED_IMPLEMENTATION
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>
#include <numeric>
#include <vector>

#include "hlsl_shim.h"
#include "intra_v2_sched.h"
#include "shader_api.h"
#include "spec_intra.h"
#include "tables.gen.h"

long g_out_of_bounds = 0;
AccessTracker g_tracker;

// ---------------------------------------------------------------------------
// Thread groups: testing/common/group_sched.h
// ---------------------------------------------------------------------------

struct WaveLayout {
  int lanes;
  bool interleaved;
};
static constexpr WaveLayout wave_layouts[] = {{4, false}, {32, false}, {64, false}, {32, true}, {64, true}};
static WaveLayout wave_layout = wave_layouts[0];

enum class WaveOperation { Equal, Count, Sum };
struct WaveCall {
  WaveOperation operation;
  int value;
  int result;
};
static WaveCall wave_calls[256];
static long wave_sums = 0;

static int wave_call(WaveOperation operation, int value) {
  WaveCall &call = wave_calls[gs_state.thread - 1];
  call = {operation, value, 0};
  gs_wave_sync();
  return call.result;
}

uint WaveGetLaneCount() { return (uint)wave_layout.lanes; }
bool WaveActiveAllEqual(int value) { return wave_call(WaveOperation::Equal, value) != 0; }
uint WaveActiveCountBits(bool value) { return (uint)wave_call(WaveOperation::Count, value); }
int WaveActiveSum(int value) { return wave_call(WaveOperation::Sum, value); }

// The reduction invokes its collectives in the same order within a wave. Only
// lanes that reached this collective participate. Others wait at the group sync.
static bool complete_waves(int threads) {
  using namespace gs_fibers;
  const int lanes = wave_layout.lanes;
  const int waves = threads / lanes;
  bool progressed = false;
  for (int wave = 0; wave < waves; ++wave) {
    int members[64];
    int count = 0;
    for (int lane = 0; lane < lanes; ++lane) {
      const int thread = wave_layout.interleaved ? lane * waves + wave : wave * lanes + lane;
      if (fibers[thread].state == StAtWave) members[count++] = thread;
    }
    if (!count) continue;

    const WaveCall &first = wave_calls[members[0]];
    bool equal = true;
    int sum = 0;
    for (int i = 0; i < count; ++i) {
      const WaveCall &call = wave_calls[members[i]];
      if (call.operation != first.operation) {
        fputs("intra_check: lanes of one wave reached different collectives\n", stderr);
        exit(1);
      }
      equal = equal && call.value == first.value;
      sum += call.value;
    }
    for (int i = 0; i < count; ++i) {
      wave_calls[members[i]].result = first.operation == WaveOperation::Equal ? equal : sum;
      fibers[members[i]].state = StRun;
    }
    wave_sums += first.operation == WaveOperation::Sum;
    progressed = true;
  }
  return progressed;
}

struct GroupContext {
  const ShaderApi *api;
  uint32_t group;
};

static void thread_body(int thread, void *context) {
  const GroupContext *c = (const GroupContext *)context;
  c->api->run(c->group, (uint32_t)thread);
}

// Runs threads 0 .. threads - 1 of one thread group to the end. The order of the threads between two
// group syncs is drawn from the same generator as the garbage.
static void run_group(const ShaderApi *api, uint32_t group, int threads, uint64_t *garbage) {
  api->scramble(garbage);
  g_tracker.group++;
  gs_state.shader = api == &intra_main_api       ? "intra_main.hlsl"
                    : api == &intra_main_hbd_api   ? "intra_main_hbd.hlsl"
                    : api == &intra_main_prefetch_hbd_api ? "intra_main_prefetch_hbd.hlsl"
                    : api == &intra_main_prefetch_api ? "intra_main_prefetch.hlsl"
                    : api == &intra_main_prefetch_double_hbd_api ? "intra_main_prefetch_hbd.hlsl (twice the edge count)"
                    : api == &intra_main_prefetch_double_api ? "intra_main_prefetch.hlsl (twice the edge count)"
                    : api == &intra_main_single_edge_api ? "intra_main_single_edge.hlsl"
                    : api == &intra_main_single_edge_hbd_api ? "intra_main_single_edge_hbd.hlsl"
                    : api == &intra_main_legacy_api ? "intra_main_legacy.hlsl"
                    : api == &intra_main_hbd_legacy_api ? "intra_main_hbd_legacy.hlsl"
                    : api == &intra_filter_legacy_api ? "intra_filter_legacy.hlsl"
                    : api == &intra_filter_prefetch_api ? "intra_filter_prefetch.hlsl"
                    : api == &intra_filter_prefetch_hbd_api ? "intra_filter_prefetch_hbd.hlsl"
                    : api == &intra_pred_api ? "intra_pred.hlsl"
                    : api == &intra_pred_hbd_api ? "intra_pred_hbd.hlsl"
                    : api == &intra_v2_hbd_api     ? "intra_v2.hlsl (10-bit)"
                                                   : "intra_v2.hlsl";
  const bool use_waves = api == &intra_main_api || api == &intra_main_hbd_api ||
                         api == &intra_main_prefetch_hbd_api || api == &intra_main_prefetch_api ||
                         api == &intra_main_prefetch_double_hbd_api || api == &intra_main_prefetch_double_api ||
                         api == &intra_main_single_edge_hbd_api || api == &intra_main_single_edge_api;
  gs_state.track_unwritten = use_waves || api == &intra_filter_prefetch_api;
  g_tracker.require_unique_stores =
      api == &intra_filter_prefetch_api || api == &intra_pred_api || api == &intra_pred_hbd_api;
  GroupContext context = { api, group };
  gs_run_group(threads, thread_body, &context, garbage, use_waves ? complete_waves : nullptr);
}

// ---------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------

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

enum { IntraTypeCount = 10 };  // block types per iteration: 9 sizes and filter intra

struct Block {
  uint32_t x, y, y2, z;  // the record; y2 is the second word of the V record of a chroma block
  int is_uv;
  int bucket;  // block type: 8 - log2(width / 4) - log2(height / 4), or 9 for filter intra
  int tile;
  int iter;  // wavefront iteration of the original path
  int step = 0;  // and that of the decoder (Generator::step_of)
  spec::Block text[2] = {};  // the same for the specification's processes: Y, or U and V
};

struct Tile {
  int c0, c1, r0, r1;  // in 4x4 units
};

struct Coverage {
  long frames, blocks, luma_mode[16], chroma_mode[16], sizes[10];
  long inter_intra, top_right, bottom_left, upsample, edge_filter, corner_filter, residual, clipped, multi_tile;
  long v1_iterations, v1_dispatches, v1_groups;
  long v2_steps, v2_dispatches, v2_groups, v2_group_passes, v2_max_passes;
  long pred_steps, pred_dispatches, pred_groups, pred_kinds[7];
  // Transform blocks of a directional mode between 90 and 180 degrees whose row above is only partly in
  // the frame (it crosses maxX of AV1 7.11.2), filtered with strength 3: where an edge filter that takes
  // more samples of the row above than the specification's numPx (7.11.2.4) gives other edge samples.
  // And the frames where the shader with twice the count (the 10-bit shaders before 2026-11) gave other
  // samples, and other samples inside the frame (chroma from luma reads luma right of maxX, 7.11.5).
  long partial_above, double_count_frames, double_count_in_frame;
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
  int cells_y, cells_uv, regions;
};

struct Frame {
  IntraConsts consts;
  std::vector<uint8_t> pixels;  // the frame buffer before intra prediction
  std::vector<uint8_t> residuals;
  std::vector<uint8_t> wedge;
  std::vector<Block> blocks;       // in decode order
  std::vector<uint32_t> records1;  // records in the order of the original path
  std::vector<uint32_t> counts1;   // records per (iteration, type)
  int iterations;
  std::vector<uint32_t> records2;    // records in the order of the new path
  std::vector<uint32_t> block_map2;  // first record per (tile, type)
  int edge_filter;
};

enum { kWedgeEntries = 64 };

class Generator {
 public:
  Generator(const Geometry &geo, Rng *rng, IntraV2Sched *sched, Coverage *cov, Frame *frame)
      : geo_(geo), rng_(*rng), sched_(sched), cov_(cov), frame_(frame) {
    stride_y_ = geo.pad_cols + 2;
    stride_uv_ = (geo.pad_cols >> 1) + 2;
    grid_y_.assign((size_t)stride_y_ * (geo.pad_rows + 2), -1);
    grid_uv_.assign((size_t)stride_uv_ * ((geo.pad_rows >> 1) + 2), -1);
    steps_[0] = grid_y_;
    steps_[1] = grid_uv_;
    done_y_.assign((size_t)geo.pad_cols * geo.pad_rows, 0);
    done_uv_.assign((size_t)(geo.pad_cols >> 1) * (geo.pad_rows >> 1), 0);
  }

  void run(int p_intra, int p_inter_intra, int p_split) {
    p_intra_ = p_intra;
    p_inter_intra_ = p_inter_intra;
    p_split_ = p_split;
    for (size_t t = 0; t < geo_.tiles.size(); ++t) {
      tile_ = geo_.tiles[t];
      tile_index_ = (int)t;
      memset(counters_, 0, sizeof(counters_));
      const int sb = 1 << geo_.sb_log;
      for (int row = tile_.r0; row < tile_.r1; row += sb) {
        for (int col = tile_.c0; col < tile_.c1; col += sb) partition(row, col, geo_.sb_log);
      }
    }
  }

 private:
  const Geometry &geo_;
  Rng &rng_;
  IntraV2Sched *sched_;
  Coverage *cov_;
  Frame *frame_;
  int p_intra_ = 100, p_inter_intra_ = 0, p_split_ = 50;

 public:
  // The layout of the right frame edge (make_geometry's edge_layout): a block that crosses maxX is not
  // split where the partition allows it whole, and is intra with a directional mode between 90 and 180
  // degrees, so that its transform blocks have a row above only partly in the frame (AV1 7.11.2.4).
  bool edge_layout_ = false;

 private:
  bool crosses_right_edge(int mi_col, int bw) const { return edge_layout_ && mi_col + bw > geo_.mi_cols; }
  int zone2_mode() { static const int modes[3] = { D135_PRED, D113_PRED, D157_PRED }; return modes[rng_.below(3)]; }
  Tile tile_ = {};
  int tile_index_ = 0;
  uint32_t counters_[IntraTypeCount] = {};
  int stride_y_, stride_uv_;
  std::vector<int> grid_y_, grid_uv_;       // the iteration grids of the original path
  std::vector<int> steps_[2];               // and those of the decoder, of luma and of chroma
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
    const int stride = is_uv ? stride_uv_ : stride_y_;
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
      const int *luma = steps_[0].data() + (col << 1) + (row << 1) * stride_y_;
      for (int y = 1; y <= (h << 1); ++y) {
        for (int x = 1; x <= (w << 1); ++x) step = std::max(step, luma[x + y * stride_y_]);
      }
    }
    ++step;
    for (int it = 1; it <= h; ++it) blk[it * stride + w] = step;
    for (int it = 1; it <= w; ++it) blk[it + h * stride] = step;
    return step;
  }

  // One transform block: its iteration in the original path (as
  // av1_mi_push_block finds it), its place in the new schedule, its record.
  void push(int is_uv, int col, int row, int txw, int txh, int above_left, int above_count, int left_count, int cfl,
            int bucket, uint32_t y, uint32_t y2, uint32_t z, const spec::Block &text) {
    const int w = 1 << txw;
    const int h = 1 << txh;
    const int stride = is_uv ? stride_uv_ : stride_y_;
    int *blk = (is_uv ? grid_uv_.data() : grid_y_.data()) + col + row * stride;
    int iter = -1;
    for (int it = 1 - above_left; it <= above_count; ++it) iter = std::max(iter, blk[it]);
    for (int it = 1; it <= left_count; ++it) iter = std::max(iter, blk[it * stride]);
    if (cfl) {
      const int *y_grid = grid_y_.data() + (col << 1) + (row << 1) * stride_y_;
      for (int yit = 1; yit <= (h << 1); ++yit) {
        for (int xit = 1; xit <= (w << 1); ++xit) iter = std::max(iter, y_grid[xit + yit * stride_y_]);
      }
    }
    ++iter;
    for (int it = 1; it <= h; ++it) blk[it * stride + w] = iter;
    for (int it = 1; it <= w; ++it) blk[it + h * stride] = iter;

    intra_v2_place(sched_, (uint32_t)tile_index_ * IntraTypeCount, is_uv, col, row, txw, txh, above_left, above_count,
                   left_count, cfl, (uint32_t)bucket, counters_[bucket]);
    counters_[bucket] += 1 + is_uv;

    Block b;
    b.x = (uint32_t)col | ((uint32_t)row << 16);
    b.y = y;
    b.y2 = y2;
    b.z = z;
    b.is_uv = is_uv;
    b.bucket = bucket;
    b.tile = tile_index_;
    b.iter = iter;
    b.step = step_of(is_uv, col, row, w, h, y, above_count, left_count);
    for (int k = 0; k <= is_uv; ++k) {
      spec::Block &t = b.text[k];
      t = text;
      t.plane = is_uv + k;
      t.x = 4 * col;
      t.y = 4 * row;
      t.log2W = txw + 2;
      t.log2H = txh + 2;
      if (cfl) t.alpha = (int)(((k ? y2 : y) >> 22) & 63) - 16;
      t.residual_stride = geo_.res_stride[t.plane];
      if (y & (1 << 5))
        t.Residual = &frame_->residuals[geo_.res_offset[t.plane] + (size_t)t.y * t.residual_stride + 2 * t.x];
    }
    frame_->blocks.push_back(b);
    mark(is_uv, col, row, w, h);

    cov_->blocks++;
    cov_->sizes[bucket]++;
    (is_uv ? cov_->chroma_mode : cov_->luma_mode)[(y >> 6) & 15]++;
    if ((int)y < 0) cov_->inter_intra++;
    if (y & (1 << 5)) cov_->residual++;
    if (((y >> 6) & 15) < 14) {
      if (y & (3 << 22)) cov_->upsample++;
      if (y & (15 << 24)) cov_->edge_filter++;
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
    int need_above = (NeedAboveLut >> mode) & 1;
    int need_left = (NeedLeftLut >> mode) & 1;
    const int need_right = (NeedRightLut >> mode) & 1;
    const int need_bot = (NeedBotLut >> mode) & 1;
    const int need_aboveleft = (NeedAboveLeftLut >> mode) & 1;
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
    const int bucket = use_filter ? 9 : (8 - txw - txh);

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
            push(0, col, row, txw, txh, have_top && have_left && need_aboveleft, above_available, left_available, 0,
                 bucket, word, 0, z, text);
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
    const int need_aboveleft = (NeedAboveLeftLut >> mode) & 1;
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
            push(1, col, row, txw, txh, need_aboveleft && have_top && have_left, above_available, left_available,
                 mode == UV_CFL_PRED, bucket, word | mode_u, word | mode_v, z, text);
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
// that of 128 has 88), of one tile column, for Generator::edge_layout_.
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
  g.cells_y = g.pad_cols * g.pad_rows;
  g.cells_uv = (g.pad_cols >> 1) * (g.pad_rows >> 1);
  g.regions = (g.pad_cols >> 4) * (g.pad_rows >> 4);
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
  static_assert(sizeof(f->consts.mode_params_lut) == sizeof(intra_mode_shader_params), "mode table");
  memcpy(f->consts.mode_params_lut, intra_mode_shader_params, sizeof(intra_mode_shader_params));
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

// Puts the records in the order of the two paths: the original one sorts by
// iteration first, the new one has all blocks in "iteration 0".
static void order_records(const Geometry &g, Frame *f) {
  const int tiles = (int)g.tiles.size();
  f->iterations = 0;
  for (const Block &b : f->blocks) f->iterations = std::max(f->iterations, b.iter + 1);
  f->counts1.assign((size_t)f->iterations * IntraTypeCount, 0);
  f->block_map2.assign((size_t)tiles * IntraTypeCount, 0);
  std::vector<uint32_t> start1((size_t)f->iterations * IntraTypeCount * tiles, 0);
  for (const Block &b : f->blocks) {
    f->counts1[(size_t)b.iter * IntraTypeCount + b.bucket] += 1 + b.is_uv;
    start1[((size_t)b.iter * IntraTypeCount + b.bucket) * tiles + b.tile] += 1 + b.is_uv;
    f->block_map2[(size_t)b.tile * IntraTypeCount + b.bucket] += 1 + b.is_uv;
  }
  uint32_t total = 0;
  for (uint32_t &v : start1) {
    const uint32_t count = v;
    v = total;
    total += count;
  }
  const uint32_t records = total;
  total = 0;
  for (uint32_t &v : f->block_map2) {
    const uint32_t count = v;
    v = total;
    total += count;
  }
  f->records1.assign((size_t)records * 4 + 4, 0);
  f->records2.assign((size_t)records * 4 + 4, 0);
  std::vector<uint32_t> next2 = f->block_map2;
  for (const Block &b : f->blocks) {
    uint32_t *at1 = &f->records1[4 * (size_t)start1[((size_t)b.iter * IntraTypeCount + b.bucket) * tiles + b.tile]];
    uint32_t *at2 = &f->records2[4 * (size_t)next2[(size_t)b.tile * IntraTypeCount + b.bucket]];
    start1[((size_t)b.iter * IntraTypeCount + b.bucket) * tiles + b.tile] += 1 + b.is_uv;
    next2[(size_t)b.tile * IntraTypeCount + b.bucket] += 1 + b.is_uv;
    for (int k = 0; k <= b.is_uv; ++k) {
      at1[4 * k] = at2[4 * k] = b.x;
      at1[4 * k + 1] = at2[4 * k + 1] = k ? b.y2 : b.y;
      at1[4 * k + 2] = at2[4 * k + 2] = b.z;
    }
  }
}

// ---------------------------------------------------------------------------
// The two paths
// ---------------------------------------------------------------------------

static long g_total_group_syncs = 0;

struct RunResult {
  long out_of_bounds, races_group, races_thread, sync_errors, memory_races, plain_barriers, duplicate_stores;
};

static std::vector<uint32_t> g_tags[4];

static void begin_run(const Geometry &g, int track_phase) {
  for (std::vector<uint32_t> &tags : g_tags) tags.assign(g.pool_size / 4 + 1, 0);
  g_tracker = AccessTracker();
  g_tracker.w_unit = g_tags[0].data();
  g_tracker.w_group = g_tags[1].data();
  g_tracker.w_phase = g_tags[2].data();
  g_tracker.w_thread = g_tags[3].data();
  g_tracker.track_phase = track_phase;
  g_out_of_bounds = 0;
  gs_reset_report();
}

static RunResult end_run() {
  RunResult r;
  r.out_of_bounds = g_out_of_bounds + gs_state.out_of_bounds;
  r.races_group = g_tracker.races_group;
  r.races_thread = g_tracker.races_thread;
  g_total_group_syncs += gs_state.group_syncs;
  r.sync_errors = gs_state.sync_errors + gs_state.runaway_groups;  // a group that does not end is no better
  r.memory_races = gs_state.races;
  r.plain_barriers = gs_state.plain_barriers;
  r.duplicate_stores = g_tracker.duplicate_stores;
  if (r.memory_races) gs_print_races("    ");
  g_tracker.w_unit = nullptr;
  return r;
}

// The blocks in decoding order, one after the other (spec_intra.h).
static void run_spec(const Geometry &g, const Frame &f, std::vector<uint8_t> *pool) {
  spec::Frame frame = {};
  frame.BitDepth = g.hbd ? 10 : 8;
  frame.MiCols = g.mi_cols;
  frame.MiRows = g.mi_rows;
  frame.enable_intra_edge_filter = f.edge_filter;
  frame.samples = pool->data();
  for (int p = 0; p < 3; ++p) {
    frame.offset[p] = g.offset[p];
    frame.stride[p] = g.stride[p];
  }
  for (const Block &b : f.blocks) {
    for (int k = 0; k <= b.is_uv; ++k) spec::IntraPrediction(frame, b.text[k]).run();
  }
}

// The intra loop of av1_prediction_run_all().
static RunResult run_main(const Geometry &g, const Frame &f, std::vector<uint8_t> *pool, uint64_t garbage,
                          const ShaderApi *main_api, Coverage *cov, const ShaderApi *filter_override = nullptr) {
  const ShaderApi *filter_api = filter_override ? filter_override
                              : g.hbd ? &intra_filter_prefetch_hbd_api
                                      : &intra_filter_prefetch_api;
  ShaderBuffers buffers = {};
  buffers.pred_blocks = (const uint8_t *)f.records1.data();
  buffers.pred_blocks_size = f.records1.size() * 4;
  buffers.residuals = f.residuals.data();
  buffers.residuals_size = f.residuals.size();
  buffers.wedge = f.wedge.data();
  buffers.wedge_size = f.wedge.size();
  buffers.frame = pool->data();
  buffers.frame_size = pool->size();
  main_api->bind(&buffers);
  main_api->set_common(&f.consts);
  filter_api->bind(&buffers);
  filter_api->set_common(&f.consts);

  begin_run(g, 0);
  uint32_t offset = 0;
  for (int it = 0; it < f.iterations; ++it) {
    const uint32_t *counts = &f.counts1[(size_t)it * IntraTypeCount];
    uint32_t srt[10];
    uint32_t wi_count = counts[8] << 2;
    for (int k = 0; k < 8; ++k) {
      srt[k] = counts[k];
      wi_count += counts[k] << (10 - k);
    }
    srt[8] = wi_count;
    srt[9] = offset;
    if (wi_count) {
      main_api->set_srt(srt);
      const uint32_t groups = (wi_count + 255) >> 8;
      for (uint32_t group = 0; group < groups; ++group)
        run_group(main_api, group, 256, &garbage);  // all threads of the group, as on a GPU
      if (cov) {
        cov->v1_dispatches++;
        cov->v1_groups += groups;
      }
    }
    for (int k = 0; k < 9; ++k) offset += counts[k];
    if (counts[9]) {
      const uint32_t filter_srt[2] = { counts[9] << 3, offset };
      filter_api->set_srt(filter_srt);
      for (uint32_t group = 0; group < counts[9]; ++group) run_group(filter_api, group, filter_api->threads, &garbage);
      if (cov) {
        cov->v1_dispatches++;
        cov->v1_groups += counts[9];
      }
    }
    offset += counts[9];
    g_tracker.unit++;  // the UAV barrier
  }
  if (cov) cov->v1_iterations += f.iterations;
  return end_run();
}

// ---------------------------------------------------------------------------
// The path of the decoder: intra_pred
// ---------------------------------------------------------------------------

// INTRA_* of intra_record.h. Filter intra has one list a step, for all sizes, which is the first.
enum { KindCopy, KindDc, KindCfl, KindSmooth, KindPaeth, KindAngle, Kinds, KindFilter = Kinds };
enum { FilterList, SizeLists, ListCount = SizeLists + 9 * Kinds };  // types.rs

// blocks.rs: intra_kind()
static int kind_of(uint32_t flags) {
  const int mode = (flags >> 6) & 15;
  const int delta = ((flags >> 28) & 7) - 3;
  if (mode == 12 || (mode <= 1 && delta == 0)) return KindCopy;
  if (mode < 8) return KindAngle;
  return mode == 14 ? KindDc : mode == 15 ? KindCfl : mode == 11 ? KindPaeth : KindSmooth;
}

struct StepLists {
  int steps = 0;
  std::vector<uint32_t> records;  // in the order of the lists: by step, size and kind
  std::vector<uint32_t> counts;   // the blocks of each list
};

static void make_step_lists(const Geometry &g, const Frame &f, StepLists *lists) {
  for (const Block &b : f.blocks) lists->steps = std::max(lists->steps, b.step + 1);
  lists->counts.assign((size_t)lists->steps * ListCount, 0);
  const auto list_of = [](const Block &b) {
    return (size_t)b.step * ListCount +
           (b.bucket == 9 ? FilterList : SizeLists + b.bucket * Kinds + kind_of(b.y));
  };
  for (const Block &b : f.blocks) lists->counts[list_of(b)] += 1 + b.is_uv;
  std::vector<uint32_t> next(lists->counts.size());
  uint32_t total = 0;
  for (size_t i = 0; i < next.size(); ++i) {
    next[i] = total;
    total += lists->counts[i];
  }
  lists->records.assign((size_t)total * 4 + 4, 0);
  for (const Block &b : f.blocks) {
    for (int k = 0; k <= b.is_uv; ++k) {
      uint32_t *at = &lists->records[4 * (size_t)next[list_of(b)]++];
      const uint32_t flags = k ? b.y2 : b.y;
      RecordInput in = {};
      in.place = b.x;
      in.flags = flags;
      in.info = b.z;
      in.height_log = b.bucket == 9 ? b.z & 3 : 8 - b.bucket - (flags & 7);
      memcpy(in.plane, f.consts.planes[(flags >> 3) & 3], sizeof(in.plane));
      memcpy(in.luma, f.consts.planes[0], sizeof(in.luma));
      in.sample_log = g.hbd;
      const int *steps = intra_mode_shader_params[((flags >> 6) & 7) * 7 + std::min((flags >> 28) & 7, 6u)];
      in.steps[0] = steps[0];
      in.steps[1] = steps[1];
      in.edge_filter = f.edge_filter;
      intra_pred_record(in, at);
    }
  }
}

// The lists of a dispatch: a port of intra_dispatch.rs, whose tests hold it against the shader's rule.
struct PredDispatch {
  enum { Lists = 16 };
  uint32_t constants[2 * Lists + 1] = {};
  int lists = 0;
  uint32_t groups = 0;

  bool add(uint32_t first, uint32_t count, int threads_log2) {
    if (lists == Lists) return false;
    constants[2 * lists] = groups | threads_log2 << 16;
    constants[2 * lists + 1] = first;
    constants[2 * Lists] = first + count;
    ++lists;
    groups += ((count << threads_log2) + 63) >> 6;
    return true;
  }
  void finish() {
    for (int i = lists; i < Lists; ++i) {
      constants[2 * i] = 0xffff;
      constants[2 * i + 1] = constants[2 * Lists];
    }
  }
  // The block of a thread; that of those behind a list's last block is the last one.
  uint32_t block_of(uint32_t group, uint32_t lane) const {
    int list = lists - 1;
    while (group < (constants[2 * list] & 0xffff)) --list;
    const uint32_t word = constants[2 * list];
    const uint32_t number = constants[2 * list + 1] + (((group - (word & 0xffff)) * 64 + lane) >> (word >> 16));
    return std::min(number, constants[2 * list + (list + 1 < Lists ? 3 : 2)] - 1);
  }
};

static RunResult run_pred(const Geometry &g, const Frame &f, std::vector<uint8_t> *pool, uint64_t garbage,
                          Coverage *cov) {
  StepLists lists;
  make_step_lists(g, f, &lists);
  const ShaderApi *api = g.hbd ? &intra_pred_hbd_api : &intra_pred_api;
  ShaderBuffers buffers = {};
  buffers.pred_blocks = (const uint8_t *)lists.records.data();
  buffers.pred_blocks_size = lists.records.size() * 4;
  buffers.residuals = f.residuals.data();
  buffers.residuals_size = f.residuals.size();
  buffers.wedge = f.wedge.data();
  buffers.wedge_size = f.wedge.size();
  buffers.frame = pool->data();
  buffers.frame_size = pool->size();
  api->bind(&buffers);
  api->set_common(&f.consts);

  begin_run(g, 0);
  const auto run = [&](PredDispatch *dispatch) {
    dispatch->finish();
    api->set_srt(dispatch->constants);
    for (uint32_t group = 0; group < dispatch->groups; ++group) {
      // Beside a block without neighbours is what blocks of other tiles write, or nothing of the frame at all.
      uint32_t unused[64][2] = {};
      for (uint32_t lane = 0; lane < 64; ++lane) {
        const uint32_t *record = &lists.records[4 * (size_t)dispatch->block_of(group, lane)];
        const uint32_t kind = (record[1] >> 28) & 7;
        const bool copies_block = kind == KindCopy && ((record[2] >> 16) & 1);
        const bool alone = kind == KindAngle ? record[2] >> 31 : ((record[2] >> 3) & 0xfff) == 0 && !copies_block;
        if (!alone) continue;
        const uint32_t pixel = record[0] << 2;
        int p = 2;
        while (pixel < (uint32_t)g.offset[p]) --p;
        unused[lane][0] = g.offset[p] - g.stride[p];
        unused[lane][1] = g.offset[p] + g.stride[p] * g.height[p];
      }
      g_tracker.unused_reads = unused;
      const long races = g_tracker.races_group;
      run_group(api, group, api->threads, &garbage);
      g_tracker.unused_reads = nullptr;
      if (g_tracker.races_group != races && !races) {
        const uint32_t *record = &lists.records[4 * (size_t)dispatch->block_of(group, g_tracker.race_thread)];
        printf("  a block of kind %u with the record %08x %08x %08x %08x, first sample at %u, reads the word at %u,\n"
               "  which a block of the same step writes\n", (record[1] >> 28) & 7, record[0], record[1], record[2], record[3],
               record[0] << 2, g_tracker.race_address);
      }
    }
    if (cov) {
      cov->pred_dispatches++;
      cov->pred_groups += dispatch->groups;
    }
    *dispatch = PredDispatch();
  };
  uint32_t first = 0;
  for (int step = 0; step < lists.steps; ++step) {
    const uint32_t *counts = &lists.counts[(size_t)step * ListCount];
    PredDispatch dispatch;
    for (int list = 0; list < ListCount; ++list) {
      if (!counts[list]) continue;
      const int at = list - SizeLists;  // by size and kind; a filter intra block has a thread group of any size
      const int threads_log2 = list == FilterList ? 6 : 10 - at / Kinds;
      if (!dispatch.add(first, counts[list], threads_log2)) {
        run(&dispatch);
        dispatch.add(first, counts[list], threads_log2);
      }
      first += counts[list];
      if (cov) cov->pred_kinds[list == FilterList ? KindFilter : at % Kinds] += counts[list];
    }
    if (dispatch.lists) run(&dispatch);
    g_tracker.unit++;  // the UAV barrier
  }
  if (cov) cov->pred_steps += lists.steps;
  return end_run();
}

// What is wrong with a run of intra_pred besides its samples, or null.
static const char *pred_problem(const RunResult &r) {
  if (r.sync_errors) return "intra_pred: a group sync was not reached by all threads of a group";
  if (r.memory_races) return "intra_pred has a race in its group memory";
  if (r.plain_barriers) return "intra_pred calls GroupMemoryBarrier(), which makes no thread wait";
  if (r.out_of_bounds) return "intra_pred reads or writes outside its buffers or its group memory";
  if (r.races_group) return "intra_pred reads what another thread group of the same step writes";
  if (r.duplicate_stores) return "intra_pred stores a word of the frame twice";
  return nullptr;
}

// Intra block copy (7.11.3.4 with the bilinear filter, for half a sample, which only chroma has): each size of a block, both
// depths, both planes.
static bool check_block_copy(uint64_t seed) {
  Rng rng = { seed };
  for (int test = 0; test < 400; ++test) {
    const int hbd = test & 1, is_uv = (test >> 1) & 1;
    const int half_x = is_uv && (test & 4), half_y = is_uv && (test & 8);
    const Geometry g = make_geometry(&rng, hbd, 48);
    Frame f;
    make_frame_data(g, &rng, &f);
    const int log_w = rng.below(5 - is_uv), log_h = std::max(0, std::min(4 - is_uv, log_w + rng.below(5) - 2));
    // The copied block lies above the block, wherever that starts in a word.
    const int w = 4 << log_w, h = 4 << log_h;
    const int cols = g.mi_cols >> is_uv, rows = g.mi_rows >> is_uv;
    const int col = rng.below(cols - (1 << log_w) + 1);
    const int row = rows - (1 << log_h) - rng.below(4);
    const int x = 4 * col, y = 4 * row;
    const int src_x = rng.below(cols * 4 - w), src_y = rng.below(std::max(1, y - h - 1));
    const uint32_t dx = (uint16_t)((src_x - x) * 16 + 8 * half_x), dy = (uint16_t)((src_y - y) * 16 + 8 * half_y);
    const uint32_t flags = (uint32_t)log_w | (12u << 6);
    f.blocks.push_back({(uint32_t)col | ((uint32_t)row << 16), flags | (is_uv ? 1u << 3 : 0), flags | (2u << 3),
                        (dx << 16) | dy, is_uv, 8 - log_w - log_h, 0, 0});
    std::vector<uint8_t> actual = f.pixels;
    const RunResult r = run_pred(g, f, &actual, rng.u32(), nullptr);
    std::vector<uint8_t> expected = f.pixels;
    for (int p = is_uv; p <= 2 * is_uv; ++p) {
      const auto at = [&](int col, int row) { return (size_t)g.offset[p] + row * g.stride[p] + (col << hbd); };
      const auto sample = [&](int col, int row) {
        return hbd ? f.pixels[at(col, row)] | (f.pixels[at(col, row) + 1] << 8) : f.pixels[at(col, row)];
      };
      for (int j = 0; j < h; ++j) {
        for (int i = 0; i < w; ++i) {
          const int u = src_x + i, v = src_y + j;
          const int sum = sample(u, v) + sample(u + half_x, v) + sample(u, v + half_y) + sample(u + half_x, v + half_y);
          expected[at(x + i, y + j)] = (uint8_t)((sum + 2) >> 2);
          if (hbd) expected[at(x + i, y + j) + 1] = (uint8_t)((sum + 2) >> 10);
        }
      }
    }
    const char *problem = pred_problem(r);
    if (!problem && actual != expected) problem = "MISMATCH in intra_pred's intra block copy";
    if (problem) {
      printf("intra_check: %s, %d-bit, %s %dx%d at (%d, %d) from (%d, %d), half a sample %d %d\n", problem, hbd ? 10 : 8,
             is_uv ? "chroma" : "luma", w, h, x, y, src_x, src_y, half_x, half_y);
      return false;
    }
  }
  puts("intra_check: intra_pred's intra block copy matches the formula of the specification");
  return true;
}

static bool check_filter_intra_8bit(uint64_t seed) {
  Rng rng = {seed};
  const Geometry g = make_geometry(&rng, 0, 8);
  Frame f;
  make_frame_data(g, &rng, &f);
  // All extrema of the seven inputs to the first 4x2 unit. An 8x8 block
  // also exercises the propagated edges, two banks and residual prefetch.
  const int stride = g.stride[0];
  const int base = g.offset[0] + 4 * (stride + 1);
  const int edge[7] = {base - stride - 1, base - stride, base - stride + 1, base - stride + 2,
                       base - stride + 3, base - 1, base + stride - 1};
  for (uint32_t mode = 0; mode < 5; ++mode) {
    for (uint32_t mask = 0; mask < 128; ++mask) {
      for (int i = 0; i < 7; ++i) f.pixels[edge[i]] = mask & (1u << i) ? 255 : 0;
      const uint32_t flags = 1u | (13u << 6) | (2u << 10) | (2u << 16) | ((mask & 1u) << 5);
      f.blocks = {{1u | (1u << 16), flags, (mode << 4) | 1u, 0, 0, 9, 0, 0}};
      order_records(g, &f);
      std::vector<uint8_t> legacy = f.pixels;
      std::vector<uint8_t> actual = f.pixels;
      run_main(g, f, &legacy, rng.u32(), &intra_main_legacy_api, nullptr, &intra_filter_legacy_api);
      const RunResult r = run_main(g, f, &actual, rng.u32(), &intra_main_api, nullptr);
      if (actual != legacy || r.memory_races || r.out_of_bounds || r.races_group || r.sync_errors ||
          r.plain_barriers || r.duplicate_stores) {
        printf("intra_check: MISMATCH in 8-bit filter intra, tap mode %u, edge mask %u, "
               "races in group memory %ld, duplicate frame word stores %ld\n",
               mode, mask, r.memory_races, r.duplicate_stores);
        return false;
      }
    }
  }
  puts("intra_check: 8-bit filter intra matches for all tap modes and 128 combinations of input endpoints");
  return true;
}

static bool check_intrabc_10bit(uint64_t seed) {
  Rng rng = {seed};
  const Geometry g = make_geometry(&rng, 1, 48);
  Frame f;
  make_frame_data(g, &rng, &f);
  const int x = 32, y = 48;
  const int src_x = 15, src_y = 8;
  // A 4x4 chroma block with a half-sample displacement in both directions.
  const uint32_t dx = (uint16_t)((src_x - x) * 16 + 8);
  const uint32_t dy = (uint16_t)((src_y - y) * 16 + 8);
  const uint32_t position = (x / 4) | ((y / 4) << 16);
  const uint32_t mode = 12u << 6;
  f.blocks.push_back({position, mode | (1u << 3), mode | (2u << 3), (dx << 16) | dy, 1, 8, 0, 0});
  order_records(g, &f);

  std::vector<uint8_t> actual = f.pixels;
  run_main(g, f, &actual, rng.u32(), &intra_main_hbd_api, nullptr);
  for (int p = 1; p < 3; ++p) {
    const auto sample = [&](const std::vector<uint8_t> &frame, int col, int row) {
      const size_t at = g.offset[p] + row * g.stride[p] + col * 2;
      return frame[at] | (frame[at + 1] << 8);
    };
    for (int row = 0; row < 4; ++row) {
      for (int col = 0; col < 4; ++col) {
        const int u = src_x + col, v = src_y + row;
        const int sum = sample(f.pixels, u, v) + sample(f.pixels, u + 1, v) +
                        sample(f.pixels, u, v + 1) + sample(f.pixels, u + 1, v + 1);
        if (sample(actual, x + col, y + row) != ((sum + 2) >> 2)) {
          printf("intra_check: MISMATCH in 10-bit intra block copy, plane %d, sample (%d,%d)\n", p, col, row);
          return false;
        }
      }
    }
  }
  return true;
}

static bool check_single_edge(uint64_t seed, int hbd) {
  Rng rng = {seed};
  const Geometry g = make_geometry(&rng, hbd, 48);
  const ShaderApi *legacy = hbd ? &intra_main_prefetch_hbd_api : &intra_main_prefetch_api;
  const ShaderApi *single_edge = hbd ? &intra_main_single_edge_hbd_api : &intra_main_single_edge_api;
  for (bool from_above : {false, true}) {
    for (bool have_primary : {false, true}) {
      // Raw, upsampled and filtered primary edges. The first group writes
      // the other edge of the 4x4. The top-left corner is outside that group.
      const uint32_t prep[] = {
          0, 1u << (from_above ? 22 : 23), 2u << (from_above ? 24 : 26),
      };
      const int cases = have_primary ? 3 : 2;
      for (int test = 0; test < cases; ++test) {
        Frame f;
        make_frame_data(g, &rng, &f);
        const uint32_t other = from_above ? 8u << 16 : 8;
        const uint32_t pos = 8 | (8u << 16);
        const uint32_t mode = from_above ? 7 : 6;  // D67, D203
        const uint32_t above = from_above ? (have_primary ? 2 : 0) : 1;
        const uint32_t left = from_above ? 1 : (have_primary ? 2 : 0);
        const uint32_t flags = (mode << 6) | (above << 10) | (left << 16) | prep[test] | (3u << 28);
        f.blocks = {{other, 3 | (14u << 6), 0, 0, 0, 2, 0, 0}, {pos, flags, 0, 0, 0, 8, 0, 1}};
        order_records(g, &f);
        auto expected = f.pixels;
        run_main(g, f, &expected, rng.u32(), legacy, nullptr);

        f.blocks.back().iter = have_primary ? 0 : 1;
        order_records(g, &f);
        auto actual = f.pixels;
        const RunResult r = run_main(g, f, &actual, rng.u32(), single_edge, nullptr);
        if (actual != expected || r.races_group || r.memory_races || r.sync_errors || r.out_of_bounds) {
          printf("intra_check: MISMATCH in the prefetching single-edge %d-bit shader, "
                 "from above %d, primary available %d, prep %u, group races %ld\n",
                 hbd ? 10 : 8, from_above, have_primary, prep[test], r.races_group);
          return false;
        }
      }
    }
  }
  return true;
}

static bool check_wave_reductions(uint64_t seed, int hbd) {
  Rng rng = {seed};
  const Geometry g = make_geometry(&rng, hbd, 48);
  const ShaderApi *legacy_api = hbd ? &intra_main_hbd_legacy_api : &intra_main_legacy_api;
  const ShaderApi *main_api = hbd ? &intra_main_hbd_api : &intra_main_api;
  const struct {
    const char *name;
    uint32_t log_w, log_h, blocks;
    bool cfl;
    bool above, left;
  } cases[] = {
    {"64x64 DC", 4, 4, 1, false, true, true},
    {"64x64 DC with above only", 4, 4, 1, false, true, false},
    {"64x64 DC with left only", 4, 4, 1, false, false, true},
    {"64x64 DC without edges", 4, 4, 1, false, false, false},
    {"32x32 CFL", 3, 3, 1, true, true, true},
    {"four 16x16 CFL blocks", 2, 2, 4, true, true, true},
    {"16x8 CFL in a partial wave", 2, 1, 1, true, true, true},
  };
  for (const auto &c : cases) {
    Frame f;
    make_frame_data(g, &rng, &f);
    const uint32_t mode = c.cfl ? (1u << 3) | (15u << 6) | (28u << 22) : 14u << 6;
    const uint32_t flags = c.log_w | mode | ((uint32_t)c.above << (10 + c.log_w)) |
                           ((uint32_t)c.left << (16 + c.log_h));
    const uint32_t limits = (g.mi_cols * 4) | ((g.mi_rows * 4) << 16);
    const int bucket = 8 - (int)(c.log_w + c.log_h);
    for (uint32_t i = 0; i < c.blocks; ++i) {
      const uint32_t pos = (8 + 8 * (i & 1)) | ((8 + 8 * (i >> 1)) << 16);
      f.blocks.push_back({pos, flags, 0, limits, 0, bucket, 0, 0});
    }
    order_records(g, &f);

    std::vector<uint8_t> legacy = f.pixels;
    run_main(g, f, &legacy, rng.u32(), legacy_api, nullptr);
    for (WaveLayout layout : wave_layouts) {
      wave_layout = layout;
      wave_sums = 0;
      std::vector<uint8_t> actual = f.pixels;
      const RunResult r = run_main(g, f, &actual, rng.u32(), main_api, nullptr);
      if (actual != legacy || r.memory_races || r.out_of_bounds || r.races_group || r.sync_errors) {
        printf("intra_check: MISMATCH in wave reduction for %d-bit %s, %d lanes%s, races in group memory %ld\n",
               8 + 2 * hbd, c.name, layout.lanes, layout.interleaved ? ", interleaved" : "", r.memory_races);
        return false;
      }
      const bool expect_waves = layout.lanes >= 32 && !layout.interleaved && (c.cfl || c.above || c.left);
      if (expect_waves && !wave_sums) {
        printf("intra_check: wave reduction did not exercise waves for %d-bit %s, %d lanes\n",
               8 + 2 * hbd, c.name, layout.lanes);
        return false;
      }
      if (!expect_waves && wave_sums) {
        printf("intra_check: MISMATCH in wave reduction participation for %d-bit %s, %d lanes%s\n",
               8 + 2 * hbd, c.name, layout.lanes, layout.interleaved ? ", interleaved" : "");
        return false;
      }
    }
  }
  wave_layout = wave_layouts[0];
  printf("intra_check: %d-bit DC and CFL reductions match with 4, 32 and 64 lanes, including interleaved waves\n",
         8 + 2 * hbd);
  return true;
}

struct Schedule {
  std::vector<uint32_t> gpu;  // cell map, then region list
  std::vector<uint32_t> regions;
  volatile long list_count;
  IntraV2Sched sched;
};

static void make_schedule(const Geometry &g, Schedule *s) {
  const size_t cells = (size_t)g.cells_y + g.cells_uv;
  s->gpu.assign(4 * cells, 0);
  s->regions.assign(2 * (size_t)g.regions, 0);
  s->list_count = 0;
  s->sched.cells = s->gpu.data();
  s->sched.regions = s->regions.data();
  s->sched.list = (uint64_t *)(s->gpu.data() + 2 * cells);
  s->sched.list_count = &s->list_count;
  s->sched.map_stride = g.pad_cols;
  s->sched.map_uv_offset = g.cells_y;
  s->sched.regions_stride = g.pad_cols >> 4;
  s->sched.stamp = 0;
}

// The intra loop of av1_prediction_run_all() with -intrav2.
static RunResult run_v2(const Geometry &g, const Frame &f, Schedule *s, std::vector<uint8_t> *pool, uint64_t garbage,
                        Coverage *cov) {
  const ShaderApi *api = g.hbd ? &intra_v2_hbd_api : &intra_v2_api;
  const size_t cells = (size_t)g.cells_y + g.cells_uv;
  ShaderBuffers buffers = {};
  buffers.pred_blocks = (const uint8_t *)f.records2.data();
  buffers.pred_blocks_size = f.records2.size() * 4;
  buffers.residuals = f.residuals.data();
  buffers.residuals_size = f.residuals.size();
  buffers.wedge = f.wedge.data();
  buffers.wedge_size = f.wedge.size();
  buffers.sched = (const uint8_t *)s->gpu.data();
  buffers.sched_size = s->gpu.size() * 4;
  buffers.block_map = (const uint8_t *)f.block_map2.data();
  buffers.block_map_size = f.block_map2.size() * 4;
  buffers.frame = pool->data();
  buffers.frame_size = pool->size();
  api->bind(&buffers);
  api->set_common(&f.consts);

  begin_run(g, 1);
  const int count = (int)s->list_count;
  intra_v2_sort(s->sched.list, count);
  IntraV2Dispatch d;
  for (int first = 0; intra_v2_next_dispatch(s->sched.list, count, first, &d); first += d.count) {
    const uint32_t srt[8] = { (uint32_t)(8 * (cells + d.first)), d.step, d.passes, s->sched.stamp,
                              (uint32_t)s->sched.map_stride, (uint32_t)s->sched.map_uv_offset, 0, 0 };
    api->set_srt(srt);
    for (int group = 0; group < d.count; ++group) run_group(api, (uint32_t)group, 384, &garbage);
    if (cov) {
      cov->v2_dispatches++;
      cov->v2_groups += d.count;
      cov->v2_group_passes += (long)d.count * d.passes;
      cov->v2_max_passes = std::max(cov->v2_max_passes, (long)d.passes);
      cov->v2_steps += d.last_of_step;
    }
    if (d.last_of_step) g_tracker.unit++;  // the UAV barrier
  }
  return end_run();
}

// ---------------------------------------------------------------------------

static void describe(const Geometry &g, const Frame &f, const Schedule &s, size_t byte) {
  for (int p = 0; p < 3; ++p) {
    const size_t begin = (size_t)g.offset[p];
    const size_t end = begin + (size_t)g.stride[p] * g.height[p];
    if (byte < begin || byte >= end) continue;
    const int x = (int)((byte - begin) % g.stride[p]) >> g.hbd;
    const int y = (int)((byte - begin) / g.stride[p]);
    printf("    plane %d, pixel (%d, %d)\n", p, x, y);
    for (const Block &b : f.blocks) {
      if (b.is_uv != (p > 0)) continue;
      const int bx = b.x & 0xffff;
      const int by = b.x >> 16;
      const int wl = b.y & 7;
      const int hl = b.bucket == 9 ? (int)(b.z & 3) : 8 - b.bucket - wl;
      if ((x >> 2) < bx || (x >> 2) >= bx + (1 << wl) || (y >> 2) < by || (y >> 2) >= by + (1 << hl)) continue;
      const uint32_t word = p == 2 ? b.y2 : b.y;
      const size_t cell = b.is_uv ? (size_t)g.cells_y + bx + (size_t)by * (g.pad_cols >> 1) : bx + (size_t)by * g.pad_cols;
      printf("    block at cell (%d, %d), %dx%d, mode %u angle %u, above %u left %u, up %u filt %u/%u, type %d,\n"
             "    record %08x %08x %08x, iteration %d, step %u pass %u, tile %d\n",
             bx, by, 4 << wl, 4 << hl, (word >> 6) & 15, (word >> 28) & 7, (word >> 10) & 63, (word >> 16) & 63,
             (word >> 22) & 3, (word >> 24) & 3, (word >> 26) & 3, b.bucket, b.x, word, b.z, b.iter,
             s.gpu[2 * cell + 1] & 0xffff, (s.gpu[2 * cell + 1] >> 16) & 255, b.tile);
      return;
    }
    printf("    (no intra block there)\n");
    return;
  }
  printf("    byte %zu is outside the planes\n", byte);
}

// The first byte of a sample in the frame that differs: of the planes over the frame's size, MiCols *
// MI_SIZE by MiRows * MI_SIZE at full resolution (AV1 7.11.2: maxX and maxY), and not right of it or
// below. a.size() if there is none.
static size_t first_difference_in_frame(const Geometry &g, const std::vector<uint8_t> &a,
                                        const std::vector<uint8_t> &b) {
  const int bytes = 1 + g.hbd;
  for (int p = 0; p < 3; ++p) {
    const int width = (g.mi_cols * 4) >> (p > 0);
    const int height = (g.mi_rows * 4) >> (p > 0);
    for (int y = 0; y < height; ++y) {
      const size_t row = (size_t)g.offset[p] + (size_t)y * g.stride[p];
      for (size_t i = row; i < row + (size_t)width * bytes; ++i) {
        if (a[i] != b[i]) return i;
      }
    }
  }
  return a.size();
}

static size_t first_difference(const std::vector<uint8_t> &a, const std::vector<uint8_t> &b) {
  for (size_t i = 0; i < a.size(); ++i) {
    if (a[i] != b[i]) return i;
  }
  return a.size();
}

int main(int argc, char **argv) {
  int layouts = 120;
  uint64_t seed = 20261111;
  int verbose = 0;
  for (int i = 1; i < argc; ++i) {
    if (!strcmp(argv[i], "--layouts") && i + 1 < argc) {
      layouts = atoi(argv[++i]);
    } else if (!strcmp(argv[i], "--seed") && i + 1 < argc) {
      seed = strtoull(argv[++i], nullptr, 10);
    } else if (!strcmp(argv[i], "-v")) {
      verbose = 1;
    } else {
      fprintf(stderr, "usage: intra_check [--layouts N] [--seed S] [-v]\n");
      return 2;
    }
  }

  if (!check_block_copy(seed) || !check_filter_intra_8bit(seed) || !check_intrabc_10bit(seed) ||
      !check_single_edge(seed, 0) || !check_single_edge(seed, 1) ||
      !check_wave_reductions(seed, 0) || !check_wave_reductions(seed, 1)) return 1;

  int failures = 0;
  long original_races = 0;
  for (int hbd = 0; hbd < 2; ++hbd) {
    const ShaderApi *legacy_api = hbd ? &intra_main_hbd_legacy_api : &intra_main_legacy_api;
    const ShaderApi *main_api = hbd ? &intra_main_hbd_api : &intra_main_api;
    Coverage cov = {};
    Rng rng = { seed + (uint64_t)hbd * 7919 };
    for (int layout = 0; layout < layouts && failures < 5; ++layout) {
      // Every fourth layout is the one of the right frame edge (make_geometry, Generator::edge_layout_).
      const bool edge_layout = layout % 4 == 0;
      const Geometry g = make_geometry(&rng, hbd, 0, edge_layout);
      Schedule schedule;
      make_schedule(g, &schedule);
      // Three frames share the schedule buffers, like the frames of a
      // decoder: the entries of earlier frames stay behind with an old stamp.
      if (layout % 4 == 0) schedule.sched.stamp = 253;
      for (int n = 0; n < 3 && failures < 5; ++n) {
        if (intra_v2_next_stamp(&schedule.sched.stamp)) {
          std::fill(schedule.gpu.begin(), schedule.gpu.end(), 0);
          std::fill(schedule.regions.begin(), schedule.regions.end(), 0);
        }
        schedule.list_count = 0;
        Frame f;
        make_frame_data(g, &rng, &f);
        Generator gen(g, &rng, &schedule.sched, &cov, &f);
        gen.edge_layout_ = edge_layout;
        // A key frame, then frames with less and less intra.
        static const int intra_percent[3] = { 100, 45, 12 };
        gen.run(intra_percent[n], rng.below(3) * 20, 15 + rng.below(4) * 20);
        order_records(g, &f);
        cov.frames++;
        if (g.tiles.size() > 1) cov.multi_tile++;

        std::vector<uint8_t> legacy = f.pixels;
        std::vector<uint8_t> optimized = f.pixels;
        std::vector<uint8_t> v2 = f.pixels;
        std::vector<uint8_t> expected = f.pixels;
        run_spec(g, f, &expected);
        const RunResult r1 = run_main(g, f, &legacy, rng.u32(), legacy_api, &cov,
                                      hbd ? nullptr : &intra_filter_legacy_api);
        wave_layout = wave_layouts[(layout * 3 + n) % (sizeof(wave_layouts) / sizeof(wave_layouts[0]))];
        const RunResult r1b = run_main(g, f, &optimized, rng.u32(), main_api, nullptr);
        const RunResult r2 = run_v2(g, f, &schedule, &v2, rng.u32(), &cov);
        auto prefetch = f.pixels;
        const RunResult rp = run_main(g, f, &prefetch, rng.state,
                                      hbd ? &intra_main_single_edge_hbd_api : &intra_main_single_edge_api, nullptr);
        // The prefetching shader with twice the specification's count of edge samples of the row above
        // (run.sh), which the layouts have to tell from it, inside the frame too.
        auto other_count = f.pixels;
        const RunResult rc = run_main(g, f, &other_count, rng.state,
                      hbd ? &intra_main_prefetch_double_hbd_api : &intra_main_prefetch_double_api, nullptr);
        if (other_count != prefetch) cov.double_count_frames++;
        if (first_difference_in_frame(g, prefetch, other_count) < prefetch.size()) cov.double_count_in_frame++;
        auto predicted = f.pixels;
        const RunResult rl = run_pred(g, f, &predicted, rng.state, &cov);
        original_races += r1.races_group;

        const char *problem = nullptr;
        size_t at = legacy.size();
        if (legacy != expected) {
          problem = "MISMATCH between the legacy path and the text of the specification";
          at = first_difference(legacy, expected);
        } else if (legacy != optimized) {
          problem = "MISMATCH between the legacy and optimized intra kernels";
          at = first_difference(legacy, optimized);
        } else if (legacy != v2) {
          problem = "MISMATCH between the legacy path and intra_v2";
          at = first_difference(legacy, v2);
        } else if (r1.sync_errors || r1b.sync_errors || r2.sync_errors) {
          problem = "a group sync was not reached by all threads of a group";
        } else if (r1.memory_races || r1b.memory_races) {
          problem = "an intra main kernel has a group memory error";
        } else if (r2.memory_races) {
          problem = "intra_v2 has a race in its group memory";
        } else if (r1.plain_barriers || r1b.plain_barriers || r2.plain_barriers) {
          problem = "a shader calls GroupMemoryBarrier(), which makes no thread wait";
        } else if (r1b.out_of_bounds || r2.out_of_bounds) {
          problem = "the optimized path or intra_v2 reads or writes outside its buffers";
        } else if (r1b.duplicate_stores) {
          problem = "duplicate frame word stores in 8-bit filter intra";
        } else if (r2.races_group) {
          problem = "intra_v2 reads what another thread group of the same step wrote";
        } else if (r2.races_thread) {
          problem = "intra_v2 reads what another thread wrote in the same pass";
        } else if (pred_problem(rl)) {
          problem = pred_problem(rl);
        } else if (legacy != predicted) {
          problem = "MISMATCH between the legacy path and intra_pred";
          at = first_difference(legacy, predicted);
        } else if (legacy != prefetch) {
          problem = hbd ? "MISMATCH in the prefetching 10-bit shaders" : "MISMATCH in the prefetching 8-bit shaders";
          at = first_difference(legacy, prefetch);
        } else if (rp.memory_races || rp.sync_errors || rp.out_of_bounds || rp.plain_barriers) {
          problem = "invalid group memory access or sync in the prefetching shaders";
        } else if (rc.memory_races || rc.sync_errors || rc.out_of_bounds || rc.plain_barriers) {
          problem = "invalid group memory access or sync in the shader with twice the edge sample count";
        }
        if (verbose || problem) {
          printf("%s layout %d frame %d: %dx%d, %zu tile(s), sb %d, %zu blocks, %d iterations -> %ld region entries\n",
                 hbd ? "10-bit" : "8-bit", layout, n, g.mi_cols * 4, g.mi_rows * 4, g.tiles.size(), 4 << g.sb_log,
                 f.blocks.size(), f.iterations, (long)schedule.list_count);
        }
        if (problem) {
          ++failures;
          printf("  %s\n", problem);
          if (at < legacy.size()) describe(g, f, schedule, at);
          printf("  out of bounds %ld/%ld/%ld, group races %ld/%ld/%ld, sync errors %ld/%ld/%ld\n",
                 r1.out_of_bounds, r1b.out_of_bounds, r2.out_of_bounds, r1.races_group, r1b.races_group, r2.races_group,
                 r1.sync_errors, r1b.sync_errors, r2.sync_errors);
          printf("  races in group memory %ld/%ld/%ld (legacy, optimized, intra_v2)\n", r1.memory_races,
                 r1b.memory_races, r2.memory_races);
        }
      }
    }

    printf("%s: %ld frames (%ld with several tiles), %ld transform blocks\n", hbd ? "10-bit" : "8-bit", cov.frames,
           cov.multi_tile, cov.blocks);
    static const char *const names[16] = { "V",      "H",        "D45",      "D135",  "D113", "D157", "D203", "D67",
                                           "SMOOTH", "SMOOTH_V", "SMOOTH_H", "PAETH", "-",    "FILTER", "DC",  "CFL" };
    printf("  luma modes:  ");
    for (int m = 0; m < 16; ++m) {
      if (cov.luma_mode[m]) printf(" %s %ld", names[m], cov.luma_mode[m]);
    }
    printf("\n  chroma modes:");
    for (int m = 0; m < 16; ++m) {
      if (cov.chroma_mode[m]) printf(" %s %ld", names[m], cov.chroma_mode[m]);
    }
    printf("\n  by size (4096 pixels down to 16, then filter intra):");
    for (int k = 0; k < 10; ++k) printf(" %ld", cov.sizes[k]);
    printf("\n  inter-intra %ld, with residual %ld, top-right %ld, bottom-left %ld, edge filter %ld, upsampling %ld,\n"
           "  blocks cut by the frame edge %ld\n",
           cov.inter_intra, cov.residual, cov.top_right, cov.bottom_left, cov.edge_filter, cov.upsample, cov.clipped);
    printf("  zone 2 blocks with strength 3 whose row above crosses maxX %ld; frames where twice the edge sample\n"
           "  count gives other samples %ld, inside the frame %ld\n",
           cov.partial_above, cov.double_count_frames, cov.double_count_in_frame);
    if (!cov.partial_above || !cov.double_count_in_frame) {
      printf("  no layout reached a row above that the two edge sample counts filter differently\n");
      ++failures;
    }
    printf("  original: %ld iterations (UAV barriers), %ld dispatches, %ld thread groups\n", cov.v1_iterations,
           cov.v1_dispatches, cov.v1_groups);
    printf("  intra_pred: %ld steps, %ld dispatches, %ld thread groups; blocks: copies %ld, DC %ld, CFL %ld, smooth %ld, "
           "Paeth %ld, angles %ld, filter %ld\n", cov.pred_steps, cov.pred_dispatches, cov.pred_groups, cov.pred_kinds[0],
           cov.pred_kinds[1], cov.pred_kinds[2], cov.pred_kinds[3], cov.pred_kinds[4], cov.pred_kinds[5],
           cov.pred_kinds[6]);
    printf("  intra_v2: %ld steps (UAV barriers), %ld dispatches, %ld thread groups, %.1f passes per group, at most %ld\n",
           cov.v2_steps, cov.v2_dispatches, cov.v2_groups,
           cov.v2_groups ? (double)cov.v2_group_passes / (double)cov.v2_groups : 0.0, cov.v2_max_passes);
  }
  if (original_races) printf("note: %ld order-dependent reads between thread groups in the original path\n", original_races);
  printf("group memory: %ld group syncs%s\n", g_total_group_syncs,
         failures ? "" : ", no race, every group sync reached by all threads, no plain group memory barrier");
  if (failures) {
    printf("intra_check: FAILED\n");
    return 1;
  }
  printf("intra_check: the outputs of the conservative and prefetching shaders, of intra_v2 and of the specification's "
         "text are identical on every frame\n");
  return 0;
}
