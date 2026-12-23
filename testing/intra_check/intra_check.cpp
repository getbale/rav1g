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
#include "layouts.h"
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
