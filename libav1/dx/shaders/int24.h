/*
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
 * Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
 * file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
 * License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
 * www.aomedia.org/license/patent.
 */

// Factors of a product that fit 24 bits, said in a way the driver's compiler can see.
//
// The console's GPU multiplies two integers of 32 bits at a quarter of the rate of its other instructions
// (RDNA2: v_mul_lo_u32). Two that fit 24 bits it multiplies at full rate and adds a third value in the same
// instruction (v_mad_i32_i24, v_mad_u32_u24), and what comes out has 32 bits as before. The compiler takes the
// fast one only where it sees that both factors fit. It sees that of a constant and of a field cut out of a
// word, but not of a value out of a constant buffer, out of group memory or from a load of a whole word, and
// the filters of the decoder multiply little else.
//
// i24() is for values from -2^23 to 2^23 - 1, u24() for those from 0 to 2^24 - 1: any other comes back changed.
// Neither leaves an instruction where the value goes into a product, because the fast one reads only the low 24
// bits of its factors. The numbers: docs/gpu-av1-decoder.md, "Products of 24 bits".
//
// i22() is for the values of a butterfly, a * w + b * w: the compiler makes (a + b) * w of it, and the sum has to
// be seen to fit as well. It is for values from -2^21 to 2^21 - 1.

int i24(int value) { return (value << 8) >> 8; }
int2 i24(int2 value) { return (value << 8) >> 8; }
int3 i24(int3 value) { return (value << 8) >> 8; }
int4 i24(int4 value) { return (value << 8) >> 8; }

uint u24(uint value) { return value & 0xffffffu; }
uint2 u24(uint2 value) { return value & 0xffffffu; }
uint3 u24(uint3 value) { return value & 0xffffffu; }

int i22(int value) { return (value << 10) >> 10; }
