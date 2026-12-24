/*
 * The shader as a translation unit. run.sh builds this file once for 8 and once for 10 bits:
 *   SHADER_FILE    the generated C++ of the shader
 *   SHADER_NS      namespace for its globals
 *   SHADER_API     name of the exported ShaderApi
 *   SHADER_RECORD  defined in one of the two: the one that exports intra_pred_record()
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
#ifndef SHADER_NO_WEDGE
  wedge_mask.ptr = b->wedge;
  wedge_mask.size = b->wedge_size;
#endif
  dst_frame.ptr = b->frame;
  dst_frame.size = b->frame_size;
}

static void set_common(const IntraConsts *c) {
  static_assert(sizeof(cb_planes) == sizeof(c->planes), "planes");
  static_assert(sizeof(cb_flags) == sizeof(c->flags), "flags");
  static_assert(sizeof(cb_filter) == sizeof(c->filter), "filter");
  static_assert(sizeof(cb_sm_weight_arrays) == sizeof(c->sm_weight_arrays), "smooth weights");
  static_assert(sizeof(cb_smooth_rows) == sizeof(c->smooth_rows), "smooth rows");
  memcpy((void *)cb_planes, c->planes, sizeof(cb_planes));
  memcpy((void *)&cb_flags, c->flags, sizeof(cb_flags));
  memcpy((void *)cb_filter, c->filter, sizeof(cb_filter));
  memcpy((void *)cb_sm_weight_arrays, c->sm_weight_arrays, sizeof(cb_sm_weight_arrays));
  memcpy((void *)cb_smooth_rows, c->smooth_rows, sizeof(cb_smooth_rows));
}

static void set_step(const uint32_t *w) {
  static_assert(sizeof(cb_lists) == 128, "lists"); /* intra_dispatch.rs */
  memcpy((void *)cb_lists, w, sizeof(cb_lists));
  cb_end = w[32];
}

// Garbage of 16 bits, as all words with one sample are: a directional block loads the word behind an edge and multiplies it
// by 0, a product of 24 bits.
static void scramble(uint64_t *state) {
  uint32_t *words = (uint32_t *)gs_words.bytes();
  for (size_t i = 0; i < gs_words.byte_size() / 4; ++i) {
    *state = *state * 6364136223846793005ull + 1442695040888963407ull;
    words[i] = (uint32_t)(*state >> 48);
  }
}

static void run(uint32_t group, uint32_t thread) {
  shader_main(uint3(group, 0, 0), thread); /* numthreads(64, 1, 1): SV_GroupID, SV_GroupIndex */
}

}  // namespace SHADER_NS

#ifdef SHADER_RECORD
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
  SHADER_NS::bind, SHADER_NS::set_common, SHADER_NS::set_step, SHADER_NS::scramble, SHADER_NS::run,
};
