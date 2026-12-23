/*
 * Just enough HLSL for the intra prediction shader (intra_pred_hbd.hlsl) to compile as C++ after run.sh has stripped
 * attributes, semantics and register bindings. Integer maths wraps like on the GPU: build with -fwrapv.
 */
#ifndef INTRA_CHECK_HLSL_SHIM_H_
#define INTRA_CHECK_HLSL_SHIM_H_

#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <cmath>

#include "../common/group_sched.h"

typedef unsigned int uint;

struct uint2 {
  uint x, y;
  uint2() : x(0), y(0) {}
  uint2(uint v) : x(v), y(v) {}
  uint2(uint a, uint b) : x(a), y(b) {}
};
struct int2 {
  int x, y;
  int2() : x(0), y(0) {}
  int2(int v) : x(v), y(v) {}
  int2(int a, int b) : x(a), y(b) {}
  int2(const uint2 &v) : x((int)v.x), y((int)v.y) {}
  explicit operator uint2() const { return uint2((uint)x, (uint)y); }
};
struct uint3 {
  uint x, y, z;
  uint3() : x(0), y(0), z(0) {}
  uint3(uint v) : x(v), y(v), z(v) {}
  uint3(uint a, uint b, uint c) : x(a), y(b), z(c) {}
};
struct int3 {
  int x, y, z;
  int3() : x(0), y(0), z(0) {}
  int3(int a, int b, int c) : x(a), y(b), z(c) {}
};
struct uint4 {
  uint x, y, z, w;
  uint4() : x(0), y(0), z(0), w(0) {}
  uint4(uint v) : x(v), y(v), z(v), w(v) {}
  uint4(uint a, uint b, uint c, uint d) : x(a), y(b), z(c), w(d) {}
  uint2 xy() const { return uint2(x, y); }
  uint2 zw() const { return uint2(z, w); }
  uint4 wwww() const { return uint4(w); }
  uint &operator[](uint i) { return i == 0 ? x : i == 1 ? y : i == 2 ? z : w; }
};
struct int4 {
  int x, y, z, w;
  int4() : x(0), y(0), z(0), w(0) {}
  int4(int v) : x(v), y(v), z(v), w(v) {}
  int4(int a, int b, int c, int d) : x(a), y(b), z(c), w(d) {}
  int2 xy() const { return int2(x, y); }
  explicit int4(const uint4 &v) : x((int)v.x), y((int)v.y), z((int)v.z), w((int)v.w) {}
  explicit operator uint4() const { return uint4((uint)x, (uint)y, (uint)z, (uint)w); }
};

#define SHIM_OPERATOR(op)                                                                           \
  static inline uint2 operator op(const uint2 &a, const uint2 &b) { return uint2(a.x op b.x, a.y op b.y); } \
  static inline int2 operator op(const int2 &a, const int2 &b) { return int2(a.x op b.x, a.y op b.y); }     \
  static inline uint4 operator op(const uint4 &a, const uint4 &b) {                                 \
    return uint4(a.x op b.x, a.y op b.y, a.z op b.z, a.w op b.w);                                   \
  }                                                                                                 \
  static inline int4 operator op(const int4 &a, const int4 &b) {                                    \
    return int4(a.x op b.x, a.y op b.y, a.z op b.z, a.w op b.w);                                    \
  }
SHIM_OPERATOR(+)
SHIM_OPERATOR(-)
SHIM_OPERATOR(*)
SHIM_OPERATOR(&)
SHIM_OPERATOR(|)
SHIM_OPERATOR(>>)
SHIM_OPERATOR(<<)
#undef SHIM_OPERATOR
static inline uint4 &operator+=(uint4 &a, const uint4 &b) { return a = a + b; }

static inline int min(int a, int b) { return a < b ? a : b; }
static inline uint min(uint a, uint b) { return a < b ? a : b; }
static inline float min(float a, float b) { return a < b ? a : b; }
static inline int max(int a, int b) { return a > b ? a : b; }
static inline uint max(uint a, uint b) { return a > b ? a : b; }
static inline int clamp(int v, int lo, int hi) { return min(max(v, lo), hi); }
static inline int2 clamp(const int2 &v, int lo, int hi) { return int2(clamp(v.x, lo, hi), clamp(v.y, lo, hi)); }
static inline int4 clamp(const int4 &v, int lo, int hi) {
  return int4(clamp(v.x, lo, hi), clamp(v.y, lo, hi), clamp(v.z, lo, hi), clamp(v.w, lo, hi));
}
using std::abs;

/* D3D allows a reciprocal an error of one unit in the last place: this one has it in turn, up, down and not at all. */
static inline float rcp(float v) {
  static unsigned turn = 0;
  const float exact = 1.0f / v;
  turn = (turn + 1) % 3;
  return turn == 0 ? exact : nextafterf(exact, turn == 1 ? HUGE_VALF : 0.0f);
}

/* Counts accesses outside the bound buffer. */
extern long g_out_of_bounds;

/*
 * Watches the frame buffer for what depends on the order in which the GPU runs the thread groups of a step: a word read by
 * one group that another one wrote since the last UAV barrier, and a word written twice since then. One tag a word.
 */
struct AccessTracker {
  uint32_t *w_unit = nullptr;   // the step that wrote the word last, and the thread group
  uint32_t *w_group = nullptr;
  uint32_t unit = 1, group = 0;
  // Bytes of the buffer that a thread (by its number) may read whatever anyone writes there: those beside a block that has
  // no neighbours, whose shader loads them and uses none of it. Null: none.
  const uint32_t (*unused_reads)[2] = nullptr;
  long duplicate_stores = 0;
  long races = 0;
  uint32_t race_address = 0, race_thread = 0;  // of the last race
};
extern AccessTracker g_tracker;

struct ByteAddressBuffer {
  const uint8_t *ptr = nullptr;
  size_t size = 0;
  uint Load(uint address) const {
    uint v = 0;
    if ((size_t)address + 4 > size) {
      g_out_of_bounds++;
      return 0;
    }
    memcpy(&v, ptr + address, 4);
    return v;
  }
  uint2 Load2(uint address) const { return uint2(Load(address), Load(address + 4)); }
  uint3 Load3(uint address) const { return uint3(Load(address), Load(address + 4), Load(address + 8)); }
  uint4 Load4(uint address) const {
    return uint4(Load(address), Load(address + 4), Load(address + 8), Load(address + 12));
  }
};

struct RWByteAddressBuffer {
  uint8_t *ptr = nullptr;
  size_t size = 0;
  uint Load(uint address) const {
    uint v = 0;
    if ((size_t)address + 4 > size) {
      g_out_of_bounds++;
      return 0;
    }
    const uint32_t *unused = g_tracker.unused_reads ? g_tracker.unused_reads[gs_state.thread - 1] : nullptr;
    if (g_tracker.w_unit && !(unused && address >= unused[0] && address < unused[1])) {
      const size_t word = address >> 2;
      if (g_tracker.w_unit[word] == g_tracker.unit && g_tracker.w_group[word] != g_tracker.group) {
        g_tracker.races++;
        g_tracker.race_address = address;
        g_tracker.race_thread = gs_state.thread - 1;
      }
    }
    memcpy(&v, ptr + address, 4);
    return v;
  }
  uint2 Load2(uint address) const { return uint2(Load(address), Load(address + 4)); }
  uint3 Load3(uint address) const { return uint3(Load(address), Load(address + 4), Load(address + 8)); }
  uint4 Load4(uint address) const {
    return uint4(Load(address), Load(address + 4), Load(address + 8), Load(address + 12));
  }
  void Store(uint address, uint v) {
    if ((size_t)address + 4 > size) {
      g_out_of_bounds++;
      return;
    }
    if (g_tracker.w_unit) {
      const size_t word = address >> 2;
      g_tracker.duplicate_stores += g_tracker.w_unit[word] == g_tracker.unit;
      g_tracker.w_unit[word] = g_tracker.unit;
      g_tracker.w_group[word] = g_tracker.group;
    }
    memcpy(ptr + address, &v, 4);
  }
  void Store2(uint address, uint2 v) {
    Store(address, v.x);
    Store(address + 4, v.y);
  }
};

/*
 * The thread group and its group memory: testing/common/group_sched.h. A group sync is where the threads
 * of a group meet; GroupMemoryBarrier() makes no thread wait, here as on a GPU, and is counted. The group
 * memory (GsArray, see run.sh) records every read of what another thread wrote since the last group sync.
 */
static inline void GroupMemoryBarrier() { gs_state.plain_barriers++; }
static inline void GroupMemoryBarrierWithGroupSync() { gs_group_sync(); }

#endif /* INTRA_CHECK_HLSL_SHIM_H_ */
