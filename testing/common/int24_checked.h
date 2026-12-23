/*
 * What the host checks have in place of libav1/dx/shaders/int24.h: i24() and u24() give their value back and end
 * the check when it does not fit 24 bits. The shader's own ones would change such a value, which a check of the
 * output sees only where it matters for the result.
 *
 * It needs the vector types of the shim of the check: include that one first, with group_sched.h if the check runs
 * thread groups.
 */
#include <stdio.h>
#include <stdlib.h>

static inline void int24_does_not_fit(const char *function, long long value) {
#ifdef TESTING_COMMON_GROUP_SCHED_H_
  if (gs_state.thread) {  // in a thread group: see value_error in group_sched.h
    if (!gs_state.value_error[0]) {
      snprintf(gs_state.value_error, sizeof(gs_state.value_error), "int24: %s() was given %lld, which does not fit 24 bits",
               function, value);
    }
    return;
  }
#endif
  fflush(stdout);
  fprintf(stderr, "int24: %s() was given %lld, which does not fit 24 bits\n", function, value);
  _Exit(1);
}

static inline int i24(int value) {
  if (value < -(1 << 23) || value >= 1 << 23) int24_does_not_fit("i24", value);
  return value;
}
static inline int2 i24(int2 value) { return i24(value.x), i24(value.y), value; }
static inline int3 i24(int3 value) { return i24(value.x), i24(value.y), i24(value.z), value; }
static inline int4 i24(int4 value) { return i24(value.x), i24(value.y), i24(value.z), i24(value.w), value; }

static inline uint u24(uint value) {
  if (value >= 1u << 24) int24_does_not_fit("u24", value);
  return value;
}
static inline uint2 u24(uint2 value) { return u24(value.x), u24(value.y), value; }
static inline uint3 u24(uint3 value) { return u24(value.x), u24(value.y), u24(value.z), value; }
