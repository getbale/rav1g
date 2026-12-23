// SPDX-License-Identifier: BSD-2-Clause
#pragma once

#include <algorithm>
#include <bit>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <random>
#include <vector>

#include "../common/group_sched.h"

using uint = unsigned int;

// The first thread of the running group in its dispatch.
extern uint gs_dispatch_base;
using std::clamp;
using std::max;
using std::min;

inline uint max(uint a, GsScalarRef<uint> b) { return std::max(a, uint(b)); }

struct uint2 {
  uint x, y;
  uint operator[](uint i) const { return i == 0 ? x : y; }
};
struct uint3 { uint x, y, z; };
struct uint4 {
  uint x, y, z, w;
  uint operator[](uint i) const { return i < 2 ? (i == 0 ? x : y) : (i == 2 ? z : w); }
};
struct int2 { int x, y; };
struct int4 { int x, y, z, w; };

inline int4 operator<<(int4 v, int shift) {
  return {v.x << shift, v.y << shift, v.z << shift, v.w << shift};
}

inline uint firstbitlow(uint v) {
  return v == 0 ? ~0u : std::countr_zero(v);
}

inline void check_access(size_t word, uint address, size_t count) {
  if (word >= count || (address & 3) != 0) {
    std::fprintf(stderr, "FAIL: %s unaligned or out-of-bounds access at byte %u (size %zu)\n",
                 gs_state.shader, address, count * 4);
    std::exit(1);
  }
}

struct ByteAddressBuffer {
  const uint *words;
  size_t count;

  uint Load(uint address) const {
    const size_t word = address / 4;
    check_access(word, address, count);
    return words[word];
  }

  uint2 Load2(uint address) const { return {Load(address), Load(address + 4)}; }
  uint4 Load4(uint address) const { return {Load(address), Load(address + 4), Load(address + 8), Load(address + 12)}; }
};

struct WordAccess {
  uint64_t reader, writer;
};

inline uint64_t running_lane() { return (uint64_t(gs_state.group_epoch) << 32) | gs_state.thread; }

// The words of a frame that several lanes of one dispatch may touch, in any order of the groups. A lane may store a
// whole word only when no other lane writes it, and two lanes may change one word only by atomics, each its own bits.
// What a lane reads of the bits another group writes is the value before or after that write. So a dispatch runs
// twice: the first run finds out who writes what, and in the second (`noise`) a lane that reads bits another group
// writes gets garbage there. A result that is right then does not depend on the order.
// Within its group a lane may change what another lane has read, but only behind a group sync, and no lane reads what
// another one wrote: a group sync says nothing about the memory of the frame.
struct SharedWords {
  struct Writer {
    uint lane_in_dispatch, bits;
    bool whole;
  };
  struct Access {
    uint32_t epoch = 0, lane = 0;  // of the scheduler; the lane is ~0u for several
  };
  struct Word {
    Writer writers[2];
    uint count;
    Access read, written;
  };
  std::vector<Word> words;
  std::mt19937 *noise = nullptr;
  long shared = 0;

  explicit SharedWords(size_t count) : words(count) {}

  // The same lane in both runs: the group's first thread and the thread in the group.
  static uint lane() { return gs_dispatch_base + gs_state.thread; }
  // A group's lanes are gs_dispatch_base + 1 to + 64.
  static uint group_of(uint lane_in_dispatch) { return (lane_in_dispatch - 1) / 64; }

  void write(size_t word, uint bits, bool whole) {
    Word &w = words[word];
    if (w.read.epoch == gs_state.epoch && w.read.lane != lane()) conflict(word, "a lane writes what another one reads,");
    w.written = {gs_state.epoch, lane()};
    if (noise) return;
    Writer *own = nullptr;
    for (uint i = 0; i < w.count; ++i) {
      if (w.writers[i].lane_in_dispatch == lane()) own = &w.writers[i];
    }
    if (!own) {
      if (w.count == 2) conflict(word, "three lanes write");
      own = &w.writers[w.count++];
      *own = {lane(), 0, false};
      shared += w.count == 2;
    }
    own->bits |= bits;
    own->whole |= whole;
    if (w.count == 2) {
      if (w.writers[0].whole || w.writers[1].whole) conflict(word, "a lane stores all of, and another writes,");
      if (w.writers[0].bits & w.writers[1].bits) conflict(word, "two lanes change the same bits of");
    }
  }

  uint read(size_t word, uint value) {
    Word &w = words[word];
    if (w.written.epoch >= gs_state.group_epoch && w.written.lane != lane()) {
      conflict(word, "a lane reads what another one of its group wrote,");
    }
    const bool again = w.read.epoch == gs_state.epoch && w.read.lane != lane();
    w.read = {gs_state.epoch, again ? ~0u : lane()};
    if (!noise) return value;
    uint others = 0;
    for (uint i = 0; i < w.count; ++i) {
      if (group_of(w.writers[i].lane_in_dispatch) != group_of(lane())) others |= w.writers[i].bits;
    }
    return value ^ (uint((*noise)()) & others);
  }

  [[noreturn]] static void conflict(size_t word, const char *what) {
    std::fprintf(stderr, "FAIL: in %s %s UAV word %zu\n", gs_state.shader, what, word);
    std::exit(1);
  }
};

struct RWByteAddressBuffer : ByteAddressBuffer {
  uint *writable;
  WordAccess *access = nullptr;
  SharedWords *shared = nullptr;

  void note(size_t word, bool write) const {
    if (!access) return;
    const uint64_t lane = running_lane();
    auto &tag = access[word];
    if ((tag.writer && tag.writer != lane) || (write && tag.reader && tag.reader != lane)) {
      std::fprintf(stderr, "FAIL: %s has conflicting accesses to UAV word %zu\n", gs_state.shader, word);
      std::exit(1);
    }
    if (write) {
      tag.writer = lane;
    } else {
      tag.reader = tag.reader && tag.reader != lane ? ~uint64_t(0) : lane;
    }
  }

  uint Load(uint address) const {
    const uint value = ByteAddressBuffer::Load(address);
    note(address / 4, false);
    return shared ? shared->read(address / 4, value) : value;
  }
  uint2 Load2(uint address) const { return {Load(address), Load(address + 4)}; }
  uint4 Load4(uint address) const { return {Load(address), Load(address + 4), Load(address + 8), Load(address + 12)}; }

  void Store(uint address, uint value) const {
    const size_t word = address / 4;
    check_access(word, address, count);
    note(word, true);
    if (shared) shared->write(word, ~0u, true);
    writable[word] = value;
  }

  void InterlockedXor(uint address, uint value) const {
    const size_t word = address / 4;
    check_access(word, address, count);
    note(word, true);
    if (shared) shared->write(word, value, false);
    writable[word] ^= value;
  }

  void Store2(uint address, uint2 v) const {
    Store(address, v.x);
    Store(address + 4, v.y);
  }

  void Store4(uint address, uint4 v) const {
    Store2(address, {v.x, v.y});
    Store2(address + 8, {v.z, v.w});
  }
};

inline void GroupMemoryBarrierWithGroupSync() { gs_group_sync(); }
inline void GroupMemoryBarrier() { gs_state.plain_barriers++; }

template <class T>
struct StructuredBuffer {
  const T *entries;
  size_t count;

  const T &operator[](size_t i) const {
    if (i >= count) {
      std::fprintf(stderr, "FAIL: %s mode-info index %zu (count %zu)\n", gs_state.shader, i, count);
      std::exit(1);
    }
    return entries[i];
  }
};
