// SPDX-License-Identifier: BSD-2-Clause
#define GROUP_SCHED_IMPLEMENTATION
#include "shader_adapter.h"

#include <array>
#include <random>
#include <utility>
#include <vector>

uint gs_dispatch_base;

namespace {
constexpr int kPad = 16;
constexpr uint kGuard = 0xecececec;
constexpr uint kListBase = 5;
constexpr int kStrip = 16;
constexpr int kGroup = 64;
std::mt19937 rng(0x810db10c);

struct Image {
  int width, height, depth, bytes, stride;
  std::vector<uint> words;

  Image(int width, int height, int depth)
      : width(width), height(height), depth(depth), bytes(depth == 8 ? 1 : 2),
        stride(((width + 2 * kPad) * bytes + 63) & ~63),
        words((height + 2 * kPad) * stride / 4, kGuard) {}

  void set(int x, int y, uint value) {
    const int address = (y + kPad) * stride + (x + kPad) * bytes;
    const uint shift = (address & 3) * 8;
    const uint mask = (1u << depth) - 1;
    uint &word = words[address / 4];
    word = (word & ~(((1u << (8 * bytes)) - 1) << shift)) | ((value & mask) << shift);
  }

  int sample(int x, int y) const {
    const int address = (y + kPad) * stride + (x + kPad) * bytes;
    return (words[address / 4] >> ((address & 3) * 8)) & ((1u << (bytes * 8)) - 1);
  }

  RWByteAddressBuffer buffer() { return {{words.data(), words.size()}, words.data()}; }
};

struct EdgeLists {
  int block_cols, block_rows;
  std::vector<uint> words;

  EdgeLists(int mi_cols, int mi_rows, bool horizontal)
      : block_cols(horizontal ? mi_cols : (mi_cols + 15) / 16),
        block_rows(horizontal ? (mi_rows + 15) / 16 : mi_rows),
        words((kListBase + block_cols * block_rows + 2) * 8, 0) {}

  uint blocks() const { return block_cols * block_rows; }

  uint block_id(bool horizontal, uint strip, uint across) const {
    return horizontal ? strip * block_cols + across : across * block_cols + strip;
  }

  void set(uint block, uint pos, uint step, uint type, uint level) {
    const uint edge = (step << 8) | (type << 6) | level;
    words[(kListBase + block) * 8 + pos / 2] |= edge << (16 * (pos & 1));
  }

  uint at(uint block, uint pos) const {
    return (words[(kListBase + block) * 8 + pos / 2] >> (16 * (pos & 1))) & 0xffff;
  }

  ByteAddressBuffer buffer() const { return {words.data(), words.size()}; }
};

void fail(const char *label, const Image &a, const Image &b) {
  for (size_t i = 0; i < a.words.size(); ++i) {
    if (a.words[i] == b.words[i]) continue;
    const int y = (4 * i / a.stride) - kPad;
    const int x = (4 * i % a.stride) / a.bytes - kPad;
    std::fprintf(stderr, "FAIL: %s (%d-bit) at (%d,%d): expected %08x, got %08x\n",
                 label, a.depth, x, y, a.words[i], b.words[i]);
    std::exit(1);
  }
}

FilterDispatch make_dispatch(Image &image, const EdgeLists &edges, int sharpness, uint plane) {
  FilterDispatch d{};
  d.frame = image.buffer();
  d.edges = edges.buffer();
  d.plane = plane;
  d.planes[plane] = {image.stride, kPad * image.stride + kPad * image.bytes, 0, 0};
  d.list_base = kListBase;
  d.block_cols = edges.block_cols;
  for (int level = 0; level < 64; ++level) {
    int inside = level >> ((sharpness > 0) + (sharpness > 4));
    if (sharpness > 0) inside = std::min(inside, 9 - sharpness);
    inside = std::max(inside, 1);
    d.limits[level] = {inside, 2 * (level + 2) + inside, level >> 4, 0};
  }
  return d;
}

template <class Kernel, class Dispatch>
void dispatch(const Kernel &kernel, const Dispatch &d, bool shuffle) {
  kernel.bind(d);
  gs_state.shader = kernel.name;
  std::vector<uint> groups;
  for (uint group = 0; group < d.groups; ++group) groups.push_back(group * kGroup);
  if (shuffle) std::shuffle(groups.begin(), groups.end(), rng);
  uint64_t order = rng();
  for (uint base : groups) {
    gs_dispatch_base = base;
    gs_run_group(kGroup, kernel.entry, &base, &order);
  }
  if (gs_state.races || gs_state.out_of_bounds || gs_state.runaway_groups ||
      gs_state.sync_errors || gs_state.plain_barriers) {
    gs_print_races("  ");
    std::fprintf(stderr, "FAIL: group scheduling or shared memory in %s\n", kernel.name);
    std::exit(1);
  }
}

// AV1 7.14.6. Evaluate one edge as scalar samples, with the wide filter's
// symmetric window rather than the packed and unrolled shader expressions.
void filter_sample(Image &image, int x, int y, bool horizontal, int type, int4 limits) {
  const int scale = 1 << (image.depth - 8);
  const auto get = [&](int n) { return image.sample(x + (horizontal ? 0 : n), y + (horizontal ? n : 0)); };
  const auto put = [&](int n, int value) { image.set(x + (horizontal ? 0 : n), y + (horizontal ? n : 0), value); };
  const int p0 = get(-1), p1 = get(-2), q0 = get(0), q1 = get(1);
  if (2 * std::abs(p0 - q0) + std::abs(p1 - q1) / 2 > limits.y * scale) return;

  const int neighbors = std::min(4, type + 2);
  for (int i = 1; i < neighbors; ++i) {
    if (std::abs(get(-1 - i) - get(-i)) > limits.x * scale ||
        std::abs(get(i) - get(i - 1)) > limits.x * scale) return;
  }
  const auto flat = [&](int count) {
    for (int i = 1; i < count; ++i) {
      if (std::abs(get(-1 - i) - p0) > scale || std::abs(get(i) - q0) > scale) return false;
    }
    return true;
  };

  if (type != 0 && flat(neighbors)) {
    const int radius = type == 3 && flat(7) ? 6 : type == 1 ? 2 : 3;
    const int total = radius == 6 ? 16 : 8;
    const int double_tap = radius == 3 ? 0 : 1;
    int result[12];
    for (int i = -radius; i < radius; ++i) {
      int sum = 0;
      for (int j = -radius; j <= radius; ++j) {
        const int pos = std::clamp(i + j, -radius - 1, radius);
        sum += get(pos) * (1 + (std::abs(j) <= double_tap));
      }
      result[i + radius] = (sum + total / 2) / total;
    }
    for (int i = -radius; i < radius; ++i) put(i, result[i + radius]);
    return;
  }

  const bool hev = std::max(std::abs(p1 - p0), std::abs(q1 - q0)) > limits.z * scale;
  const int center = 128 * scale;
  const auto clip = [=](int value) { return std::clamp(value, -center, center - 1); };
  const auto pixel = [=](int value) { return std::clamp(value, 0, 2 * center - 1); };
  const int filter = clip((hev ? clip(p1 - q1) : 0) + 3 * (q0 - p0));
  const int a = clip(filter + 4) >> 3;
  const int b = clip(filter + 3) >> 3;
  put(-1, pixel(p0 + b));
  put(0, pixel(q0 - a));
  if (!hev) {
    const int adjust = (a + 1) >> 1;
    put(-2, pixel(p1 + adjust));
    put(1, pixel(q1 - adjust));
  }
}

void reference_strip(Image &image, const EdgeLists &edges, uint block, bool horizontal, const int4 *limits) {
  const int bx = block % edges.block_cols, by = block / edges.block_cols;
  for (int i = 0; i < kStrip; ++i) {
    const uint edge = edges.at(block, i), level = edge & 63;
    if (!level) continue;
    for (int lane = 0; lane < 4; ++lane) {
      const int x = horizontal ? bx * 4 + lane : bx * 64 + 4 * i;
      const int y = horizontal ? by * 64 + 4 * i : by * 4 + lane;
      filter_sample(image, x, y, horizontal, (edge >> 6) & 3, limits[level]);
    }
  }
}

// Words that two groups wrote, over all vertical fixtures of a bit depth.
long shared_words;

// One dispatch for the plane, a group per 64x64 area, as the host records it. The lists have to be such that a filter
// is no longer than the transforms on both sides of its edge allow. The second run has garbage in what
// the order of the groups decides (SharedWords).
Image compare_vertical(const Image &initial, const EdgeLists &edges, int sharpness, uint plane,
                       bool expect_change = true) {
  const FilterKernel &now = initial.depth == 8 ? loopfilter_vert : loopfilter_vert_hbd;
  Image reference = initial;
  Image candidate = initial;
  auto d = make_dispatch(candidate, edges, sharpness, plane);
  d.work_items = edges.blocks();
  d.groups = edges.block_cols * ((edges.block_rows + 15) / 16);
  for (uint block = 0; block < edges.blocks(); ++block) reference_strip(reference, edges, block, false, d.limits);
  SharedWords words(candidate.words.size());
  d.frame.shared = &words;
  dispatch(now, d, true);
  fail("vertical", reference, candidate);
  candidate = initial;
  d.frame = candidate.buffer();
  d.frame.shared = &words;
  words.noise = &rng;
  dispatch(now, d, true);
  fail("vertical with noise", reference, candidate);
  shared_words += words.shared;
  if (expect_change && reference.words == initial.words) {
    std::fprintf(stderr, "FAIL: vertical fixture made no changes\n");
    std::exit(1);
  }
  return candidate;
}

// The dispatch schedules of the retired -lfhsplit: whole plane (the decoder's), even rows then odd rows, and
// rows in order. The shader still takes the first row of blocks of a dispatch.
void run_horizontal(const FilterKernel &kernel, Image &image, const EdgeLists &edges, int sharpness,
                    uint plane, int mode, uint threads_per_strip) {
  auto d = make_dispatch(image, edges, sharpness, plane);
  const int passes = mode == 0 ? 1 : mode == 1 ? 2 : edges.block_rows;
  const int step = mode == 1 ? 2 : edges.block_rows;
  std::vector<WordAccess> ownership(image.words.size());
  d.frame.access = ownership.data();

  for (int pass = 0; pass < passes; ++pass) {
    for (int row = pass; row < edges.block_rows; row += step) {
      d.work_items = (mode == 0 ? edges.blocks() : edges.block_cols) * threads_per_strip;
      d.groups = (d.work_items + kGroup - 1) / kGroup;
      d.block_offset = row * edges.block_cols;
      std::fill(ownership.begin(), ownership.end(), WordAccess{});
      dispatch(kernel, d, true);
    }
  }
}

void compare_horizontal(const Image &initial, const EdgeLists &edges, int sharpness, uint plane, int mode,
                        bool expect_change = true) {
  const FilterKernel &now = initial.depth == 8 ? loopfilter_hor : loopfilter_hor_hbd;
  Image reference = initial;
  Image candidate = initial;
  const auto d = make_dispatch(reference, edges, sharpness, plane);
  for (uint block = 0; block < edges.blocks(); ++block)
    reference_strip(reference, edges, block, true, d.limits);
  run_horizontal(now, candidate, edges, sharpness, plane, mode, initial.bytes);
  fail("horizontal", reference, candidate);
  if (expect_change && reference.words == initial.words) {
    std::fprintf(stderr, "FAIL: horizontal fixture made no changes\n");
    std::exit(1);
  }
}

void set_sample(Image &frame, bool horizontal, int along, int across, uint value) {
  if (horizontal) {
    frame.set(across, along, value);
  } else {
    frame.set(along, across, value);
  }
}

// A row or column of blocks per level, with all four lengths in each 64-sample strip but the first, which has no edge
// at its start: an edge every 16 samples, where a filter of any length can be. Include sample cases with flat, partial
// and failed masks.
void filter_thresholds(int depth, int sharpness, bool horizontal) {
  constexpr int length = 189, breadth = 64 * 4;
  Image frame(horizontal ? breadth : length, horizontal ? length : breadth, depth);
  EdgeLists edges((frame.width + 3) / 4, (frame.height + 3) / 4, horizontal);
  const int scale = 1 << (depth - 8);
  const int units = (length + 3) / 4;
  for (int level = 0; level < 64; ++level) {
    for (int strip = 0; strip * kStrip < units; ++strip) {
      const uint block = edges.block_id(horizontal, strip, level);
      const int limit = std::min(kStrip, units - strip * kStrip);
      for (int pos = 0; pos < limit; pos += (pos & 3) == 2 ? 2 : 1) {
        const int type = pos / 4;
        const bool enabled = (pos & 3) == 0 && strip + pos > 0;
        edges.set(block, pos, (pos & 3) == 2 ? 2 : 1, type, enabled ? level : 0);
      }
    }
    for (int across = 0; across < 4; ++across) {
      for (int along = 0; along < units * 4; ++along) {
        const int rel = (along + 8) % 16;
        const int base = (level * 29 + (along + 8) / 16 * 3) % 211 + 20;
        int value = base * scale + (rel >= 8 ? 3 * scale : 0);
        if (across == 1 && (rel == 3 || rel == 13)) value += 2 * scale;
        if (across == 2 && (rel == 5 || rel == 10)) value += 2 * scale;
        if (across == 3) value += int(rng() % (12 * scale)) - 6 * scale;
        set_sample(frame, horizontal, along, level * 4 + across, value);
      }
    }
  }
  if (horizontal) {
    compare_horizontal(frame, edges, sharpness, sharpness % 3, sharpness % 3);
  } else {
    compare_vertical(frame, edges, sharpness, sharpness % 3);
  }
}

// Mix transform walks, zero levels, holes, tail lanes and partial blocks, with filters limited by the smaller
// transform on either side, across the borders of the strips too: whole-plane dispatch then has no dependency
// between strips. Each run also has two nearby enabled edges within a strip, including a case with an in-place
// dependency, and many transforms 4 wide at the borders of the strips.
void vertical_random(int depth, int trial) {
  Image frame(129 + rng() % 95, 61 + rng() % 37, depth);
  const int mi_cols = (frame.width + 3) / 4;
  const int mi_rows = (frame.height + 3) / 4;
  EdgeLists edges(mi_cols, mi_rows, false);
  const int scale = 1 << (depth - 8);
  const uint plane = trial % 3;
  for (int y = 0; y < mi_rows * 4; ++y) {
    for (int x = 0; x < mi_cols * 4; ++x) {
      const int base = 40 + (x / 4 + y / 4 * 11) % 160;
      const uint sample = trial % 4 == 0 ? rng() % (256 * scale) : base * scale + rng() % (3 * scale);
      frame.set(x, y, sample);
    }
  }

  for (int row = 0; row < mi_rows; ++row) {
    int prev_step = 0;
    for (int bx = 0; bx < edges.block_cols; ++bx) {
      const int limit = std::min(kStrip, mi_cols - bx * kStrip);
      const int stop = trial % 5 == 0 ? rng() % (limit + 1) : limit;
      for (int pos = 0; pos < stop;) {
        int step = (pos == 0 || pos >= 14) && row % 3 == 0 ? 1 : 1 << (rng() % 5);
        while (pos & (step - 1)) step >>= 1;
        const uint level = prev_step == 0 || rng() % 4 == 0 ? 0 : 1 + rng() % 63;
        const int size = std::min(prev_step, step);
        const int type = size <= 1 ? 0 : plane ? 1 : size == 2 ? 2 : 3;
        edges.set(row * edges.block_cols + bx, pos, step, type, level);
        prev_step = step;
        pos += step;
      }
    }
  }

  // The unfiltered frame remains an effective oracle on the busiest random-noise trials
  // because this strip contains deliberately smooth adjacent edges.
  for (int x = 0; x < 16; ++x) {
    for (int y = 0; y < 4; ++y) frame.set(x, y, (100 + x / 4 * 7) * scale);
  }
  std::fill_n(edges.words.begin() + kListBase * 8, 8, 0);
  edges.set(0, 0, 1, 0, 0);
  edges.set(0, 1, 1, 1, 31);
  edges.set(0, 2, 1, 2, 63);
  compare_vertical(frame, edges, trial % 8, plane);
}

// Adjacent edges are limited by the smaller transform on either side. Use that rule
// across vertical strip boundaries as well, so whole-plane dispatch has no cross-strip
// pixel dependency regardless of the order in which thread groups run.
void horizontal_random(int depth, int trial) {
  Image frame(65 + rng() % 127, 129 + rng() % 109, depth);
  const int mi_cols = (frame.width + 3) / 4, mi_rows = (frame.height + 3) / 4;
  const int scale = 1 << (depth - 8);
  EdgeLists edges(mi_cols, mi_rows, true);
  const uint plane = trial % 3;

  for (int x = 0; x < mi_cols * 4; ++x) {
    for (int y = 0; y < mi_rows * 4; ++y) {
      const int base = 70 + (x / 4 * 7 + y / 4) % 110;
      const uint sample = trial % 4 == 0 ? rng() % (256 * scale) : base * scale + rng() % (3 * scale);
      frame.set(x, y, sample);
    }
  }

  for (int col = 0; col < edges.block_cols; ++col) {
    int prev_step = 0;
    for (int by = 0; by < edges.block_rows; ++by) {
      const int end = std::min(kStrip, mi_rows - by * kStrip);
      const int stop = trial % 5 == 0 ? rng() % (end + 1) : end;
      for (int pos = 0; pos < stop;) {
        int step = 1 << (rng() % 5);
        while (pos & (step - 1)) step >>= 1;
        const uint level = prev_step == 0 || rng() % 4 == 0 ? 0 : 1 + rng() % 63;
        const int size = std::min(prev_step, step);
        const int type = size <= 1 ? 0 : plane ? 1 : size == 2 ? 2 : 3;
        edges.set(edges.block_id(true, by, col), pos, step, type, level);
        prev_step = step;
        pos += step;
      }
    }
  }

  // Guarantee that a small near-flat patch changes even on trials with a noisy picture.
  const uint block = edges.block_id(true, 0, 0);
  std::fill_n(edges.words.begin() + (kListBase + block) * 8, 8, 0);
  edges.set(block, 0, 1, 0, 0);
  edges.set(block, 1, 1, 0, 31);
  edges.set(block, 2, 1, 0, 63);
  for (int x = 0; x < 4; ++x) {
    for (int y = 0; y < 16; ++y) frame.set(x, y, (100 + y / 4 * 3) * scale);
  }
  compare_horizontal(frame, edges, trial % 8, plane, trial % 3);
}

#include "gen_check.h"
}  // namespace

int main() {
  gs_state.track_unwritten = true;
  check_generators();
  for (int depth : {8, 10}) {
    shared_words = 0;
    for (bool horizontal : {false, true}) {
      for (int sharpness = 0; sharpness < 8; ++sharpness) filter_thresholds(depth, sharpness, horizontal);
    }
    for (int trial = 0; trial < 48; ++trial) {
      vertical_random(depth, trial);
      horizontal_random(depth, trial);
    }
    // With 8 bits the two sides of a transform 4 wide at the border of two groups write one word; with more, none do.
    if ((shared_words > 0) != (depth == 8)) {
      std::fprintf(stderr, "FAIL: %ld words were written by two groups with %d bits\n", shared_words, depth);
      std::exit(1);
    }
    std::printf("PASS: %d-bit vertical pass and all horizontal schedules, all levels, sharpness and lengths\n", depth);
    std::printf("PASS: 48 randomized frames per direction; %ld words written by two groups, each its own bytes\n",
                shared_words);
  }
}
