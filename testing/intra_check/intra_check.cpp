/*
 * Runs the decoder's intra prediction shader, intra_pred.hlsl for 8 bits and intra_pred_hbd.hlsl for 10, as C++ on
 * generated frames, and compares the whole frame buffer byte for byte with what the text of the specification gives
 * (spec_intra.h).
 *
 * What is real: the shader's code with the function that makes a block's record (intra_record.h), converted by run.sh, and
 * the lookup tables, which run.sh takes from the decoder's sources. What is modelled here: what the host and
 * gen_pred_blocks.hlsl find out about a block (layouts.h), its lists (StepLists), the dispatch of a step (a port of
 * intra_dispatch.rs), and the GPU itself.
 *
 * A thread group is emulated with one fiber per thread (testing/common/group_sched.h):
 *   - a group sync blocks a thread until all threads of the group are there;
 *   - between two group syncs every thread runs alone, from the one to the other, and the threads take their turns in an
 *     order drawn anew at every sync. A plain GroupMemoryBarrier() makes no thread wait, here as on a GPU. So a shader
 *     passes only if it does not depend on how the threads of a group are interleaved: not on lockstep execution of a
 *     wave, nor on any order;
 *   - the group memory records its readers and writers: a thread that reads what another thread wrote since the last group
 *     sync, or changes what another read or wrote since then, is a race, and fails the check;
 *   - the group memory starts as garbage, different in every run.
 * Thread groups run one after the other, so the frame buffer is watched for reads that would depend on the order of the
 * groups of a step on a GPU, and for words that are written twice in a step (AccessTracker in hlsl_shim.h).
 */
#define GROUP_SCHED_IMPLEMENTATION
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <algorithm>
#include <vector>

#include "hlsl_shim.h"
#include "layouts.h"
#include "shader_api.h"
#include "spec_intra.h"
#include "tables.gen.h"

long g_out_of_bounds = 0;
AccessTracker g_tracker;

// ---------------------------------------------------------------------------
// The lists of a step and its dispatches
// ---------------------------------------------------------------------------

// INTRA_* of intra_record.h. Filter intra has one list a step, for blocks of all sizes, and it is the first one.
enum { KindCopy, KindDc, KindCfl, KindSmooth, KindPaeth, KindAngle, SizedKinds, KindFilter = SizedKinds };
enum { FilterList, SizeLists, ListCount = SizeLists + 9 * SizedKinds };  // types.rs

// blocks.rs: intra_kind()
static int kind_of(uint32_t flags) {
  const int mode = (flags >> 6) & 15;
  const int delta = ((flags >> 28) & 7) - 3;
  if (mode == 13) return KindFilter;
  if (mode == 12 || (mode <= 1 && delta == 0)) return KindCopy;
  if (mode < 8) return KindAngle;
  return mode == 14 ? KindDc : mode == 15 ? KindCfl : mode == 11 ? KindPaeth : KindSmooth;
}

struct StepLists {
  int steps = 0;
  std::vector<uint32_t> records;  // in the order of the lists: by step, size and kind
  std::vector<uint32_t> counts;   // the blocks of each list
};

static void make_record(const Geometry &g, const Frame &f, const Block &b, uint32_t flags, uint32_t *record) {
  RecordInput in = {};
  in.place = b.place;
  in.flags = flags;
  in.info = b.info;
  in.height_log = b.bucket == FilterBucket ? b.info & 3 : 8 - b.bucket - (flags & 7);
  memcpy(in.plane, f.consts.planes[(flags >> 3) & 3], sizeof(in.plane));
  memcpy(in.luma, f.consts.planes[0], sizeof(in.luma));
  in.sample_log = g.hbd;
  const int *steps = intra_mode_shader_params[((flags >> 6) & 7) * 7 + std::min((flags >> 28) & 7, 6u)];
  in.steps[0] = steps[0];
  in.steps[1] = steps[1];
  in.edge_filter = f.edge_filter;
  intra_pred_record(in, record);
  if (((record[1] >> 28) & 7) != (uint32_t)kind_of(flags)) {
    printf("intra_check: a block with the flags %08x is of kind %u in its record and of kind %d in the lists\n", flags,
           (record[1] >> 28) & 7, kind_of(flags));
    exit(1);
  }
}

static StepLists make_step_lists(const Geometry &g, const Frame &f) {
  StepLists lists;
  for (const Block &b : f.blocks) lists.steps = std::max(lists.steps, b.step + 1);
  lists.counts.assign((size_t)lists.steps * ListCount, 0);
  const auto list_of = [](const Block &b) {
    return (size_t)b.step * ListCount +
           (b.bucket == FilterBucket ? FilterList : SizeLists + b.bucket * SizedKinds + kind_of(b.flags));
  };
  for (const Block &b : f.blocks) lists.counts[list_of(b)] += 1 + b.is_uv;
  std::vector<uint32_t> next(lists.counts.size());
  uint32_t total = 0;
  for (size_t i = 0; i < next.size(); ++i) {
    next[i] = total;
    total += lists.counts[i];
  }
  lists.records.assign((size_t)total * 4 + 4, 0);
  for (const Block &b : f.blocks) {
    for (int k = 0; k <= b.is_uv; ++k)
      make_record(g, f, b, k ? b.flags_v : b.flags, &lists.records[4 * (size_t)next[list_of(b)]++]);
  }
  return lists;
}

// The lists of a dispatch: a port of intra_dispatch.rs, whose tests hold it against the shader's rule.
struct Dispatch {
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

// ---------------------------------------------------------------------------
// The shader on a frame
// ---------------------------------------------------------------------------

enum { kThreads = 64 };

struct GroupContext {
  const ShaderApi *api;
  uint32_t group;
};

static void thread_body(int thread, void *context) {
  const GroupContext *c = (const GroupContext *)context;
  c->api->run(c->group, (uint32_t)thread);
}

// Runs a dispatch. The order of the threads between two group syncs is drawn from the same generator as the garbage in the
// group memory.
static void run_dispatch(const Geometry &g, const ShaderApi *api, const Dispatch &dispatch,
                         const std::vector<uint32_t> &records, uint64_t *garbage) {
  api->set_step(dispatch.constants);
  const auto record_of = [&](uint32_t group, uint32_t lane) { return &records[4 * (size_t)dispatch.block_of(group, lane)]; };
  for (uint32_t group = 0; group < dispatch.groups; ++group) {
    // Beside a block without neighbours is what blocks of other tiles write, or nothing of the frame at all.
    uint32_t unused[kThreads][2] = {};
    for (uint32_t lane = 0; lane < kThreads; ++lane) {
      const uint32_t *record = record_of(group, lane);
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
    g_tracker.group++;
    const long races = g_tracker.races;
    GroupContext context = { api, group };
    api->scramble(garbage);
    gs_run_group(kThreads, thread_body, &context, garbage);
    g_tracker.unused_reads = nullptr;
    if (g_tracker.races != races && !races) {
      const uint32_t *record = record_of(group, g_tracker.race_thread);
      printf("  a block of kind %u with the record %08x %08x %08x %08x, first sample at %u, reads the word at %u,\n"
             "  which a block of the same step writes\n", (record[1] >> 28) & 7, record[0], record[1], record[2], record[3],
             record[0] << 2, g_tracker.race_address);
    }
  }
}

static long g_total_group_syncs = 0;

// What was wrong with the last run of the shader besides its samples, or null.
static const char *problem_of_run() {
  if (gs_state.runaway_groups) return "a thread group does not end";
  if (gs_state.sync_errors) return "a group sync was not reached by all threads of a group";
  if (gs_state.races) return "a race in the group memory";
  if (gs_state.plain_barriers) return "a GroupMemoryBarrier(), which makes no thread wait";
  if (g_out_of_bounds || gs_state.out_of_bounds) return "an access outside a buffer or the group memory";
  if (g_tracker.races) return "a read of what another thread group of the same step writes";
  if (g_tracker.duplicate_stores) return "a word of the frame stored twice in a step";
  return nullptr;
}

// The intra loop of prediction_run_all(). Returns problem_of_run().
static const char *run_shader(const Geometry &g, const Frame &f, std::vector<uint8_t> *pool, uint64_t garbage,
                              Coverage *cov) {
  const StepLists lists = make_step_lists(g, f);
  const ShaderApi *api = g.hbd ? &intra_pred_hbd_api : &intra_pred_api;
  const ShaderApi *filter_api = g.hbd ? &intra_filter_hbd_api : &intra_filter_api;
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
  filter_api->bind(&buffers);
  filter_api->set_common(&f.consts);

  static std::vector<uint32_t> tags[2];
  for (std::vector<uint32_t> &tag : tags) tag.assign(g.pool_size / 4 + 1, 0);
  g_tracker = AccessTracker();
  g_tracker.w_unit = tags[0].data();
  g_tracker.w_group = tags[1].data();
  g_out_of_bounds = 0;
  gs_reset_report();
  gs_state.shader = "intra_pred_hbd.hlsl";

  uint32_t first = 0;
  for (int step = 0; step < lists.steps; ++step) {
    const uint32_t *counts = &lists.counts[(size_t)step * ListCount];
    Dispatch dispatch;
    const ShaderApi *step_api = api;
    const auto run = [&] {
      dispatch.finish();
      run_dispatch(g, step_api, dispatch, lists.records, &garbage);
      cov->dispatches++;
      cov->groups += dispatch.groups;
      dispatch = Dispatch();
    };
    for (int list = 0; list < ListCount; ++list) {
      if (!counts[list]) continue;
      if (list == FilterList) {
        step_api = filter_api;
        dispatch.add(first, counts[list], 6);
        run();
        step_api = api;
        first += counts[list];
        cov->kinds[KindFilter] += counts[list];
        continue;
      }
      const int at = list - SizeLists;  // by size and kind
      const int threads_log2 = 10 - at / SizedKinds;
      if (!dispatch.add(first, counts[list], threads_log2)) {
        run();
        dispatch.add(first, counts[list], threads_log2);
      }
      first += counts[list];
      cov->kinds[at % SizedKinds] += counts[list];
    }
    if (dispatch.lists) run();
    g_tracker.unit++;  // the UAV barrier
  }
  cov->steps += lists.steps;
  g_total_group_syncs += gs_state.group_syncs;
  if (gs_state.races) gs_print_races("    ");
  return problem_of_run();
}

// ---------------------------------------------------------------------------
// Against the text
// ---------------------------------------------------------------------------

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

static const char *const kMismatch = "MISMATCH between intra_pred and the text of the specification";

// What is wrong with the shader on this frame, or null. *at: the first byte that differs, if that is it.
static const char *compare_frame(const Geometry &g, const Frame &f, uint64_t garbage, Coverage *cov, size_t *at) {
  std::vector<uint8_t> expected = f.pixels;
  run_spec(g, f, &expected);
  std::vector<uint8_t> actual = f.pixels;
  *at = actual.size();
  const char *problem = run_shader(g, f, &actual, garbage, cov);
  if (problem || actual == expected) return problem;
  *at = std::mismatch(actual.begin(), actual.end(), expected.begin()).first - actual.begin();
  return kMismatch;
}

// The block of a byte that differs.
static void describe(const Geometry &g, const Frame &f, size_t byte) {
  int p = 2;
  while (p >= 0 && byte < (size_t)g.offset[p]) --p;
  if (p < 0 || byte >= (size_t)g.offset[p] + (size_t)g.stride[p] * g.height[p]) {
    printf("    byte %zu is outside the planes\n", byte);
    return;
  }
  const int x = (int)((byte - g.offset[p]) % g.stride[p]) >> g.hbd;
  const int y = (int)((byte - g.offset[p]) / g.stride[p]);
  printf("    plane %d, pixel (%d, %d)\n", p, x, y);
  for (const Block &b : f.blocks) {
    if (b.is_uv != (p > 0)) continue;
    const int bx = b.place & 0xffff;
    const int by = b.place >> 16;
    const int wl = b.flags & 7;
    const int hl = b.bucket == FilterBucket ? (int)(b.info & 3) : 8 - b.bucket - wl;
    if ((x >> 2) < bx || (x >> 2) >= bx + (1 << wl) || (y >> 2) < by || (y >> 2) >= by + (1 << hl)) continue;
    const uint32_t flags = p == 2 ? b.flags_v : b.flags;
    printf("    block at (%d, %d), %dx%d, mode %u angle %u, above %u left %u, up %u filter %u/%u, kind %d, step %d,\n"
           "    flags %08x, info %08x\n",
           4 * bx, 4 * by, 4 << wl, 4 << hl, (flags >> 6) & 15, (flags >> 28) & 7, (flags >> 10) & 63, (flags >> 16) & 63,
           (flags >> 22) & 3, (flags >> 24) & 3, (flags >> 26) & 3, kind_of(flags), b.step, flags, b.info);
    return;
  }
  printf("    (no intra block there)\n");
}

// ---------------------------------------------------------------------------
// Cases of their own
// ---------------------------------------------------------------------------

// Intra block copy (7.11.3.4 with the bilinear filter, for half a sample, which only chroma has): each size of a block, luma
// and chroma.
static bool check_block_copy(uint64_t seed, int hbd) {
  Rng rng = { seed };
  Coverage cov = {};
  for (int test = 0; test < 200; ++test) {
    const int is_uv = test & 1;
    const int half_x = is_uv && (test & 2), half_y = is_uv && (test & 4);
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
                        (dx << 16) | dy, is_uv, 8 - log_w - log_h, 0});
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
    std::vector<uint8_t> actual = f.pixels;
    const char *problem = run_shader(g, f, &actual, rng.u32(), &cov);
    if (!problem && actual != expected) problem = "MISMATCH in intra_pred's intra block copy";
    if (problem) {
      printf("intra_check: %s, %d-bit, %s %dx%d at (%d, %d) from (%d, %d), half a sample %d %d\n", problem, hbd ? 10 : 8,
             is_uv ? "chroma" : "luma", w, h, x, y, src_x, src_y, half_x, half_y);
      return false;
    }
  }
  printf("%d-bit: intra block copy matches the formula of the specification\n", hbd ? 10 : 8);
  return true;
}

// All extremes of the seven samples the first unit of 4x2 is filtered from (7.11.2.3), for each of the five filters, in a
// block of 8x8, whose other units go on from there.
static bool check_filter_extremes(uint64_t seed, int hbd) {
  Rng rng = { seed };
  Coverage cov = {};
  const Geometry g = make_geometry(&rng, hbd, 8);
  Frame f;
  make_frame_data(g, &rng, &f);
  static const int inputs[7][2] = { { 3, 3 }, { 4, 3 }, { 5, 3 }, { 6, 3 }, { 7, 3 }, { 3, 4 }, { 3, 5 } };
  for (int filter = 0; filter < 5; ++filter) {
    for (int mask = 0; mask < 128; ++mask) {
      for (int i = 0; i < 7; ++i) {
        uint8_t *sample = &f.pixels[(size_t)g.offset[0] + inputs[i][1] * g.stride[0] + (inputs[i][0] << hbd)];
        sample[0] = (mask >> i) & 1 ? 255 : 0;
        if (hbd) sample[1] = (mask >> i) & 1 ? 3 : 0;
      }
      const int coded = mask & 1;
      Block b = {};
      b.place = 1 | (1 << 16);
      b.flags = 1 | (coded << 5) | (13 << 6) | (2 << 10) | (2 << 16);
      b.info = 1 | (filter << 4);
      b.bucket = FilterBucket;
      spec::Block &t = b.text[0];
      t.x = t.y = 4;
      t.log2W = t.log2H = 3;
      t.haveLeft = t.haveAbove = 1;
      t.use_filter_intra = 1;
      t.filter_intra_mode = filter;
      t.residual_stride = g.res_stride[0];
      if (coded) t.Residual = &f.residuals[(size_t)g.res_offset[0] + 4 * g.res_stride[0] + 2 * 4];
      f.blocks = { b };
      size_t at;
      if (const char *problem = compare_frame(g, f, rng.u32(), &cov, &at)) {
        printf("intra_check: %s, %d-bit filter intra, filter %d, samples %02x\n", problem, hbd ? 10 : 8, filter, mask);
        return false;
      }
    }
  }
  printf("%d-bit: filter intra matches for all filters and extremes of its samples\n", hbd ? 10 : 8);
  return true;
}

// ---------------------------------------------------------------------------
// Whole frames
// ---------------------------------------------------------------------------

// Prints what the frames had in them. Returns whether any of what they must have is missing.
static bool print_coverage(int hbd, const Coverage &cov) {
  printf("%s: %ld frames (%ld with several tiles), %ld transform blocks\n", hbd ? "10-bit" : "8-bit", cov.frames,
         cov.multi_tile, cov.blocks);
  static const char *const modes[16] = { "V",      "H",        "D45",      "D135",  "D113", "D157",   "D203", "D67",
                                         "SMOOTH", "SMOOTH_V", "SMOOTH_H", "PAETH", "-",    "FILTER", "DC",   "CFL" };
  printf("  luma modes:  ");
  for (int m = 0; m < 16; ++m) {
    if (cov.luma_mode[m]) printf(" %s %ld", modes[m], cov.luma_mode[m]);
  }
  printf("\n  chroma modes:");
  for (int m = 0; m < 16; ++m) {
    if (cov.chroma_mode[m]) printf(" %s %ld", modes[m], cov.chroma_mode[m]);
  }
  printf("\n  by size (4096 pixels down to 16, then filter intra):");
  for (long blocks : cov.sizes) printf(" %ld", blocks);
  printf("\n");

  const struct {
    const char *name;
    long count;
  } needed[] = {
    { "copies", cov.kinds[KindCopy] },
    { "DC", cov.kinds[KindDc] },
    { "CFL", cov.kinds[KindCfl] },
    { "smooth", cov.kinds[KindSmooth] },
    { "Paeth", cov.kinds[KindPaeth] },
    { "angles", cov.kinds[KindAngle] },
    { "filter intra", cov.kinds[KindFilter] },
    { "inter-intra", cov.inter_intra },
    { "with residual", cov.residual },
    { "top-right", cov.top_right },
    { "bottom-left", cov.bottom_left },
    { "edge filter", cov.edge_filter },
    { "upsampling", cov.upsample },
    { "cut by the frame edge", cov.clipped },
    { "between 90 and 180 degrees with strength 3 and a row above that crosses maxX", cov.partial_above },
  };
  bool missing = false;
  printf("  blocks:");
  const char *separator = " ";
  for (const auto &item : needed) {
    printf("%s%s %ld", separator, item.name, item.count);
    separator = ", ";
    missing = missing || !item.count;
  }
  printf("\n  %ld steps, %ld dispatches, %ld thread groups\n", cov.steps, cov.dispatches, cov.groups);
  for (long blocks : cov.sizes) missing = missing || !blocks;
  if (missing) printf("  the frames lack something they must have: more layouts, or a bug of the generator\n");
  return missing;
}

// Returns the number of failures: frames that are wrong, of which it stops at the fifth, and one for missing coverage.
static int check_layouts(int hbd, int layouts, uint64_t seed, bool verbose) {
  int failures = 0;
  Coverage cov = {};
  Rng rng = { seed + (uint64_t)hbd * 7919 };
  for (int layout = 0; layout < layouts && failures < 5; ++layout) {
    // Every fourth layout is the one of the right frame edge (make_geometry, Generator).
    const bool edge_layout = layout % 4 == 0;
    const Geometry g = make_geometry(&rng, hbd, 0, edge_layout);
    for (int n = 0; n < 3 && failures < 5; ++n) {
      Frame f;
      make_frame_data(g, &rng, &f);
      // A key frame, then frames with less and less intra.
      static const int intra_percent[3] = { 100, 45, 12 };
      const int inter_intra_percent = rng.below(3) * 20;
      const int split_percent = 15 + rng.below(4) * 20;
      Generator(g, edge_layout, &rng, &cov, &f).run(intra_percent[n], inter_intra_percent, split_percent);
      cov.frames++;
      cov.multi_tile += g.tiles.size() > 1;
      size_t at;
      const char *problem = compare_frame(g, f, rng.u32(), &cov, &at);
      if (verbose || problem) {
        printf("%s layout %d frame %d: %dx%d, %zu tile(s), superblocks of %d, %zu blocks\n", hbd ? "10-bit" : "8-bit",
               layout, n, g.mi_cols * 4, g.mi_rows * 4, g.tiles.size(), 4 << g.sb_log, f.blocks.size());
      }
      if (problem) {
        ++failures;
        printf("  %s\n", problem);
        if (at < f.pixels.size()) describe(g, f, at);
      }
    }
  }
  return print_coverage(hbd, cov) ? failures + 1 : failures;
}

int main(int argc, char **argv) {
  int layouts = 120;
  int bits = 0;
  uint64_t seed = 20261111;
  bool verbose = false;
  for (int i = 1; i < argc; ++i) {
    if (!strcmp(argv[i], "--layouts") && i + 1 < argc) {
      layouts = atoi(argv[++i]);
    } else if (!strcmp(argv[i], "--bits") && i + 1 < argc) {
      bits = atoi(argv[++i]);
    } else if (!strcmp(argv[i], "--seed") && i + 1 < argc) {
      seed = strtoull(argv[++i], nullptr, 10);
    } else if (!strcmp(argv[i], "-v")) {
      verbose = true;
    } else {
      fprintf(stderr, "usage: intra_check [--layouts N] [--bits 8|10] [--seed S] [-v]\n");
      return 2;
    }
  }

  int failures = 0;
  for (int hbd = 0; hbd < 2; ++hbd) {
    if (bits && bits != (hbd ? 10 : 8)) continue;
    if (!check_block_copy(seed, hbd) || !check_filter_extremes(seed, hbd)) return 1;
    failures += check_layouts(hbd, layouts, seed, verbose);
  }
  if (failures) {
    printf("intra_check: FAILED\n");
    return 1;
  }
  printf("intra_check: every frame is what the text of the specification gives; %ld group syncs, no race, each reached by "
         "all threads\n", g_total_group_syncs);
  return 0;
}
