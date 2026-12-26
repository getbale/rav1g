/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// WebGPU / WGSL uniform-control-flow diagonal loop for intra_filter_hbd.hlsl.
// Included only under -DRAV1G_WGSL so D3D12, shader-regs, and intra_check are unchanged.
// Uses gs_buf (RWByteAddressBuffer at u1) + DeviceMemoryBarrierWithGroupSync() instead of groupshared.
// Max diagonals = max_columns (8) + max_rows (16) - 1 = 23.
[loop] for (uint diagonal = 0; diagonal < 23; ++diagonal) {
  DeviceMemoryBarrierWithGroupSync();
  if (diagonal < diagonals) {
    const int above0 = (int)FGS_LOAD(at - FILTER_ROW + 4);
    const int above1 = (int)FGS_LOAD(at - FILTER_ROW + 5);
    const int above2 = (int)FGS_LOAD(at - FILTER_ROW + 6);
    const int above3 = (int)FGS_LOAD(at - FILTER_ROW + 7);
    const int left0 = (int)FGS_LOAD(at - FILTER_UNIT + 3);
    const int left1 = (int)FGS_LOAD(at - FILTER_UNIT + 7);
    const int sum = 8 + i24(taps0.x) * i24(corner) + i24(taps0.y) * i24(above0) + i24(taps0.z) * i24(above1) +
                    i24(taps0.w) * i24(above2) + i24(taps1.x) * i24(above3) + i24(taps1.y) * i24(left0) +
                    i24(taps1.z) * i24(left1);
    FGS_STORE(diagonal >= column ? at + (lane & 7) : FILTER_WORDS + lane, (uint)clamp(sum >> 4, 0, PIXEL_MAX));
    corner = left1;
    at += FILTER_ROW;
  }
}
