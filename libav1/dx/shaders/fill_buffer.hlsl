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

// Clears the residuals of the 64x64 luma areas of a list, with their two 32x32 chroma areas: a group an area.
// The list has the areas with a block that has residuals (`transform::idct_front`).
//
// A store of a wave writes whole rows of the area, 8 of luma or 16 of a chroma plane: 1 KiB in lines of 128 bytes.
// With a row a lane every store touched 64 lines, and the same bytes took nearly three times as long on the console.
ByteAddressBuffer areas : register(t1);  // column | row << 16 of each area
RWByteAddressBuffer dst : register(u0);

cbuffer cb_clear_data : register(b0) {
  uint4 cb_planes;  // the strides of luma and chroma, the offsets of U and V (luma starts at 0)
};

[numthreads(64, 1, 1)] void main(uint group : SV_GroupID, uint lane : SV_GroupIndex) {
  const uint area = areas.Load(group * 4);
  const uint col = area & 0xffff;
  const uint row = area >> 16;
  const uint4 zero = uint4(0, 0, 0, 0);
  // 8 lanes a row of luma, 128 bytes.
  const uint luma = col * 128 + (lane & 7) * 16 + (row * 64 + (lane >> 3)) * cb_planes.x;
  [unroll] for (uint i = 0; i < 64; i += 8) dst.Store4(luma + i * cb_planes.x, zero);
  // 4 lanes a row of chroma, 64 bytes.
  const uint chroma = col * 64 + (lane & 3) * 16 + (row * 32 + (lane >> 2)) * cb_planes.y;
  [unroll] for (uint j = 0; j < 32; j += 16) {
    dst.Store4(cb_planes.z + chroma + j * cb_planes.y, zero);
    dst.Store4(cb_planes.w + chroma + j * cb_planes.y, zero);
  }
}
