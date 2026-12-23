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

#define Types 20
#define TypeMask 0xff
#define TypeSize 8

cbuffer cb_sort_data : register(b0) {
  uint cb_count;
  uint cb_src_offset;
  uint cb_tile;
};

ByteAddressBuffer src : register(t0);
// Where the blocks of each type start in the sorted list: Types words for every tile of the frame.
ByteAddressBuffer starts : register(t1);
RWByteAddressBuffer dst : register(u0);

[numthreads(64, 1, 1)] void main(uint3 thread
                                 : SV_DispatchThreadID) {
  if (thread.x >= cb_count) return;
  int4 block = src.Load4((thread.x + cb_src_offset) * 16);
  uint type = block.w & TypeMask;
  uint offset = block.w >> TypeSize;
  if (type >= Types) return;

  // The compiler makes the load unconditional, also for a thread behind the records, which has any type.
  uint index = starts.Load(4 * (cb_tile * Types + min(type, Types - 1))) + offset;
  dst.Store4(index * 16, block);
}
