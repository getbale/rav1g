// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The inverse transform stage: the residual buffer is cleared, the transform blocks of the tiles are
//! sorted by transform size, and one dispatch per size transforms them. From `libav1/dx/transform.cpp`.

use std::ffi::c_int;

use super::core::{
    alloc_constant_bytes, alloc_constants, buffer, commands, layout, list_dispatches, perf_gpu_mark, pipeline,
    stage_dump_active, stage_dump_residuals,
};
use super::frame::joined_runs;
use super::tables::{TX_SIZE_HIGH, TX_SIZE_WIDE};
use super::types::Av1Core;
use crate::sys::{AV1_PERF_GPU_IDCT, TX_4X4, TX_4X8, TX_8X4, TX_8X8, TX_SIZES_ALL};

/// Transform types of the sort: the transform sizes and the lossless transform.
const TX_TYPES: usize = TX_SIZES_ALL as usize + 1;

/// Where the blocks of each type of a tile start in the sorted list: what `idct_sort_blocks.hlsl` has for every
/// tile of the frame.
type SortStarts = [c_int; TX_TYPES];
/// What a tile takes of the constants of its frame.
pub(crate) const TILE_CONSTANT_BYTES: usize = size_of::<SortStarts>();
/// What a 64x64 area whose residuals are cleared takes of them.
pub(crate) const AREA_CONSTANT_BYTES: usize = size_of::<u32>();

/// The constants of the transform shaders for the frame.
#[repr(C)]
struct IdctFrameData {
    planes: [[c_int; 4]; 3],
    bitdepth: c_int,
}

const _: () = assert!(TX_TYPES == 20);

/// Where the scans of each transform size start in `Av1Core::idct_scans` (three orders of 32-bit positions,
/// at a multiple of 256 bytes, as a constant block needs it), and the bytes of all of them at the end.
const SCAN_STARTS: [usize; TX_SIZES_ALL as usize + 1] = {
    let mut starts = [0; TX_SIZES_ALL as usize + 1];
    let mut size = 0;
    while size < TX_SIZES_ALL as usize {
        let bytes = (TX_SIZE_WIDE[size] * TX_SIZE_HIGH[size]) as usize * 3 * 4;
        starts[size + 1] = starts[size] + ((bytes + 255) & !255);
        size += 1;
    }
    starts
};
pub(crate) const SCAN_BYTES: usize = SCAN_STARTS[TX_SIZES_ALL as usize];

/// The three scan orders of every transform size, as the shaders index them. A transform 64 wide has
/// coefficients in its left half only; its scans count in rows of 32 and become rows of 64. A transform with a
/// side of 64 has coefficients in 32 of them only, and its scan is that of the 32: shorter than the block. The
/// positions behind the scan are never reached; they are 0.
pub(crate) fn fill_scans(bytes: &mut [u8]) {
    bytes.fill(0);
    for (tx_size, scans) in super::libaom::IDCT_SCANS.iter().enumerate() {
        let (block_w, block_h) = (TX_SIZE_WIDE[tx_size] as usize, TX_SIZE_HIGH[tx_size] as usize);
        for (order, &scan) in scans.iter().enumerate() {
            let start = SCAN_STARTS[tx_size] + order * block_w * block_h * 4;
            let (entries, _) = bytes[start..start + block_w * block_h * 4].as_chunks_mut::<4>();
            for (entry, &position) in entries.iter_mut().zip(scan) {
                let position = c_int::from(position);
                let index = if block_w > 32 { (position & 31) + (position / 32) * 64 } else { position };
                *entry = index.to_ne_bytes();
            }
        }
    }
}

/// The front of `av1_idct_run` of the C++: the residual buffer is cleared and the transform blocks of
/// the tiles are sorted by type. Neither reads anything another stage of the frame writes, so with the
/// merged front (`frame::record_front`) both run in the step of gen_pred_blocks and the list passes, and
/// [`idct_front_barrier`] goes with that step's barrier.
///
/// # Safety
/// `dec` is the decoder while it records a frame whose tiles are decoded; once per frame, before
/// [`idct_run`].
pub(crate) unsafe fn idct_front(dec: *mut Av1Core) {
    // SAFETY: the caller's contract: the frame data, its tiles, its frame buffer and the buffers and
    // pipelines of the decoder are live, and only this thread records.
    unsafe {
        let td = &mut *(*dec).curr_frame_data;
        let tiles = std::slice::from_raw_parts_mut(td.tile_data, td.tile_count as usize);

        // The counts of the tiles per transform type become where their blocks start in the sorted list:
        // type by type, in each type tile by tile.
        let mut offset = 0;
        for tx_type in 0..=TX_TYPES {
            for tile in tiles.iter_mut() {
                let count = tile.idct_blocks_sizes[tx_type];
                tile.idct_blocks_sizes[tx_type] = offset;
                offset += count;
            }
        }

        let lib = (*dec).shader_lib;
        let commands = commands(dec);
        let residuals = buffer((*dec).idct_residuals);
        let blocks = buffer((*dec).idct_blocks);
        let frame_buffer = &*td.frame_buffer;

        commands.set_layout(layout(&raw const (*lib).sig_idct_front));
        // The transforms write the blocks that have coefficients, and the predictions read the residuals of
        // every block without `skip`. So the 64x64 areas with such a block are cleared, with their chroma
        // (a stage dump of the residuals shows the planes, so it gets all of them cleared).
        let all = stage_dump_active(dec);
        let areas = || super::residual::clear_list(&td.residual_areas, td.residual_cols, all);
        let count = areas().count();
        if count != 0 {
            let list = alloc_constant_bytes(&mut td.command_buffer, AREA_CONSTANT_BYTES * count);
            let words = std::slice::from_raw_parts_mut(list.data.cast::<u32>(), count);
            words.iter_mut().zip(areas()).for_each(|(word, area)| *word = area);
            commands.set_pipeline(pipeline(&raw const (*lib).shader_fill_buffer));
            commands.bind_read(1, list.location);
            commands.bind_write(2, residuals.location());
            let [y, u, v] = &frame_buffer.planes;
            commands.set_inline_constants(3, &[y.res_stride, u.res_stride, u.res_offset, v.res_offset], 0);
            commands.dispatch(count as u32, 1, 1);
        }

        commands.set_pipeline(pipeline(&raw const (*lib).shader_idct_sort));
        // The records of the tiles: the pool of all frames, where a tile's records are in pieces: a
        // dispatch for each run of pieces that follow each other.
        commands.bind_read(0, buffer(td.parse_buffers[super::pool::Kind::Txb as usize]).location());
        // The starts of all tiles in one table, 80 bytes a tile: a decoder for 3840x2160 takes frames of up to 2,040
        // tiles, and the constants of a frame have a fixed size.
        let starts = alloc_constant_bytes(&mut td.command_buffer, TILE_CONSTANT_BYTES * tiles.len());
        commands.bind_read(1, starts.location);
        commands.bind_write(2, blocks.location());
        for (index, tile) in tiles.iter().enumerate() {
            starts.data.cast::<SortStarts>().add(index).write(std::array::from_fn(|t| tile.idct_blocks_sizes[t]));
            for run in joined_runs(&td.pieces[index].txb) {
                if run.count != 0 {
                    commands.set_inline_constants(3, &[run.count, run.first, index as c_int], 0);
                    commands.dispatch(((run.count + 63) / 64) as u32, 1, 1);
                }
            }
        }
    }
}

/// The barrier behind [`idct_front`]: the sorted list and the cleared residuals, for the transforms.
///
/// # Safety
/// `dec` is the decoder while it records a frame.
pub(crate) unsafe fn idct_front_barrier(dec: *mut Av1Core) {
    // SAFETY: the caller's contract.
    unsafe { commands(dec).write_barrier2(buffer((*dec).idct_blocks), buffer((*dec).idct_residuals)) };
}

/// `av1_idct_run` of the C++, behind [`idct_front`] and its barrier: one dispatch per transform type.
///
/// # Safety
/// `dec` is the decoder while it records a frame whose tiles are decoded, after [`idct_front`].
pub(crate) unsafe fn idct_run(dec: *mut Av1Core) {
    // SAFETY: the caller's contract: the frame data, its tiles, its frame buffer and the buffers and
    // pipelines of the decoder are live, and only this thread records.
    unsafe {
        let td = &mut *(*dec).curr_frame_data;
        let tiles = std::slice::from_raw_parts_mut(td.tile_data, td.tile_count as usize);
        let lib = (*dec).shader_lib;
        let commands = commands(dec);
        let residuals = buffer((*dec).idct_residuals);
        let blocks = buffer((*dec).idct_blocks);
        let scans = buffer((*dec).idct_scans);
        let frame_buffer = &*td.frame_buffer;

        let frame = alloc_constants::<IdctFrameData>(&mut td.command_buffer);
        for plane in 0..3 {
            (*frame.data).planes[plane][0] = frame_buffer.planes[plane].res_stride;
            (*frame.data).planes[plane][1] = frame_buffer.planes[plane].res_offset;
        }
        (*frame.data).bitdepth = td.bitdepth;

        commands.set_layout(layout(&raw const (*lib).sig_idct));
        commands.bind_read(0, blocks.location());
        commands.bind_write(1, residuals.location());
        commands.bind_write(2, buffer(td.parse_buffers[super::pool::Kind::Coefs as usize]).location());
        commands.bind_constants(4, frame.location);
        // The start of each type in the list of the frame: where the first tile of `idct_front`'s order
        // starts it, which is the smallest start of the type over the tiles. Not `tiles[0]`: gen_pred_blocks
        // moves the tile with the most intra iterations to the front, and with the merged front it does so
        // after the sort's starts were set.
        let starts: [c_int; TX_TYPES + 1] =
            std::array::from_fn(|t| tiles.iter().map(|tile| tile.idct_blocks_sizes[t]).min().unwrap_or(0));
        for tx_type in 0..TX_TYPES {
            let offset = starts[tx_type];
            let count = starts[tx_type + 1] - offset;
            if count == 0 {
                continue;
            }
            let shader = pipeline(&raw const (*lib).shader_idct[tx_type]);
            if matches!(tx_type as c_int, TX_4X4 | TX_4X8 | TX_8X4 | TX_8X8) {
                // One lane per block; the small kernels encode the scans in the shader.
                commands.set_pipeline(shader);
                for (first, count) in list_dispatches(count, 1) {
                    commands.set_inline_constants(5, &[offset + first, count], 0);
                    commands.dispatch((count as u32).div_ceil(64), 1, 1);
                }
                continue;
            }
            // The lossless transform is 4x4.
            let tx_size = if tx_type == TX_SIZES_ALL as usize { TX_4X4 as usize } else { tx_type };
            let block_w = TX_SIZE_WIDE[tx_size] as usize;
            let block_h = TX_SIZE_HIGH[tx_size] as usize;
            let work_items_per_block = block_w.min(block_h) as c_int;
            commands.set_pipeline(shader);
            commands.bind_constants(3, scans.location().offset(SCAN_STARTS[tx_size] as u64));
            for (first, count) in list_dispatches(count, work_items_per_block) {
                let threads = work_items_per_block * count;
                commands.set_inline_constants(5, &[offset + first, threads], 0);
                commands.dispatch((threads as u32).div_ceil(64), 1, 1);
            }
        }
        commands.write_barrier(residuals);
        perf_gpu_mark(dec, AV1_PERF_GPU_IDCT);
        stage_dump_residuals(dec, c"idct");
    }
}
