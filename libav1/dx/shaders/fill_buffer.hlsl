/*
 * Copyright 2020 Google LLC
 *
 */

/*
 * Copyright (c) 2020, Alliance for Open Media. All rights reserved
 *
 * This source code is subject to the terms of the BSD 2 Clause License and
 * the Alliance for Open Media Patent License 1.0. If the BSD 2 Clause License
 * was not distributed with this source code in the LICENSE file, you can
 * obtain it at www.aomedia.org/license/software. If the Alliance for Open
 * Media Patent License 1.0 was not distributed with this source code in the
 * PATENTS file, you can obtain it at www.aomedia.org/license/patent.
 */

// Clears the residuals of the 64x64 luma areas of a list, with their two 32x32 chroma areas: a group an area,
// a lane a row of luma and a row of one chroma plane. The list has the areas with a block that has residuals
// (`transform::idct_front`).
RWByteAddressBuffer dst : register(u0);

cbuffer cb_clear_data : register(b0) {
  uint4 cb_planes;       // the strides of luma and chroma, the offsets of U and V (luma starts at 0)
  uint4 cb_areas[4095];  // column | row << 16 of each area, four in a vector
};

[numthreads(64, 1, 1)] void main(uint group : SV_GroupID, uint lane : SV_GroupIndex) {
  const uint area = cb_areas[group >> 2][group & 3];
  const uint col = area & 0xffff;
  const uint row = area >> 16;
  const uint luma = col * 128 + (row * 64 + lane) * cb_planes.x;
  [unroll] for (uint i = 0; i < 8; ++i) dst.Store4(luma + i * 16, uint4(0, 0, 0, 0));
  const uint chroma = (lane < 32 ? cb_planes.z : cb_planes.w) + col * 64 + (row * 32 + (lane & 31)) * cb_planes.y;
  [unroll] for (uint j = 0; j < 4; ++j) dst.Store4(chroma + j * 16, uint4(0, 0, 0, 0));
}
