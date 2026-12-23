/*
 * One shader as a translation unit. run.sh builds this file once per shader:
 *   SHADER_FILE  the generated C++ of the shader
 *   SHADER_NS    namespace for its globals
 *   SHADER_API   name of the exported ShaderApi
 *   SHADER_KIND  0 = intra_main, 1 = intra_filter, 2 = intra_v2, 3 = intra_pred
 */
#include "hlsl_shim.h"
#include "shader_api.h"

namespace SHADER_NS {

#include SHADER_FILE

static void bind(const ShaderBuffers *b) {
  pred_blocks.ptr = b->pred_blocks;
  pred_blocks.size = b->pred_blocks_size;
  residuals.ptr = b->residuals;
  residuals.size = b->residuals_size;
  wedge_mask.ptr = b->wedge;
  wedge_mask.size = b->wedge_size;
  dst_frame.ptr = b->frame;
  dst_frame.size = b->frame_size;
#if SHADER_KIND == 2
  sched.ptr = b->sched;
  sched.size = b->sched_size;
  block_map.ptr = b->block_map;
  block_map.size = b->block_map_size;
#endif
}

static void set_common(const IntraConsts *c) {
  static_assert(sizeof(cb_planes) == sizeof(c->planes), "planes");
  static_assert(sizeof(cb_flags) == sizeof(c->flags), "flags");
  static_assert(sizeof(cb_filter) == sizeof(c->filter), "filter");
  static_assert(sizeof(cb_mode_params_lut) == sizeof(c->mode_params_lut), "mode params");
  static_assert(sizeof(cb_sm_weight_arrays) == sizeof(c->sm_weight_arrays), "smooth weights");
  memcpy((void *)cb_planes, c->planes, sizeof(cb_planes));
  memcpy((void *)&cb_flags, c->flags, sizeof(cb_flags));
  memcpy((void *)cb_filter, c->filter, sizeof(cb_filter));
  memcpy((void *)cb_mode_params_lut, c->mode_params_lut, sizeof(cb_mode_params_lut));
  memcpy((void *)cb_sm_weight_arrays, c->sm_weight_arrays, sizeof(cb_sm_weight_arrays));
#if SHADER_KIND == 3
  static_assert(sizeof(cb_smooth_rows) == sizeof(c->smooth_rows), "smooth rows");
  memcpy((void *)cb_smooth_rows, c->smooth_rows, sizeof(cb_smooth_rows));
#endif
}

static void set_srt(const uint32_t *w) {
#if SHADER_KIND == 0
  /* PSSLIntraSRT of prediction.cpp: counts0[8], wi_count, pass_offset. */
  memcpy((void *)&cb_counts0, w, 16);
  memcpy((void *)&cb_counts1, w + 4, 16);
  cb_wi_count = w[8];
  cb_pass_offset = (int)w[9];
#elif SHADER_KIND == 1
  cb_wi_count = w[0];
  cb_pass_offset = (int)w[1];
#elif SHADER_KIND == 3
  static_assert(sizeof(cb_lists) == 128, "lists"); /* intra_dispatch.rs */
  memcpy((void *)cb_lists, w, sizeof(cb_lists));
  cb_end = w[32];
#else
  cb_list_offset = w[0];
  cb_step = w[1];
  cb_passes = w[2];
  cb_stamp = w[3];
  cb_map_stride = w[4];
  cb_map_uv_offset = w[5];
  cb_intra_base = w[6];
  cb_reserved1 = w[7];
#endif
}

static void garbage(void *p, size_t size, uint64_t *state) {
  uint8_t *bytes = (uint8_t *)p;
  for (size_t i = 0; i + 4 <= size; i += 4) {
    *state = *state * 6364136223846793005ull + 1442695040888963407ull;
    const uint32_t v = (uint32_t)(*state >> 32);
    memcpy(bytes + i, &v, 4);
  }
}

static void scramble(uint64_t *state) {
#if SHADER_KIND == 3
  // Of 16 bits, as all of its words with one sample are: a directional block loads the word behind an edge and multiplies
  // it by 0, a product of 24 bits.
  garbage(gs_words.bytes(), gs_words.byte_size(), state);
  for (size_t i = 0; i < gs_words.byte_size() / 4; ++i) gs_words.data[i] &= 0xffff;
#elif SHADER_KIND == 0 && defined(SHADER_HBD)
  garbage(edges.bytes(), edges.byte_size(), state);
#elif SHADER_KIND == 0
  garbage(above.bytes(), above.byte_size(), state);
  garbage(left.bytes(), left.byte_size(), state);
#elif SHADER_KIND == 1 && defined(SHADER_HBD)
  garbage(unit_edges.bytes(), unit_edges.byte_size(), state);
  garbage(left_edges.bytes(), left_edges.byte_size(), state);
#elif defined(SHADER_FILTER_LEGACY)
  garbage(mem.bytes(), mem.byte_size(), state);
  garbage(loc_above.bytes(), loc_above.byte_size(), state);
  garbage(loc_left.bytes(), loc_left.byte_size(), state);
  garbage(loc_corner.bytes(), loc_corner.byte_size(), state);
#elif SHADER_KIND == 1
  garbage(unit_pairs.bytes(), unit_pairs.byte_size(), state);
  garbage(left_edges.bytes(), left_edges.byte_size(), state);
#else
  garbage(gs_sum_above.bytes(), gs_sum_above.byte_size(), state);
  garbage(gs_sum_left.bytes(), gs_sum_left.byte_size(), state);
  garbage(gs_sum_luma.bytes(), gs_sum_luma.byte_size(), state);
  garbage(gs_fi_bottom.bytes(), gs_fi_bottom.byte_size(), state);
  garbage(gs_fi_right.bytes(), gs_fi_right.byte_size(), state);
#endif
}

static void run(uint32_t group, uint32_t thread) {
#if SHADER_KIND == 0
  shader_main(uint3(group * 256 + thread, 0, 0)); /* numthreads(256, 1, 1), SV_DispatchThreadID */
#elif defined(SHADER_FILTER_LEGACY)
  /* numthreads(8, 8, 1): SV_DispatchThreadID, SV_GroupID */
  shader_main(uint3(group * 8 + (thread & 7), thread >> 3, 0), uint3(group, 0, 0));
#elif SHADER_KIND == 1
  /* numthreads(4, 8, 1): SV_GroupThreadID, SV_GroupID */
  shader_main(uint3(thread & 3, thread >> 2, 0), uint3(group, 0, 0));
#elif SHADER_KIND == 3
  shader_main(uint3(group, 0, 0), thread); /* numthreads(64, 1, 1): SV_GroupID, SV_GroupIndex */
#else
  shader_main(uint3(group, 0, 0), uint3(thread, 0, 0)); /* SV_GroupID, SV_GroupThreadID */
#endif
}

}  // namespace SHADER_NS

#if SHADER_KIND == 0
#define SHADER_THREADS 256
#elif defined(SHADER_FILTER_LEGACY)
#define SHADER_THREADS 64
#elif SHADER_KIND == 1
#define SHADER_THREADS 32
#elif SHADER_KIND == 3
#define SHADER_THREADS 64
#else
#define SHADER_THREADS 384
#endif

#if SHADER_KIND == 3 && defined(SHADER_HBD)
void intra_pred_record(const RecordInput &in, uint32_t out[4]) {
  const auto plane = [](const int *p) { return int4(p[0], p[1], p[2], p[3]); };
  const uint4 record =
      SHADER_NS::intra_record(in.place, in.flags, in.info, in.height_log, plane(in.plane), plane(in.luma), in.sample_log,
                              int2(in.steps[0], in.steps[1]), in.edge_filter);
  out[0] = record.x;
  out[1] = record.y;
  out[2] = record.z;
  out[3] = record.w;
}
#endif

extern const ShaderApi SHADER_API = {
  SHADER_THREADS, SHADER_NS::bind, SHADER_NS::set_common, SHADER_NS::set_srt, SHADER_NS::scramble, SHADER_NS::run,
};
