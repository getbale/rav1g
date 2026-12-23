// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The deblocking loop filter stage: two shaders list the edges of the frame from its mode info, then
//! the vertical edges are filtered in one pass and the horizontal ones in another. From
//! `av1_loopfilter_gpu` of `libav1/dx/loopfilters.cpp`, which took two passes for the vertical edges.

use std::ffi::c_int;

use super::core::{
    Constants, alloc_constants, buffer, commands, perf_gpu_mark, pipeline, stage_dump_active, stage_dump_constants,
    stage_dump_data, stage_dump_fb,
};
use super::types::{Av1Core, av1_stage_dump_region};
use crate::sys::{AV1_COMMON, AV1_PERF_GPU_LF_HORZ, AV1_PERF_GPU_LF_VERT, MACROBLOCKD};

/// The constants of the filter shaders.
#[repr(C)]
struct LoopfilterData {
    planes: [[c_int; 4]; 3],
    limits: [[c_int; 4]; 64],
}

// The new list shaders index the Rust grid directly as dwords.
const _: () = assert!(crate::sys::MI_GRID_ENTRY_BYTES == 4);

/// The constants of the two shaders that list the edges.
#[repr(C)]
struct GenLfData {
    mi_stride: c_int,
    mi_addr_base: c_int,
    delta_q_info_delta_lf_present_flag: c_int,
    delta_q_info_delta_lf_multi: c_int,
    lf_mode_ref_delta_enabled: c_int,
    mi_grid_entry: u32,
    mi_grid_last: u32,
    r: c_int,

    lf_filter_level: [c_int; 2],
    lf_filter_level_u: c_int,
    lf_filter_level_v: c_int,

    lf_mode_deltas: [[c_int; 4]; 2],
    lf_ref_deltas: [[c_int; 4]; 8],
    seg_features: [[c_int; 4]; 8],
    seg_data: [[[c_int; 4]; 8]; 8],
    lfi_n_lvl: [[[[[c_int; 4]; 2]; 8]; 8]; 3],
}

/// The sizes of the frame's edge lists: six lists of blocks, vertical edges of Y, U, V (a block is 64
/// columns by 4 rows), then horizontal edges of Y, U, V (4 columns by 64 rows).
struct LfLayout {
    mi_cols: [c_int; 3],
    mi_rows: [c_int; 3],
    blk_cols: [c_int; 6],
    blk_count: [c_int; 6],
    blk_offsets: [c_int; 6],
    /// Whether a plane is filtered: a plane whose level is 0 is not.
    filtered: [bool; 3],
}

impl LfLayout {
    /// # Safety
    /// `td` is the slot of a frame with its frame buffer.
    unsafe fn new(cm: &AV1_COMMON, td: &crate::host::types::av1_frame_thread_data) -> Self {
        // SAFETY: the caller's contract.
        let dst = unsafe { &*td.dst_frame_buffer };
        let lf = &cm.lf;
        let mi_cols_y = cm.mi_cols.min((dst.y_crop_width + 3) >> 2);
        let mi_rows_y = cm.mi_rows.min((dst.y_crop_height + 3) >> 2);
        let mi_cols_uv = ((cm.mi_cols + 1) >> 1).min((dst.uv_crop_width + 3) >> 2);
        let mi_rows_uv = ((cm.mi_rows + 1) >> 1).min((dst.uv_crop_height + 3) >> 2);
        let blk_cols =
            [(mi_cols_y + 15) >> 4, (mi_cols_uv + 15) >> 4, (mi_cols_uv + 15) >> 4, mi_cols_y, mi_cols_uv, mi_cols_uv];
        let blk_count = [
            blk_cols[0] * mi_rows_y,
            blk_cols[1] * mi_rows_uv,
            blk_cols[2] * mi_rows_uv,
            blk_cols[3] * ((mi_rows_y + 15) >> 4),
            blk_cols[4] * ((mi_rows_uv + 15) >> 4),
            blk_cols[5] * ((mi_rows_uv + 15) >> 4),
        ];
        let mut blk_offsets = [0; 6];
        for i in 1..6 {
            blk_offsets[i] = blk_offsets[i - 1] + blk_count[i - 1];
        }
        Self {
            mi_cols: [mi_cols_y, mi_cols_uv, mi_cols_uv],
            mi_rows: [mi_rows_y, mi_rows_uv, mi_rows_uv],
            blk_cols,
            blk_count,
            blk_offsets,
            filtered: [true, lf.filter_level_u != 0, lf.filter_level_v != 0],
        }
    }
}

/// The groups that filter the vertical edges of a plane of `area_cols` areas of 64x64 samples in a row and
/// `mi_rows` rows of blocks: one for an area (`loopfilter_vert_main.h`).
fn vertical_groups(area_cols: c_int, mi_rows: c_int) -> u32 {
    (area_cols * ((mi_rows + 15) >> 4)) as u32
}

/// The groups that list them: one for four areas side by side (`gen_lf_blocks.h`).
fn vertical_list_groups(area_cols: c_int, mi_rows: c_int) -> u32 {
    (((area_cols + 3) >> 2) * ((mi_rows + 15) >> 4)) as u32
}

/// The edge lists of a frame, written by [`loopfilter_lists`] and filtered by [`loopfilter_gpu`]: the
/// constants of the list shaders, which the stage dump takes.
pub(crate) struct LfLists {
    gen_constants: Constants<GenLfData>,
}

/// Whether the frame has a loop filter (AV1 7.14.1: nothing is filtered when both luma levels are 0).
pub(crate) fn loopfilter_on(cm: &AV1_COMMON) -> bool {
    cm.lf.filter_level[0] != 0 || cm.lf.filter_level[1] != 0
}

/// The first part of `av1_loopfilter_gpu` of the C++: the filter levels of the frame, and the two
/// shaders that list its edges from the mode info, without a barrier behind them. The lists depend on
/// the mode info alone, so with the merged front (`frame::record_front`) they are written in the step of
/// gen_pred_blocks, and [`loopfilter_lists_barrier`] goes with that step's barrier. None for a frame
/// without the filter.
///
/// # Safety
/// `dec` is the decoder while it records a frame; `cm` and `xd` are those of the frame; once per frame.
pub(crate) unsafe fn loopfilter_lists(dec: *mut Av1Core, cm: *mut AV1_COMMON, xd: *mut MACROBLOCKD) -> Option<LfLists> {
    // SAFETY: the caller's contract: the frame data, the frame buffers, the buffers and pipelines of the
    // decoder and the frame header are live, and only this thread records.
    unsafe {
        if !loopfilter_on(&*cm) {
            return None;
        }
        // The filter levels of the frame by segment, reference and mode.
        super::libaom::loop_filter_frame_init(&mut *cm);
        let cm = &*cm;
        let lf = &cm.lf;

        let td = &mut *(*dec).curr_frame_data;
        let lib = (*dec).shader_lib;
        let commands = commands(dec);
        let lf_blocks = buffer((*dec).loopfilter_blocks);
        let LfLayout { mi_cols, mi_rows, blk_cols, blk_offsets, filtered, .. } = LfLayout::new(cm, td);

        let gen_constants = alloc_constants::<GenLfData>(&mut td.command_buffer);
        let gen_data = gen_constants.data;
        (*gen_data).mi_stride = cm.mi_stride;
        // The grid: entries of four bytes, the place of a record in the pool above this base.
        (*gen_data).mi_addr_base = crate::sys::MI_GRID_BASE as c_int;
        (*gen_data).mi_grid_entry = crate::sys::MI_GRID_ENTRY_BYTES;
        // The last entry of the slot's grid: a load of the shaders that is not in the grid reads it.
        (*gen_data).mi_grid_last = ((*td.mode_info_grid).size / size_of::<crate::sys::MiGridEntry>() - 1) as u32;
        (*gen_data).delta_q_info_delta_lf_multi = cm.delta_q_info.delta_lf_multi;
        (*gen_data).delta_q_info_delta_lf_present_flag = cm.delta_q_info.delta_lf_present_flag;
        (*gen_data).lf_mode_ref_delta_enabled = c_int::from(lf.mode_ref_delta_enabled);
        (*gen_data).lf_filter_level[0] = lf.filter_level[0];
        (*gen_data).lf_filter_level[1] = lf.filter_level[1];
        (*gen_data).lf_filter_level_u = lf.filter_level_u;
        (*gen_data).lf_filter_level_v = lf.filter_level_v;
        (*gen_data).lf_mode_deltas[0][0] = c_int::from(lf.mode_deltas[0]);
        (*gen_data).lf_mode_deltas[1][0] = c_int::from(lf.mode_deltas[1]);
        for i in 0..8 {
            (*gen_data).lf_ref_deltas[i][0] = c_int::from(lf.ref_deltas[i]);
        }
        for i in 0..8 {
            (*gen_data).seg_features[i][0] = (*xd).lossless[i];
            (*gen_data).seg_features[i][1] = if cm.seg.enabled != 0 { cm.seg.feature_mask[i] as c_int } else { 0 };
            for j in 0..8 {
                (*gen_data).seg_data[i][j][0] = c_int::from(cm.seg.feature_data[i][j]);
            }
        }
        for p in 0..3 {
            for s in 0..8 {
                for r in 0..8 {
                    for m in 0..2 {
                        (*gen_data).lfi_n_lvl[p][s][r][m][0] = c_int::from(cm.lf_info.lvl[p][s][0][r][m]);
                        (*gen_data).lfi_n_lvl[p][s][r][m][1] = c_int::from(cm.lf_info.lvl[p][s][1][r][m]);
                    }
                }
            }
        }

        let shader = pipeline(&raw const (*lib).shader_gen_lf_vert);
        commands.set_layout(shader.layout());
        commands.bind_read(0, buffer(td.parse_buffers[super::pool::Kind::ModeInfo as usize]).location());
        commands.bind_read(1, buffer(td.mode_info_grid).location());
        commands.bind_write(2, lf_blocks.location());
        commands.bind_constants(3, gen_constants.location);

        commands.set_pipeline(shader);
        for plane in (0..3).filter(|&plane| filtered[plane]) {
            let (mi_cols, mi_rows) = (mi_cols[plane], mi_rows[plane]);
            // wicount (not read by this shader), mi_cols, mi_rows, plane, dst_offset, dst_stride
            let inline = [0, mi_cols, mi_rows, plane as c_int, blk_offsets[plane] * 32, blk_cols[plane] * 32];
            commands.set_inline_constants(4, &inline, 0);
            commands.dispatch(vertical_list_groups(blk_cols[plane], mi_rows), 1, 1);
        }
        commands.set_pipeline(pipeline(&raw const (*lib).shader_gen_lf_hor));
        for plane in (0..3).filter(|&plane| filtered[plane]) {
            let (mi_cols, mi_rows) = (mi_cols[plane], mi_rows[plane]);
            let wicount = mi_cols * ((mi_rows + 15) >> 4);
            let inline =
                [wicount, mi_cols, mi_rows, plane as c_int, blk_offsets[plane + 3] * 32, blk_cols[plane + 3] * 2];
            commands.set_inline_constants(4, &inline, 0);
            commands.dispatch(((wicount + 63) >> 6) as u32, 1, 1);
        }
        Some(LfLists { gen_constants })
    }
}

/// The barrier behind [`loopfilter_lists`].
///
/// # Safety
/// `dec` is the decoder while it records a frame.
pub(crate) unsafe fn loopfilter_lists_barrier(dec: *mut Av1Core) {
    // SAFETY: the caller's contract.
    unsafe { commands(dec).write_barrier(buffer((*dec).loopfilter_blocks)) };
}

/// `av1_loopfilter_gpu` of the C++: records the stage for the frame of the current command list.
/// `lists`: the edge lists [`loopfilter_lists`] has written in front of this, behind their barrier (the
/// merged front, `frame::record_front`); None for a frame without the filter.
///
/// # Safety
/// `dec` is the decoder while it records a frame; `cm` is the frame's.
pub(crate) unsafe fn loopfilter_gpu(dec: *mut Av1Core, cm: *mut AV1_COMMON, lists: Option<LfLists>) {
    // SAFETY: the caller's contract: the frame data, the frame buffers, the buffers and pipelines of the
    // decoder and the frame header are live, and only this thread records.
    unsafe {
        let Some(lists) = lists else {
            debug_assert!(!loopfilter_on(&*cm));
            return;
        };
        let gen_constants = lists.gen_constants;
        let cm = &*cm;

        let td = &mut *(*dec).curr_frame_data;
        let commands = commands(dec);
        let lf_blocks = buffer((*dec).loopfilter_blocks);
        let frame_buffers = buffer((*dec).frame_buffer_pool);
        let lf_layout = LfLayout::new(cm, td);
        let LfLayout { blk_cols, blk_count, blk_offsets, .. } = lf_layout;
        let mi_cols = |plane: usize| lf_layout.mi_cols[plane];
        let mi_rows = |plane: usize| lf_layout.mi_rows[plane];
        let filtered = |plane: usize| lf_layout.filtered[plane];

        let constants = alloc_constants::<LoopfilterData>(&mut td.command_buffer);
        let data = constants.data;
        let frame_buffer = &*td.frame_buffer;
        for (plane, info) in frame_buffer.planes.iter().enumerate() {
            (*data).planes[plane] = [info.stride, info.offset, info.res_stride, info.res_offset];
        }
        for (level, thresholds) in cm.lf_info.lfthr.iter().enumerate() {
            (*data).limits[level][0] = c_int::from(thresholds.lim[0]);
            (*data).limits[level][1] = c_int::from(thresholds.mblim[0]);
            (*data).limits[level][2] = c_int::from(thresholds.hev_thr[0]);
        }

        // -dumpstages: what the loop filter reads besides the frame, before its first pass. The constants
        // (those of the list shaders, then those of the filters) and the edge lists as gen_lf_blocks_vert/hor
        // have just written them: six lists, vertical edges of Y, U, V and horizontal edges of Y, U, V, each
        // from its first block; a record of 32 bytes per block, sixteen edges of 16 bits. A list of a plane
        // that is not filtered is not written for this frame (on=0) and holds what an earlier frame left
        // there.
        if stage_dump_active(dec) {
            let params = [
                stage_dump_constants(dec, &gen_constants, size_of::<GenLfData>()),
                stage_dump_constants(dec, &constants, size_of::<LoopfilterData>()),
            ];
            let layout = format!(
                "buffer=lf_params gen_size={} lf_size={} bit_depth={}\n",
                size_of::<GenLfData>(),
                size_of::<LoopfilterData>(),
                td.bitdepth
            );
            stage_dump_data(dec, c"lf_params", &layout, 1024, &params);

            let mut layout = String::from("buffer=lf_blocks record=32 lists=6\n");
            for i in 0..6 {
                let plane = i % 3;
                layout.push_str(&format!(
                    "list dir={} plane={} first={} cols={} count={} mi_cols={} mi_rows={} on={}\n",
                    if i < 3 { "vert" } else { "horz" },
                    plane,
                    blk_offsets[i],
                    blk_cols[i],
                    blk_count[i],
                    mi_cols(plane),
                    mi_rows(plane),
                    c_int::from(filtered(plane))
                ));
            }
            let blocks = &*(*dec).loopfilter_blocks;
            let lists = av1_stage_dump_region {
                src: blocks.dev,
                offset: 0,
                size: (((blk_offsets[5] + blk_count[5]) as usize) * 32).min(blocks.size),
                uav: 1,
            };
            stage_dump_data(dec, c"lf_blocks", &layout, 1024, &[lists]);
        }

        // The inline constants of the filters: wicount, plane, offset_base, block_cols, block_id_offset.
        let shader = pipeline(&raw const (*td.shaders).loopfilter_v);
        commands.set_layout(shader.layout());
        commands.bind_read(0, lf_blocks.location());
        commands.bind_write(1, frame_buffers.location());
        commands.bind_constants(2, constants.location);
        commands.set_pipeline(shader);
        // Vertical edges: a group per area of 64x64 samples, all areas in one step. "Any order of filtering
        // for the edges will give identical results" (AV1 7.14.1); loopfilter_vert_main.h says how two groups
        // write the two halves of a word. Here wicount is the number of blocks, and the last constant is not read.
        for p in (0..3).filter(|&p| filtered(p)) {
            commands.set_inline_constants(3, &[blk_count[p], p as c_int, blk_offsets[p], blk_cols[p], 0], 0);
            commands.dispatch(vertical_groups(blk_cols[p], mi_rows(p)), 1, 1);
        }
        commands.write_barrier(frame_buffers);
        perf_gpu_mark(dec, AV1_PERF_GPU_LF_VERT);
        stage_dump_fb(dec, c"lf_vert", td.frame_buffer, std::ptr::null());

        commands.set_pipeline(pipeline(&raw const (*td.shaders).loopfilter_h));
        // One thread per packed word, four samples at 8 bits or two at high bit depth.
        let threads_per_strip = if td.bitdepth > 8 { 2 } else { 1 };
        // One dispatch per plane, as upstream (the last inline constant, the first row of blocks, is 0:
        // the -lfhsplit experiment that dispatched rows of blocks on their own is retired).
        for p in (0..3).filter(|&p| filtered(p)) {
            let list = p + 3;
            let wicount = blk_count[list] * threads_per_strip;
            commands.set_inline_constants(3, &[wicount, p as c_int, blk_offsets[list], blk_cols[list], 0], 0);
            commands.dispatch(((wicount + 63) >> 6) as u32, 1, 1);
        }
        commands.write_barrier(frame_buffers);
        perf_gpu_mark(dec, AV1_PERF_GPU_LF_HORZ);
        stage_dump_fb(dec, c"lf_horz", td.frame_buffer, std::ptr::null());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The threads of a dispatch for each block of a plane, by where a shader's thread finds its block.
    fn threads_per_block(area_cols: c_int, mi_rows: c_int, groups: u32, block: impl Fn(u32) -> (u32, u32)) -> Vec<u32> {
        let (cols, rows) = (area_cols as u32, mi_rows as u32);
        let mut threads = vec![0; (cols * rows) as usize];
        for (x, y) in (0..groups * 64).map(block).filter(|&(x, y)| x < cols && y < rows) {
            threads[(y * cols + x) as usize] += 1;
        }
        threads
    }

    #[test]
    fn the_vertical_edges_of_every_block_are_listed_once_and_filtered_by_four_threads() {
        for area_cols in 1..=18 {
            for mi_rows in 1..=50 {
                // gen_lf_blocks.h: a thread is a block.
                let groups = vertical_list_groups(area_cols, mi_rows);
                let groups_x = (area_cols as u32).div_ceil(4);
                let listed = threads_per_block(area_cols, mi_rows, groups, |thread| {
                    let group = thread >> 6;
                    (group % groups_x * 4 + ((thread >> 4) & 3), group / groups_x * 16 + (thread & 15))
                });
                assert!(listed.iter().all(|&threads| threads == 1), "{area_cols} areas, {mi_rows} rows");
                // loopfilter_vert_main.h: a thread is a row of samples.
                let groups = vertical_groups(area_cols, mi_rows);
                let filtered = threads_per_block(area_cols, mi_rows, groups, |thread| {
                    let area = thread >> 6;
                    (area % area_cols as u32, area / area_cols as u32 * 16 + ((thread & 63) >> 2))
                });
                assert!(filtered.iter().all(|&threads| threads == 4), "{area_cols} areas, {mi_rows} rows");
            }
        }
        // 3840x2160, and the largest frame of the levels (8192x4352): far below the 65,535 groups of a dispatch.
        assert_eq!((vertical_groups(60, 540), vertical_list_groups(60, 540)), (2040, 510));
        assert_eq!((vertical_groups(128, 1088), vertical_list_groups(128, 1088)), (8704, 2176));
    }
}
