// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! Byte strides and offsets of the 16-bit residual planes of a coded 4:2:0 frame.

use std::ffi::c_int;
use std::mem::size_of;

/// The layout includes the full last superblock of each plane. Chroma has half the dimensions
/// of luma (rounded up) and uses the same 128-sample alignment.
pub(crate) fn plane_layout(width: c_int, height: c_int) -> [(c_int, c_int); 3] {
    let align = |samples: c_int| (samples + 127) & !127;
    let bpp = size_of::<i16>() as c_int;
    let y_stride = bpp * align(width);
    let uv_stride = bpp * align((width + 1) / 2);
    let u = y_stride * align(height);
    let v = u + uv_stride * align((height + 1) / 2);
    [(y_stride, 0), (uv_stride, u), (uv_stride, v)]
}

/// End of V, which has the same stride and height as U.
pub(crate) fn frame_bytes(u_offset: c_int, v_offset: c_int) -> usize {
    v_offset as usize + (v_offset - u_offset) as usize
}

/// The 64x64 luma areas of the planes, with 32x32 samples of each chroma plane: how many in a row, and rows.
pub(crate) fn areas(width: c_int, height: c_int) -> (c_int, c_int) {
    (((width + 127) & !127) >> 6, ((height + 127) & !127) >> 6)
}

/// What `fill_buffer.hlsl` has for the areas it clears: the column of an area and, 16 bits up, its row. Those of
/// `used` (a byte an area, `cols` in a row: `av1_frame_thread_data::residual_areas`), or all of them.
pub(crate) fn clear_list(used: &[u8], cols: c_int, all: bool) -> impl Iterator<Item = u32> {
    let cols = cols as u32;
    (0u32..)
        .zip(used)
        .filter(move |&(_, &used)| all || used != 0)
        .map(move |(area, _)| (area % cols) | ((area / cols) << 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The original frame.rs layout and allocation formula, including the intermediate rounding to 8.
    fn original_layout(width: c_int, height: c_int) -> ([(c_int, c_int); 3], usize) {
        let y_width = (width + 7) & !7;
        let y_height = (height + 7) & !7;
        let y_stride = 2 * ((y_width + 127) & !127);
        let uv_stride = 2 * (((y_width >> 1) + 127) & !127);
        let u = y_stride * ((y_height + 127) & !127);
        let chroma_bytes = uv_stride * (((y_height >> 1) + 127) & !127);
        let v = u + chroma_bytes;
        ([(y_stride, 0), (uv_stride, u), (uv_stride, v)], (v + chroma_bytes) as usize)
    }

    fn random(state: &mut u32, range: u32) -> u32 {
        *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (*state >> 8) % range
    }

    #[test]
    fn layouts_match_the_original() {
        let mut seed = 0x38b96d09;
        let edges = [1, 7, 8, 63, 64, 65, 127, 128, 129, 255, 256, 257, 2160, 3840];
        let edge_cases = edges.iter().flat_map(|&w| edges.iter().map(move |&h| (w, h)));
        let random_cases =
            (0..8192).map(|_| (1 + random(&mut seed, 4096) as c_int, 1 + random(&mut seed, 2304) as c_int));
        for (w, h) in edge_cases.chain(random_cases) {
            let (original, bytes) = original_layout(w, h);
            let layout = plane_layout(w, h);
            assert_eq!(layout, original);
            assert_eq!(frame_bytes(layout[1].1, layout[2].1), bytes);
            assert_eq!(bytes % 16, 0);
        }
    }

    /// What a group of `fill_buffer.hlsl` writes for a word of the list.
    fn clear_area(buffer: &mut [u8], planes: &[(c_int, c_int); 3], word: u32) {
        let (col, row) = ((word & 0xffff) as usize, (word >> 16) as usize);
        let [(y_stride, _), (uv_stride, u), (_, v)] = planes.map(|(stride, offset)| (stride as usize, offset as usize));
        let mut store = |at: usize| buffer[at..at + 16].fill(0);
        for lane in 0..64 {
            let luma = col * 128 + (lane & 7) * 16 + (row * 64 + (lane >> 3)) * y_stride;
            (0..64).step_by(8).for_each(|i| store(luma + i * y_stride));
            let chroma = col * 64 + (lane & 3) * 16 + (row * 32 + (lane >> 2)) * uv_stride;
            for j in (0..32).step_by(16) {
                store(u + chroma + j * uv_stride);
                store(v + chroma + j * uv_stride);
            }
        }
    }

    /// The bytes of a sample's 4 neighbours in a row, for luma or chroma at half its position: a load of a prediction.
    fn load(planes: &[(c_int, c_int); 3], plane: usize, x: usize, y: usize) -> std::ops::Range<usize> {
        let (stride, offset) = planes[plane];
        let (x, y) = if plane == 0 { (x, y) } else { (x / 2, y / 2) };
        let at = offset as usize + y * stride as usize + (x & !3) * 2;
        at..at + 8
    }

    #[test]
    fn clears_what_the_predictions_read_on_slot_reuse() {
        let (max_width, max_height) = (512, 640);
        let (_, allocated) = original_layout(max_width, max_height);
        // The memory is that of a back buffer: what a frame finds there is what the one before left.
        let mut memory = vec![0xcd; allocated];
        let mut seed = 0x6d538c54;
        // Alternate growth and shrinkage, including an odd crop and a minimum-sized frame.
        let sizes = [(512, 640), (131, 127), (1, 1), (256, 257), (385, 513), (383, 65), (512, 640)];
        for (frame, (w, h)) in sizes.into_iter().cycle().take(21).enumerate() {
            let planes = plane_layout(w, h);
            let (cols, rows) = areas(w, h);
            // Up to the end of the last superblock of 128x128, where a block may reach.
            let (coded_w, coded_h) = (((w + 127) & !127) as usize, ((h + 127) & !127) as usize);
            assert_eq!((cols as usize * 64, rows as usize * 64), (coded_w, coded_h));
            // Every third frame clears all, as one with a stage dump; the others the areas with residuals.
            let all = frame % 3 == 0;
            let used: Vec<u8> = (0..cols * rows).map(|_| u8::from(random(&mut seed, 3) == 0)).collect();
            let before = memory.clone();
            clear_list(&used, cols, all).for_each(|word| clear_area(&mut memory, &planes, word));
            for y in 0..coded_h {
                for x in (0..coded_w).step_by(8) {
                    let cleared = all || used[(y / 64) * cols as usize + x / 64] != 0;
                    for plane in 0..3 {
                        let bytes = load(&planes, plane, x, y);
                        if cleared {
                            assert_eq!(memory[bytes], [0; 8], "{w}x{h}, plane {plane}, {x}, {y}");
                        } else {
                            assert_eq!(memory[bytes.clone()], before[bytes], "{w}x{h}, plane {plane}, {x}, {y}");
                        }
                    }
                }
            }
            // The transforms write, the filters and the output after them write over everything.
            memory.fill(1 + random(&mut seed, 255) as u8);
        }
    }
}
