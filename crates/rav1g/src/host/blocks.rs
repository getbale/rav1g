// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The block lists of the prediction stages: for every block the entropy decoder has decoded, its place
//! in the lists of blocks that `gen_pred_blocks.hlsl` fills and the prediction stages run over. From
//! `av1_mi_push_block` of `libav1/dx/prediction.cpp`.
//!
//! The tile threads call this once per mode info block. It counts the prediction blocks the block needs
//! into the lists of the tile (`av1_tile_data::gen_block_map`: inter blocks by type and size, intra
//! blocks by wavefront iteration and size, reconstruction blocks by size) and writes the index each of
//! them has in its list behind the block's index base (`gen_indexes`); the shader that writes the block
//! records finds them there. For intra blocks it also keeps the wavefront: a transform block takes the
//! highest iteration of the neighbours it reads, plus one.
//!
//! Where the iterations of the neighbours are kept (docs/phase2-rav1d.md, "No clears by the CPU"):
//!
//! - **In the edges of the tile** ([`WaveEdges`], the default): the iteration at the lowest decoded unit
//!   of every column, at the rightmost decoded unit of every row of the superblock row, and at the unit
//!   above that one, with where the decoded units end. A transform block reads units along the row above
//!   it and the column to its left, which are those, and the frame's memory is not touched for them: of
//!   the slot's wavefront grid only the one entry per transform block that `gen_pred_blocks.hlsl` reads
//!   is written, so the grid needs no clear. Neither do the edges: an entry that is read is one of this
//!   frame.
//! - **In the slot's wavefront grid** (`av1_tile_data::wave_edges` null): an entry per 4x4 unit, written
//!   along the right and the bottom edge of every transform block and read back by the blocks next to
//!   it. Every other unit has to read as "no iteration", so the grid is cleared for every frame.
//!
//! Both give every transform block the same iteration.

use std::cell::Cell;
use std::ffi::c_int;

thread_local! {
    /// `-parseopt time`: whether the wavefront and intra part of [`av1_mi_push_block`] is timed on this
    /// thread, and the time stamps it took since [`rav1g_intra_list_stamps`] was called last.
    static INTRA_STAMPS: Cell<(bool, u64)> = const { Cell::new((false, 0)) };
}

/// The processor's time stamp counter, or 0 where there is none to read.
#[inline]
fn intra_time_stamp() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: the instruction is part of every x86-64 processor and reads a counter.
        #[allow(unused_unsafe, reason = "safe to call from some toolchains on")]
        unsafe {
            core::arch::x86_64::_rdtsc()
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

/// For the sink's timer of the block lists (`SinkTimer::ListsIntra` of rav1g-parse): the time stamps the
/// wavefront and intra part of [`av1_mi_push_block`] took on this thread since the last call, which
/// starts the count again; `count` says whether the calls that follow are counted.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn rav1g_intra_list_stamps(count: bool) -> u64 {
    INTRA_STAMPS.with(|stamps| stamps.replace((count, 0)).1)
}

use super::libaom::{has_bottom_left, has_top_right};
use super::step_time;
use super::tables::{
    INTER_BLOCK_SIZE_INDEX_LUT, INTERINTRA_TO_INTRA_MODE, INTRA_MODE_SHADER_PARAMS, MAX_NEIGHBOR_OBMC,
    MAX_TXSIZE_RECT_LOOKUP, MI_SIZE_HIGH_LOG2, MI_SIZE_WIDE_LOG2, SS_SIZE_LOOKUP, TX_SIZE_HIGH_LOG2, TX_SIZE_WIDE_LOG2,
};
use super::types::{
    CompoundAvrg, CompoundDiff, CompoundDiffUv, CompoundDiffUvGlobalWarp, CompoundGlobalWarp, CompoundMasked,
    Inter2x2ArrOffset, InterSizesAllCommon, IntraBlockOffset, IntraTypeCount, ObmcAbove, ObmcLeft, ReconBlockOffset,
    av1_frame_thread_data, av1_perf_inter_tile,
};
use crate::sys::{
    AV1_COMMON, AV1_PERF_INTER_CHROMA_2X2, AV1_PERF_INTER_COMP_AVG, AV1_PERF_INTER_COMP_DIFF_UV,
    AV1_PERF_INTER_COMP_DIFF_Y, AV1_PERF_INTER_COMP_MASKED, AV1_PERF_INTER_COMP_WARP, AV1_PERF_INTER_COMP_WARP_DIFF_UV,
    AV1_PERF_INTER_OBMC_ABOVE, AV1_PERF_INTER_OBMC_LEFT, AV1_PERF_INTER_SINGLE, AV1_PERF_INTER_WARP, AV1Decoder,
    BILINEAR, BLOCK_4X4, BLOCK_4X8, BLOCK_4X16, BLOCK_8X4, BLOCK_8X8, BLOCK_8X16, BLOCK_16X4, BLOCK_16X8, BLOCK_32X32,
    COMPOUND_DIFFWTD, COMPOUND_WEDGE, GLOBAL_GLOBALMV, GLOBALMV, INTRA_FRAME, MACROBLOCKD, MB_MODE_INFO, MI_LEFT_EDGE,
    OBMC_CAUSAL, REF_NO_SCALE, SCALE_SUBPEL_BITS, SINGLE_INTER_MODE_END, SINGLE_INTER_MODE_START, TX_4X4, TX_16X32,
    TX_16X64, TX_32X16, TX_32X32, TX_32X64, TX_64X16, TX_64X32, TX_64X64, UV_CFL_PRED, WARPED_CAUSAL, av1_tile_data,
    mi_grid_record_in_chunks,
};

// What an intra mode reads of its neighbours, one bit per mode. testing/intra_check reads these five lines
// (`const NEED_..._LUT: u32 = 0x...;`) for its model of the host.
const NEED_ABOVE_LUT: u32 = 0x3f7f; // 11 1111 0111 1?11
const NEED_LEFT_LUT: u32 = 0x3ef7; // 11 1110 1111 01?1
const NEED_RIGHT_LUT: u32 = 0x010a; // 0 0001 0000 10?0
const NEED_BOT_LUT: u32 = 0x0084; // 0 0000 1000 0?00
const NEED_ABOVE_LEFT_LUT: u32 = 0x11ff; // 1 0001 1111 111?  - set to 1 for DC mode to workaround Filter mode

const INTRA: i8 = INTRA_FRAME as i8;
const SIZES: c_int = InterSizesAllCommon as c_int;

/// `is_interintra_pred` of `av1/common/blockd.h`: an inter block with an intra prediction blended in.
#[inline]
pub(crate) fn is_interintra_pred(sb_type: u8, mode: u8, ref_frame: [i8; 2]) -> bool {
    ref_frame[0] > INTRA
        && ref_frame[1] == INTRA
        && (BLOCK_8X8 as u8..=BLOCK_32X32 as u8).contains(&sb_type)
        && (SINGLE_INTER_MODE_START as u8..SINGLE_INTER_MODE_END as u8).contains(&mode)
}

/// `scale_chroma_bsize` of `av1/common/onyxc_int.h` for planes of half the width and height: the luma
/// block size whose chroma block a block under 8x8 belongs to.
#[inline]
pub(crate) fn scale_chroma_bsize_420(bsize: u8) -> u8 {
    const B4X4: u8 = BLOCK_4X4 as u8;
    const B4X8: u8 = BLOCK_4X8 as u8;
    const B8X4: u8 = BLOCK_8X4 as u8;
    const B4X16: u8 = BLOCK_4X16 as u8;
    const B16X4: u8 = BLOCK_16X4 as u8;
    match bsize {
        B4X4 | B4X8 | B8X4 => BLOCK_8X8 as u8,
        B4X16 => BLOCK_8X16 as u8,
        B16X4 => BLOCK_16X8 as u8,
        other => other,
    }
}

/// `av1_get_max_uv_txsize` of `av1/common/blockd.h`: the transform size of the chroma planes of a block.
#[inline]
pub(crate) fn max_uv_txsize(bsize: u8, subsampling_x: c_int, subsampling_y: c_int) -> u8 {
    const T64X64: u8 = TX_64X64 as u8;
    const T64X32: u8 = TX_64X32 as u8;
    const T32X64: u8 = TX_32X64 as u8;
    const T64X16: u8 = TX_64X16 as u8;
    const T16X64: u8 = TX_16X64 as u8;
    let plane_bsize = SS_SIZE_LOOKUP[(bsize as usize * 4) + (subsampling_x as usize * 2) + subsampling_y as usize];
    // av1_get_adjusted_tx_size: no chroma transform is 64 wide or high.
    match MAX_TXSIZE_RECT_LOOKUP[plane_bsize as usize] {
        T64X64 | T64X32 | T32X64 => TX_32X32 as u8,
        T64X16 => TX_32X16 as u8,
        T16X64 => TX_16X32 as u8,
        other => other,
    }
}

/// `av1_extract_interp_filter` of `av1/common/filter.h`: the filter of one direction.
#[inline]
pub(crate) fn extract_interp_filter(filters: [u8; 2], x_filter: bool) -> u32 {
    u32::from(filters[usize::from(x_filter)] & 0xf)
}

// ---------------------------------------------------------------------------------------------------------
// Inter breakdown of the timing run (-gputimedetail, dx/av1_perf.h): the work counters of the tile threads.
// Nothing here runs unless the tile has counters (av1_tile_data::perf_inter).
// ---------------------------------------------------------------------------------------------------------

/// A reference of another size than the frame.
fn perf_ref_scaled(td: &av1_frame_thread_data, ref_frame: i8) -> bool {
    let sf = &td.scale_factors[ref_frame as usize];
    td.scale_enable != 0
        && sf.x_step > 0
        && sf.y_step > 0
        && (sf.x_scale != REF_NO_SCALE as c_int || sf.y_scale != REF_NO_SCALE as c_int)
}

/// One prediction block of `section`: `w` x `h` samples of the luma plane, or of each chroma plane
/// (`uv`), from the first `nrefs` references of `mi` (a neighbour's mode info for an overlapped
/// prediction and for the chroma of a block under 8x8). `warp`: the block is warped, so the fraction of
/// the vector says nothing.
#[expect(clippy::too_many_arguments, reason = "the arguments of the C++ function")]
fn perf_inter_count(
    pc: &mut av1_perf_inter_tile,
    td: &av1_frame_thread_data,
    section: c_int,
    uv: bool,
    w: c_int,
    h: c_int,
    nrefs: usize,
    mi: &MB_MODE_INFO,
    warp: bool,
) {
    let k = &mut pc.work[section as usize];
    let planes = if uv { 2 } else { 1 };
    if uv {
        k.blocks_uv += 1;
        k.pixels_uv += i64::from(2 * w * h);
    } else {
        k.blocks_y += 1;
        k.pixels_y += i64::from(w * h);
    }
    k.ref_blocks += nrefs as i64 * planes;
    let frac_mask = if uv { 15 } else { 7 }; // the vector is in 1/8 luma samples: 1/16 chroma samples
    for r in 0..nrefs {
        let mut fw = w + 7;
        let mut fh = h + 7;
        let mut mw = fw;
        let mut mh = fh;
        if perf_ref_scaled(td, mi.ref_frame[r]) {
            let sf = &td.scale_factors[mi.ref_frame[r] as usize];
            fw = (((w - 1) * sf.x_step) >> SCALE_SUBPEL_BITS) + 8;
            fh = (((h - 1) * sf.y_step) >> SCALE_SUBPEL_BITS) + 8;
            mw = fw;
            mh = fh;
        } else if !warp {
            // SAFETY: a motion vector is two 16-bit numbers in either form of the union.
            let mv = unsafe { mi.mv[r].as_mv };
            if c_int::from(mv.col) & frac_mask == 0 {
                mw = w;
            }
            if c_int::from(mv.row) & frac_mask == 0 {
                mh = h;
            }
        }
        k.footprint += planes * i64::from(fw * fh);
        k.footprint_mv += planes * i64::from(mw * mh);
    }
}

/// One inter block (a mode info block) by what it uses, in luma samples.
#[expect(clippy::too_many_arguments, reason = "the arguments of the C++ function")]
fn perf_inter_count_block(
    pc: &mut av1_perf_inter_tile,
    td: &av1_frame_thread_data,
    mi: &MB_MODE_INFO,
    bw_log: c_int,
    bh_log: c_int,
    is_compound: bool,
    is_obmc: bool,
    is_warp: bool,
    is_inter_intra: bool,
) {
    let b = &mut pc.blocks;
    let area = 16i64 << (bw_log + bh_log);
    b.blocks += 1;
    b.area += area;
    if is_compound {
        b.area_compound += area;
    }
    if is_obmc {
        b.area_obmc += area;
    }
    if is_warp {
        b.area_warp += area;
    }
    if is_compound && i32::from(mi.compound_type) == COMPOUND_WEDGE {
        b.area_wedge += area;
    }
    if is_compound && i32::from(mi.compound_type) == COMPOUND_DIFFWTD {
        b.area_diffwtd += area;
    }
    if is_inter_intra {
        b.area_interintra += area;
    }
    let mut scaled = false;
    for r in 0..1 + usize::from(is_compound) {
        let ref_scaled = perf_ref_scaled(td, mi.ref_frame[r]);
        scaled |= ref_scaled;
        b.ref_area += area;
        // SAFETY: a motion vector is two 16-bit numbers in either form of the union.
        let mv = unsafe { mi.mv[r].as_mv };
        let frac =
            if is_warp || ref_scaled { 3 } else { usize::from(mv.col & 7 != 0) | (usize::from(mv.row & 7 != 0) << 1) };
        b.ref_area_mv[frac] += area;
        // The kernels the block asks for (av1_get_interp_filter_params_with_block_size): the 4-tap form of
        // the filter for a side of 4.
        let fx = extract_interp_filter(mi.interp_filters, true);
        let fy = extract_interp_filter(mi.interp_filters, false);
        let kernel = |filter: u32, side_log: c_int| {
            if filter == BILINEAR as u32 {
                2
            } else if side_log == 0 {
                1
            } else {
                0
            }
        };
        b.ref_area_filter[0][kernel(fx, bw_log)] += area;
        b.ref_area_filter[1][kernel(fy, bh_log)] += area;
    }
    if scaled {
        b.area_scaled += area;
    }
}

/// The value of a list counter, which then counts `by` more: the index of the next block of the list.
///
/// # Safety
/// `list` is a counter of the tile's block map.
#[inline(always)]
unsafe fn take(list: *mut c_int, by: c_int) -> c_int {
    // SAFETY: the caller's contract.
    unsafe {
        let index = *list;
        *list = index + by;
        index
    }
}

/// The rows of 4x4 units whose edge a tile keeps: those of a superblock of 128 samples. A transform block
/// reads the column to its left down to the end of its superblock at most.
const WAVE_ROWS: usize = 32;
const WAVE_ROW_MASK: usize = WAVE_ROWS - 1;

/// The value of a unit no intra transform block of the frame has written: the block there is predicted
/// before the wavefront starts (an inter block, a palette block).
const NO_ITERATION: c_int = -1;

/// The edges of a tile's intra wavefront in one plane: what the wavefront grid holds at the units a
/// transform block can still read, which are the ones along the border of what the tile has decoded.
///
/// With `G(c, r)` for the iteration of the transform block at the unit in column `c` and row `r` of the
/// plane ([`NO_ITERATION`] where the block is none of the wavefront, and where nothing is decoded yet,
/// as in a grid that was cleared for the frame), and the blocks of a tile decoded in an order in which a
/// block comes behind every block above it and every block to its left:
///
/// - `columns[c]` has `G` at the lowest decoded unit of column `c`;
/// - `left[r & 31]` and `corner[r & 31]` have, for the rows of the superblock row that is being decoded, `G`
///   at the rightmost decoded unit of row `r`, and `G` at the unit above that one: the unit above and to the
///   left of the block that comes next in row `r`, if `r` is that block's first row.
///
/// Every block of the tile is entered when it is decoded, while the tile is not idle ([`WaveEdges`]): a
/// transform block with its iteration, a block without one as "no iteration" ([`WavePlane::commit`],
/// [`WavePlane::pass`]). A block only asks about units that are decoded: those above it over its width, those
/// to its left over its height and its corner whenever it may read them, those further to the right in the row
/// above and further down in the column to the left where `has_top_right` and `has_bottom_left` say so. Each of
/// them is the lowest decoded unit of its column, or the rightmost one of its row, because no block comes in
/// front of one above it or to its left. (An inter-intra block is asked with the size of its residual transform,
/// which can name units that are not decoded. Its modes, DC, vertical, horizontal and smooth, read none of
/// those.) So the entries that are read were written in this frame, and nothing has to be cleared between
/// frames: only when the tile wakes ([`WaveEdges::reset`]).
///
/// Sized for the CPU's cache and for eight entries in a register: a transform block takes the highest iteration
/// of up to 32 units around it, which was half of the CPU time of a heavy key frame's block lists when the units
/// were read one by one (docs/phase2-rav1d.md, "The block lists on the CPU" and "Eight units at a time").
#[repr(C)]
pub struct WavePlane {
    /// The memory of the row above, as the host hands it out: by the column of the plane in the frame.
    pub above: *mut WaveColumn,
    /// The entry of column `c` is `columns + c`, two bytes. The tile's entries begin at the 8 bytes of its first
    /// column: a load or store of eight entries at any column of the tile ends in front of the next tile's (a tile
    /// that is not the last of its row has 8 columns of chroma at least), and behind the last one there are the
    /// columns of a block that reaches past the edge of the frame.
    pub columns: *mut u16,
    /// By row of the superblock row, with room for a load of eight entries at the last one: the entry of the
    /// rightmost decoded unit, and the one of the unit above that.
    pub left: [u16; WAVE_ROWS + 8],
    pub corner: [u16; WAVE_ROWS + 8],
}

/// The memory of a column in [`WavePlane::above`]: four entries, so that a tile's entries, two bytes a column from
/// the memory of its first column on, leave room for a load of eight behind them ([`WavePlane::columns`]).
pub type WaveColumn = [u16; 4];

/// An entry of the edges is 0xFFFE less the iteration, so that "no iteration" (-1) is 0xFFFF, the highest iteration
/// is the lowest entry, and `phminposuw` finds it among eight. A tile whose chains may be longer than that
/// ([`longest_chain`]) takes the loops of [`push_block`].
const NO_ENTRY: u16 = u16::MAX;

#[inline(always)]
fn wave_entry(iter: c_int) -> u16 {
    (0xFFFE - iter) as u16
}

#[inline(always)]
fn wave_iteration(entry: u16) -> c_int {
    0xFFFE - c_int::from(entry)
}

/// At most this many blocks of a tile of `cols` x `rows` units of luma wait for one another in a row.
///
/// A block waits for blocks to its left (and below that, as far as they are decoded) and above it, as far to the right
/// as it is wide. So a chain goes from superblock to superblock to the right, down, or down and one to the left: through
/// `columns + 2 * (rows - 1)` of them at most. In a square of the partition tree it passes the quarters in their
/// order, each at most once, and of the lower left one only what comes behind its top right corner: nothing else there
/// reads the upper right quarter. With A(n) for the longest chain in a square of 2^n units and B(n) for the longest
/// that starts at its top right corner that is A(n) <= 3 A(n - 1) + B(n - 1) and B(n) <= 2 B(n - 1) + A(n - 1), from
/// A(0) = B(0) = 1: 725 in a superblock of 128x128. (One of 64x64 has 200, which is less for the same tile. Transform
/// blocks in raster order inside a block, 4x4 of them at most, stay below both.) Chroma waits for its neighbours and for
/// the luma under it: one superblock more. Random partitions reach a quarter of this.
///
/// 45675 for 3840x2160 and 48575 for 4096x2304, the largest tile the specification allows (AV1 5.9.15).
const fn longest_chain(cols: c_int, rows: c_int) -> c_int {
    let (cols, rows) = ((cols + 31) >> 5, (rows + 31) >> 5);
    (cols + 2 * rows - 1).saturating_mul(725)
}

/// Load at `8 - n`: 0 for the first `n` entries, all ones for the others.
static ENTRY_MASK: [u16; 16] = [0, 0, 0, 0, 0, 0, 0, 0, !0, !0, !0, !0, !0, !0, !0, !0];

/// Eight entries whose lowest is the lowest of the `count` entries from `first` on.
///
/// # Safety
/// `first` is valid for reading `count` entries rounded up to eight, and eight at least.
#[inline(always)]
unsafe fn lowest(first: *const u16, count: c_int) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    // SAFETY: the caller's contract; SSE2.
    unsafe {
        let count = count as usize;
        let load = |at: usize, n: usize| {
            _mm_or_si128(_mm_loadu_si128(first.add(at).cast()), _mm_loadu_si128(ENTRY_MASK.as_ptr().add(8 - n).cast()))
        };
        let mut all = load(0, count.min(8));
        let mut at = 8;
        while at < count {
            all = _mm_subs_epu16(all, _mm_subs_epu16(all, load(at, (count - at).min(8))));
            at += 8;
        }
        all
    }
}

/// `count` entries from `first` on become `value`.
///
/// # Safety
/// `first` is valid for writing `count` entries. `count` is a block's width or height in units: a power of two, 32 at
/// most (every other number writes 32 entries).
#[inline(always)]
unsafe fn fill_entries(first: *mut u16, count: usize, value: u16) {
    debug_assert!(count.is_power_of_two() && count <= WAVE_ROWS);
    // SAFETY: the caller's contract.
    unsafe {
        match count {
            1 => first.write(value),
            2 => first.cast::<u32>().write_unaligned(u32::from(value) * 0x0001_0001),
            4 => first.cast::<u64>().write_unaligned(u64::from(value) * 0x0001_0001_0001_0001),
            8 => first.cast::<[u16; 8]>().write_unaligned([value; 8]),
            16 => first.cast::<[u16; 16]>().write_unaligned([value; 16]),
            _ => first.cast::<[u16; 32]>().write_unaligned([value; 32]),
        }
    }
}

impl WavePlane {
    /// A block of `w` x `h` units at `col`, `row` of the plane is decoded: its entry at the lowest unit of its columns
    /// and at the rightmost unit of its rows ([`NO_ENTRY`]: it is none of the wavefront).
    ///
    /// # Safety
    /// `columns` is valid for the columns of the block; a block lies at a multiple of its height in its superblock.
    #[inline(always)]
    unsafe fn commit(&mut self, col: c_int, row: c_int, w: c_int, h: c_int, entry: u16) {
        let (first, w, h) = (row as usize & WAVE_ROW_MASK, w as usize, h as usize);
        debug_assert!(first + h <= WAVE_ROWS);
        // SAFETY: the caller's contract.
        unsafe {
            let above = self.columns.offset(col as isize);
            // What was above the block's right column is above and to the left of the block that follows
            // in the block's first row; in its other rows that unit is one of the block's own.
            let above_right = *above.add(w - 1);
            fill_entries(above, w, entry);
            fill_entries(self.left.as_mut_ptr().add(first), h, entry);
            fill_entries(self.corner.as_mut_ptr().add(first), h, entry);
            *self.corner.as_mut_ptr().add(first) = above_right;
        }
    }

    /// [`Self::commit`] of a block that is none of the wavefront.
    ///
    /// # Safety
    /// As for [`Self::commit`].
    #[inline(always)]
    unsafe fn pass(&mut self, col: c_int, row: c_int, w: c_int, h: c_int) {
        // SAFETY: the caller's contract.
        unsafe { self.commit(col, row, w, h, NO_ENTRY) };
    }
}

/// `count` values from `first` on become `value`. The counts of a block are powers of two; the small ones,
/// which most blocks have, are a store or two here and not a call.
///
/// # Safety
/// `first` is valid for writing `count` values.
#[inline(always)]
unsafe fn fill<T: Copy>(first: *mut T, count: usize, value: T) {
    // SAFETY: the caller's contract.
    unsafe {
        match count {
            1 => first.write(value),
            2 => first.cast::<[T; 2]>().write_unaligned([value; 2]),
            4 => first.cast::<[T; 4]>().write_unaligned([value; 4]),
            8 => first.cast::<[T; 8]>().write_unaligned([value; 8]),
            _ => {
                for at in 0..count {
                    first.add(at).write(value);
                }
            }
        }
    }
}

/// The paths that take the loops of [`av1_mi_push_block`] (the intra step timing, `intra_push_loops`): the edges
/// of a tile's intra wavefront in one plane as they were before [`WavePlane`], four arrays, with the ends stamped with the frame: what the wavefront grid holds at the units a
/// transform block can still read, which are the ones along the border of what the tile has decoded.
///
/// With `G(c, r)` for the iteration of the transform block at the unit in column `c` and row `r` of the
/// plane ([`NO_ITERATION`] where the block is none of the wavefront, and where nothing is decoded yet,
/// as in a grid that was cleared for the frame), and the blocks of a tile decoded in an order in which a
/// block comes behind every block above it and every block to its left:
///
/// - `above[c]` is `G` at the lowest decoded unit of column `c`, and `above_end[c]` the row below that
///   unit;
/// - `rows[r & 31]` has, for the rows of the superblock row that is being decoded, `G` at the rightmost
///   decoded unit of row `r` ([`LEFT`]) and `G` at the unit above that one ([`CORNER`]): the unit above
///   and to the left of the block that comes next in row `r`, if `r` is that block's first row;
///   `left_end[r & 31]` is the column to the right of the rightmost decoded unit.
///
/// Every block of the tile is entered when it is decoded, while the tile is not idle ([`WaveEdges`]): a
/// transform block with its iteration
/// ([`LegacyWavePlane::commit`]), a block without one as "no iteration" ([`LegacyWavePlane::pass`]). The units above
/// a block (over its width), to its left (over its height) and at its
/// corner are decoded whenever the block may read them, so their entries were written by the blocks
/// that lie there in this frame. The units further to the right in the row above, and further down in the
/// column to the left, are read on the word of `has_top_right` and `has_bottom_left`, which for an
/// inter-intra block are asked with the size of its residual transform and can name units that are not
/// decoded yet (a cleared grid has "no iteration" there). For those the ends say whether the unit is
/// the decoded one: the ends carry the stamp of the frame (`stamp`: the frame's number on its slot,
/// shifted left by 32), so an entry of an earlier frame never says so, and one of an earlier superblock
/// row or of a block further up names another row or column. So nothing has to be cleared between
/// frames.
#[repr(C)]
pub struct LegacyWavePlane {
    /// By the column of the plane in the frame; valid for the columns of the tile, and for those of a
    /// block that reaches past the right edge of the frame.
    pub above: *mut c_int,
    pub above_end: *mut i64,
    pub rows: [[c_int; 2]; WAVE_ROWS],
    pub left_end: [i64; WAVE_ROWS],
    pub stamp: i64,
}

/// In [`LegacyWavePlane::rows`]: the iteration at the rightmost decoded unit of the row.
const LEFT: usize = 0;
/// In [`LegacyWavePlane::rows`]: the iteration at the unit above that one.
const CORNER: usize = 1;

impl LegacyWavePlane {
    /// The iterations of a block of `w` x `h` units at `col`, `row` of the plane that is decoded: `iter` at
    /// the lowest unit of its columns and at the rightmost unit of its rows.
    ///
    /// # Safety
    /// `above` is valid for the columns of the block.
    #[inline(always)]
    unsafe fn enter(&mut self, col: c_int, row: c_int, w: c_int, h: c_int, iter: c_int) {
        let (w, h) = (w as usize, h as usize);
        let first = row as usize & WAVE_ROW_MASK;
        // SAFETY: the caller's contract, and the rows of the block when they do not wrap.
        unsafe {
            let above = self.above.offset(col as isize);
            // What was above the block's right column is above and to the left of the block that follows
            // in the block's first row; in its other rows that unit is one of the block's own.
            let above_right = *above.add(w - 1);
            fill(above, w, iter);
            if first + h <= WAVE_ROWS {
                // A block lies at a multiple of its height: its rows do not wrap.
                fill(self.rows.as_mut_ptr().add(first), h, [iter; 2]);
            } else {
                for it in 0..h {
                    self.rows[(first + it) & WAVE_ROW_MASK] = [iter; 2];
                }
            }
            self.rows[first][CORNER] = above_right;
        }
    }

    /// A transform block of `w` x `h` units at `col`, `row` of the plane is decoded, with its iteration:
    /// the iterations, and where the decoded units of its columns and rows end now.
    ///
    /// # Safety
    /// `above` and `above_end` are valid for the columns of the block.
    #[inline(always)]
    unsafe fn commit(&mut self, col: c_int, row: c_int, w: c_int, h: c_int, iter: c_int) {
        let below = self.stamp | i64::from(row + h);
        let right = self.stamp | i64::from(col + w);
        let (first, h) = (row as usize & WAVE_ROW_MASK, h as usize);
        // SAFETY: the caller's contract, and the rows of the block when they do not wrap.
        unsafe {
            self.enter(col, row, w, h as c_int, iter);
            fill(self.above_end.offset(col as isize), w as usize, below);
            if first + h <= WAVE_ROWS {
                fill(self.left_end.as_mut_ptr().add(first), h, right);
            } else {
                for it in 0..h {
                    self.left_end[(first + it) & WAVE_ROW_MASK] = right;
                }
            }
        }
    }

    /// A block of `w` x `h` units at `col`, `row` of the plane that is none of the wavefront is decoded
    /// (an inter block, a palette block): [`NO_ITERATION`] at its units. Where the decoded units end is
    /// left as it was: the ends are asked only about units that may not be decoded, which read as "no
    /// iteration" as well, and an end that an earlier transform block left names a unit further up or
    /// further left than the one that is asked for, or the entry it is asked about holds this block's
    /// "no iteration" by now.
    ///
    /// # Safety
    /// `above` is valid for the columns of the block.
    #[inline(always)]
    unsafe fn pass(&mut self, col: c_int, row: c_int, w: c_int, h: c_int) {
        // SAFETY: the caller's contract.
        unsafe { self.enter(col, row, w, h, NO_ITERATION) };
    }
}

/// The edges of a tile's intra wavefront (`av1_tile_data::wave_edges`): luma, then chroma.
///
/// **Idle.** Most blocks of most frames are inter blocks, far from any intra block, and entering their
/// "no iteration" at the edges is all the edges would cost them. So the edges are kept only while the
/// tile has transform blocks of the wavefront near: a tile starts idle, and it goes idle again at the
/// start of a superblock row when the superblock row before had none. A block reads units of its own
/// superblock row and of the one above, so while a tile is idle every unit a block can read is "no
/// iteration", and nothing is entered. The first intra block behind that wakes the tile: the edges are
/// made what they would be by then, "no iteration" in every column of the tile and in every row, and
/// are kept from there on.
#[repr(C)]
pub struct WaveEdges {
    pub planes: [WavePlane; 2],
    /// The tiles that take the loops of [`push_block`] (intra block copy, [`WaveEdges::entries_fit`] 0, the
    /// intra step timing, `intra_push_loops`): the edges as they were before [`WavePlane`].
    pub legacy: [LegacyWavePlane; 2],
    /// Not 0: the edges are not kept (see above); what they hold is not read.
    pub idle: c_int,
    /// The superblock row of the block the tile was at last, and the last one with a transform block of
    /// the wavefront; -1 and -2 at the start of the tile.
    pub sb_row: c_int,
    pub last_wave_sb_row: c_int,
    /// The columns of the tile in luma: the first, and how many.
    pub first_col: c_int,
    pub cols: c_int,
    /// Not 0: the transform blocks go through [`intra_block_edges`]. The processor has SSE4.1, and no chain of
    /// blocks of the tile is longer than an entry of [`WavePlane`] can say ([`longest_chain`]).
    pub entries_fit: c_int,
}

impl WaveEdges {
    /// A tile starts: idle. `first_col` and `cols` are its columns in 4x4 units of luma, `rows` its rows.
    pub fn start(&mut self, first_col: c_int, cols: c_int, rows: c_int) {
        let fits = longest_chain(cols, rows) < c_int::from(NO_ENTRY - 1);
        self.entries_fit = c_int::from(fits && std::arch::is_x86_feature_detected!("sse4.1"));
        self.idle = 1;
        self.sb_row = -1;
        self.last_wave_sb_row = -2;
        self.first_col = first_col;
        self.cols = cols;
    }

    /// The tile is at a block of the superblock row `sb_row`: idle from the start of a superblock row
    /// whose row before had no transform block of the wavefront.
    #[inline(always)]
    fn at(&mut self, sb_row: c_int) {
        if sb_row != self.sb_row {
            self.sb_row = sb_row;
            if self.last_wave_sb_row < sb_row - 1 {
                self.idle = 1;
            }
        }
    }

    /// The tile is at an intra block: its edges are kept from here on. If it was idle, no block of this
    /// superblock row or of the one above has an iteration, which is what every entry a block can read
    /// then has to say.
    ///
    /// # Safety
    /// The rows above of the two planes are valid for the columns of the tile.
    #[inline(always)]
    unsafe fn wake(&mut self) {
        self.last_wave_sb_row = self.sb_row;
        if self.idle != 0 {
            // SAFETY: the caller's contract.
            unsafe { self.reset() };
        }
    }

    /// # Safety
    /// As for [`WaveEdges::wake`].
    #[cold]
    #[inline(never)]
    unsafe fn reset(&mut self) {
        self.idle = 0;
        for (plane, shift) in self.planes.iter_mut().zip([0, 1]) {
            let first = self.first_col >> shift;
            let end = (self.first_col + self.cols + shift) >> shift;
            // SAFETY: the caller's contract.
            unsafe {
                let own = plane.above.offset(first as isize).cast::<u16>();
                std::slice::from_raw_parts_mut(own, (end - first) as usize).fill(NO_ENTRY);
                plane.columns = own.wrapping_offset(-(first as isize));
            }
            plane.left = [NO_ENTRY; WAVE_ROWS + 8];
            plane.corner = [NO_ENTRY; WAVE_ROWS + 8];
        }
        for (plane, shift) in self.legacy.iter_mut().zip([0, 1]) {
            let first = self.first_col >> shift;
            let end = (self.first_col + self.cols + shift) >> shift;
            // SAFETY: the caller's contract.
            unsafe {
                std::slice::from_raw_parts_mut(plane.above.offset(first as isize), (end - first) as usize)
                    .fill(NO_ITERATION);
            }
            plane.rows = [[NO_ITERATION; 2]; WAVE_ROWS];
        }
    }
}

/// What the intra part needs to know of a plane of the block.
struct IntraPlane {
    /// The wavefront grid of the plane at the block, and the distance of its rows.
    iter_grid: *mut c_int,
    iter_grid_stride: c_int,
    mode: u32,
    /// log2 of the transform block's width and height in 4x4 units of the plane.
    txw: c_int,
    txh: c_int,
    is_intrabc: bool,
}

impl IntraPlane {
    fn need(&self, lut: u32) -> bool {
        (lut >> self.mode) & 1 != 0
    }

    /// Bounds on the edges read from the frame, in 4x4 units. Availability in the block record
    /// still describes the decoded neighbours. The bounds only affect when the block can run.
    #[inline]
    fn edge_limits(&self, delta: i8, filter: bool, single_edge: &mut c_int) -> IntraEdgeLimits {
        let corner = self.need(NEED_ABOVE_LEFT_LUT) && !self.is_intrabc;
        let mut limits = IntraEdgeLimits { above: c_int::MAX, left: c_int::MAX, corner, clipped_corner: corner };
        if self.is_intrabc || filter {
            return limits;
        }
        if self.mode == 0 {
            // DC uses sums of the two edges. Filter intra uses DC's mode number but reads the corner.
            limits.corner = false;
        } else if (1..=8).contains(&self.mode) {
            let (w, h) = (1 << self.txw, 1 << self.txh);
            if self.mode <= 2 && delta == 0 {
                // The exact vertical and horizontal predictors copy one edge. A zero limit keeps
                // the first sample of the opposite edge only when it supplies a missing edge.
                let vertical = self.mode == 1;
                limits.above = if vertical { w } else { 0 };
                limits.left = if vertical { 0 } else { h };
                limits.corner = false;
            } else {
                // gen_pred_blocks keeps the availability for the mode family. The main shaders
                // load the lengths for this angle. Only the single-edge shader can omit the
                // other side when both exist. dependencies() still keeps a missing edge's fallback.
                let flags = INTRA_MODE_SHADER_PARAMS[((self.mode as usize - 1) * 7 + (delta + 3) as usize) * 4 + 2];
                limits.above = ((flags >> 4) & 1) * w + ((flags >> 5) & 1) * h;
                limits.left = ((flags >> 6) & 1) * h + ((flags >> 7) & 1) * w;
                if limits.above == 0 || limits.left == 0 {
                    *single_edge = 1;
                }
            }
        }
        limits
    }
}

struct IntraEdgeLimits {
    above: c_int,
    left: c_int,
    corner: bool,
    clipped_corner: bool,
}

impl IntraEdgeLimits {
    #[inline(always)]
    fn dependencies(&self, have_top: bool, have_left: bool, above: c_int, left: c_int) -> (c_int, c_int, c_int) {
        // Chroma transform units clipped outside the frame can have negative availability.
        // Keep the conservative dependencies there.
        if above < 0 || left < 0 {
            return (c_int::from(have_top && have_left && self.clipped_corner), above, left);
        }
        let corner = c_int::from(have_top && have_left && self.corner);
        let above_limit = self.above.max(c_int::from(left == 0));
        let left_limit = self.left.max(c_int::from(above == 0));
        (corner, above.min(above_limit), left.min(left_limit))
    }
}

/// `av1_mi_push_block` (`dx/av1_core.h`): counts the prediction blocks of the block `xd` is at into the
/// lists of its tile.
///
/// # Safety
/// Called by the entropy decoder on the thread that decodes the tile: `cm` is the frame header (its
/// size in 4x4 units and its superblock size are read), `xd` the thread's block context with the
/// block's mode info and its tile's data, which names the slot of the frame
/// (`av1_tile_data::frame_data`). The decoder is not looked at.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn av1_mi_push_block(_pbi: *mut AV1Decoder, cm: *mut AV1_COMMON, xd: *mut MACROBLOCKD) {
    // The function twice, once for each way of finding the records: the one with the grid is the code it
    // was before a parse could be without one (the choice is a constant in it, not a test for every
    // neighbour).
    // SAFETY: the caller's contract.
    unsafe {
        if (*xd).mi.is_null() {
            push_block::<false>(cm, xd);
        } else {
            push_block::<true>(cm, xd);
        }
    }
}

/// [`av1_mi_push_block`]. `HAS_GRID`: the block context has the block's place in the mode info grid
/// (`MACROBLOCKD::mi`); without it, the block's record and the records at the edges of the tile.
///
/// # Safety
/// As for [`av1_mi_push_block`].
unsafe fn push_block<const HAS_GRID: bool>(cm: *mut AV1_COMMON, xd: *mut MACROBLOCKD) {
    // SAFETY: the caller's contract. The frame data is shared by the tile threads and only read here; the
    // tile data, the block's mode info and the parts of the wavefront grids the tile covers belong to
    // this thread. The mode info of the neighbours is read while the pointer to the block's own is not
    // written through.
    unsafe {
        let xd = &*xd.cast_const();
        let tile = &mut *xd.tile_data;
        // The slot of the tile's frame. Not "the frame of the decoder": the tiles of several frames are
        // parsed side by side (docs/phase2-rav1d.md, step 4), and `pbi` is not looked at.
        let td = &*tile.frame_data.cast_const().cast::<av1_frame_thread_data>();
        let map = tile.gen_block_map;
        // The edges of the tile's wavefront; null when the frame keeps the wavefront in the slot's grid.
        let wave = tile.wave_edges.cast::<WaveEdges>();
        // The transform blocks of intra prediction go through [`intra_block_edges`] and the edges are
        // [`WaveEdges::planes`], unless the tile has the intra step timing or the frame `intra_push_loops`
        // (the reference of rav1g-parse-check): then the loops below and [`WaveEdges::legacy`]. The same for
        // all blocks of a tile.
        // The same for a frame with intra block copy, whose blocks wait for all the tile has decoded: the chain of
        // such a frame may be longer than an entry of the edges can say.
        let fast_txbs = tile.perf_steps.is_null()
            && td.intra_push_loops == 0
            && (*cm).allow_intrabc == 0
            && wave.as_ref().is_some_and(|edges| edges.entries_fit != 0);

        // The grid has the entries of the records (`mi_grid_record_in_chunks`). A parse without a grid (the GPU
        // builds it, `-parseopt gpugrid`) gives the block's record by itself.
        let has_grid = HAS_GRID;
        let own = if has_grid { mi_grid_record_in_chunks(xd.mi_chunks, *xd.mi) } else { xd.mi_record };
        (*own).index_base = tile.gen_index_ptr;
        let mi = &*own;
        let mi_row = i32::from(mi.mi_row);
        let mi_col = i32::from(mi.mi_col);
        // The record of the block at the 4x4 unit `rows` below and `cols` to the right of the block's first
        // one: the block itself, or a unit of the row above it or of the column to its left, which are
        // all this function reads. With the grid, the grid's entry there. Without it, what the sink keeps
        // at the edges of the tile: the lowest block of every column so far and the rightmost block of
        // every row of the superblock row, which are the blocks above and to the left of the block that is
        // counted (the blocks of a tile come in the order of the parse), and the first 4x4 block of the
        // 8x8 for the one unit that is above and to the left.
        let neighbour = |rows: c_int, cols: c_int| -> &MB_MODE_INFO {
            if has_grid {
                &*mi_grid_record_in_chunks(xd.mi_chunks, *xd.mi.offset((rows * xd.mi_stride + cols) as isize))
            } else if rows < 0 {
                if cols < 0 { &*xd.mi_above_left } else { &**xd.mi_above.offset(cols as isize) }
            } else if cols < 0 {
                &**xd.mi_left.add((mi_row + rows) as usize % MI_LEFT_EDGE)
            } else {
                debug_assert!(rows == 0 && cols == 0);
                mi
            }
        };
        let bsize = mi.sb_type;
        let bw_log = c_int::from(MI_SIZE_WIDE_LOG2[bsize as usize]);
        let bh_log = c_int::from(MI_SIZE_HIGH_LOG2[bsize as usize]);
        let bw = 1 << bw_log;
        let bh = 1 << bh_log;
        let bw_log_uv = (bw_log - 1).max(0);
        let bh_log_uv = (bh_log - 1).max(0);
        let is_inter = mi.ref_frame[0] > INTRA;
        let is_inter_intra = is_interintra_pred(mi.sb_type, mi.mode, mi.ref_frame);
        // The tile's index list has room for what a block can add: an entry for each of its transform
        // blocks of luma and of chroma (fewer than two a 4x4 unit) or for its prediction blocks, those of
        // overlapped prediction and reconstruction included.
        td.index_list_room(tile, xd.tile.tile_col as usize, 2 * (bw * bh) as usize + 64);
        let index_arr = tile.gen_indexes;

        // The block has no chroma of its own: the block to its right or below carries it.
        let is_chroma_ref = ((mi_row & 1) == 0 && (bh & 1) == 1) || ((mi_col & 1) == 0 && (bw & 1) == 1);

        let is_compound = mi.ref_frame[1] > INTRA;
        let is_obmc = is_inter
            && u32::from(mi.motion_mode) == OBMC_CAUSAL as u32
            && (xd.up_available != 0 || xd.left_available != 0);
        // Inter breakdown of the timing run (-gputimedetail): the tile's counters, null without it.
        let mut pc = tile.perf_inter.cast::<av1_perf_inter_tile>().as_mut();
        let mut push = |value: c_int| {
            *index_arr.offset(tile.gen_index_ptr as isize) = value as u32;
            tile.gen_index_ptr += 1;
        };
        if is_inter {
            tile.have_inter = 1;
            let mut is_global_warp = [false; 2];
            if xd.cur_frame_force_integer_mv == 0
                && bsize >= BLOCK_8X8 as u8
                && (u32::from(mi.mode) == GLOBALMV as u32 || u32::from(mi.mode) == GLOBAL_GLOBALMV as u32)
            {
                for reference in 0..1 + usize::from(is_compound) {
                    // As gen_pred_blocks.hlsl decides it from GenBlockData::global_warp: both count the block
                    // into the same list.
                    is_global_warp[reference] = td.gm_warp[mi.ref_frame[reference] as usize] != 0;
                }
            }
            let is_local_warp = xd.cur_frame_force_integer_mv == 0
                && u32::from(mi.motion_mode) == WARPED_CAUSAL as u32
                && mi.flags & MB_MODE_INFO::WARP_INVALID == 0;
            let is_luma_warp = (is_local_warp || is_global_warp[0]) && bw_log >= 1 && bh_log >= 1;
            let is_chroma_warp = is_luma_warp && bw_log >= 2 && bh_log >= 2;
            let comp_type = i32::from(mi.compound_type);

            // Y:
            let block_size_id_y = INTER_BLOCK_SIZE_INDEX_LUT[(bw_log * 6 + bh_log) as usize];
            if is_compound {
                let is_warp_compound = is_global_warp[0] || is_global_warp[1];
                let (list_type, section) = if is_warp_compound {
                    (CompoundGlobalWarp, AV1_PERF_INTER_COMP_WARP)
                } else if comp_type == COMPOUND_WEDGE {
                    (CompoundMasked, AV1_PERF_INTER_COMP_MASKED)
                } else if comp_type == COMPOUND_DIFFWTD {
                    (CompoundDiff, AV1_PERF_INTER_COMP_DIFF_Y)
                } else {
                    (CompoundAvrg, AV1_PERF_INTER_COMP_AVG)
                };
                let type_index = (list_type - 1) * SIZES + block_size_id_y;
                push(take(map.offset(type_index as isize), 1));
                if let Some(pc) = pc.as_deref_mut() {
                    perf_inter_count(pc, td, section, false, 4 << bw_log, 4 << bh_log, 2, mi, is_warp_compound);
                }
            } else {
                let section = if is_luma_warp { AV1_PERF_INTER_WARP } else { AV1_PERF_INTER_SINGLE };
                if is_luma_warp {
                    push(take(tile.gen_block_map_wrp.offset(block_size_id_y as isize), 1));
                } else {
                    push(take(map.offset(block_size_id_y as isize), 1));
                }
                if let Some(pc) = pc.as_deref_mut() {
                    perf_inter_count(pc, td, section, false, 4 << bw_log, 4 << bh_log, 1, mi, is_luma_warp);
                }
            }
            if let Some(pc) = pc.as_deref_mut() {
                perf_inter_count_block(
                    pc,
                    td,
                    mi,
                    bw_log,
                    bh_log,
                    is_compound,
                    is_obmc,
                    is_luma_warp || (is_compound && (is_global_warp[0] || is_global_warp[1])),
                    is_inter_intra,
                );
            }

            // UV:
            if !is_chroma_ref {
                let plane_bw = (bw_log - 1).max(0);
                let plane_bh = (bh_log - 1).max(0);
                let block_size_id_uv = INTER_BLOCK_SIZE_INDEX_LUT[(plane_bw * 6 + plane_bh) as usize];
                // A block under 8x8 predicts its chroma 2x2 samples at a time, each from the block it lies
                // under, when all of those are inter blocks.
                let mut sub8x8 = bw_log == 0 || bh_log == 0;
                if sub8x8 {
                    let dy = if bh_log == 0 { -1 } else { 0 };
                    let dx = if bw_log == 0 { -1 } else { 0 };
                    for (rows, cols) in [(dy, dx), (0, dx), (dy, 0)] {
                        sub8x8 &= neighbour(rows, cols).ref_frame[0] > INTRA;
                    }
                }

                if sub8x8 {
                    let brows = if bh_log == 2 { 4 } else { 2 };
                    let bcols = if bw_log == 2 { 4 } else { 2 };
                    for row in 0..brows {
                        let sub_row = if bh_log == 0 { row - 1 } else { 0 };
                        let sub_mi = neighbour(sub_row, 0);

                        if bw_log == 0 {
                            let sub_mi0 = neighbour(sub_row, -1);
                            let is_compound1 = c_int::from(sub_mi.ref_frame[1] > INTRA);
                            let is_compound0 = c_int::from(sub_mi0.ref_frame[1] > INTRA);
                            let differ = c_int::from(is_compound0 != is_compound1);
                            let type_index0 = Inter2x2ArrOffset + (is_compound0 << differ);
                            let type_index1 = Inter2x2ArrOffset + (is_compound1 << differ);
                            push(*map.offset(type_index0 as isize));
                            if type_index0 != type_index1 {
                                push(*map.offset(type_index1 as isize));
                            }
                            *map.offset(type_index0 as isize) += 2;
                            *map.offset(type_index1 as isize) += 2;
                            if let Some(pc) = pc.as_deref_mut() {
                                // Two 2x2 pieces in a row: the left one from the block to the left, the right
                                // one from this.
                                perf_inter_count(pc, td, AV1_PERF_INTER_CHROMA_2X2, true, 2, 2, 1, sub_mi0, false);
                                perf_inter_count(pc, td, AV1_PERF_INTER_CHROMA_2X2, true, 2, 2, 1, sub_mi, false);
                            }
                        } else {
                            let type_index = Inter2x2ArrOffset + c_int::from(is_compound);
                            push(take(map.offset(type_index as isize), 2 * bcols));
                            if let Some(pc) = pc.as_deref_mut() {
                                for _ in 0..bcols {
                                    perf_inter_count(pc, td, AV1_PERF_INTER_CHROMA_2X2, true, 2, 2, 1, sub_mi, false);
                                }
                            }
                        }
                    }
                } else if is_compound {
                    let is_warp_compound = (is_global_warp[0] || is_global_warp[1]) && bw_log >= 2 && bh_log >= 2;
                    let (list_type, section) = if is_warp_compound {
                        if comp_type == COMPOUND_DIFFWTD {
                            (CompoundDiffUvGlobalWarp, AV1_PERF_INTER_COMP_WARP_DIFF_UV)
                        } else {
                            (CompoundGlobalWarp, AV1_PERF_INTER_COMP_WARP)
                        }
                    } else if comp_type == COMPOUND_WEDGE {
                        (CompoundMasked, AV1_PERF_INTER_COMP_MASKED)
                    } else if comp_type == COMPOUND_DIFFWTD {
                        (CompoundDiffUv, AV1_PERF_INTER_COMP_DIFF_UV)
                    } else {
                        (CompoundAvrg, AV1_PERF_INTER_COMP_AVG)
                    };
                    let type_index = (list_type - 1) * SIZES + block_size_id_uv;
                    push(take(map.offset(type_index as isize), 2));
                    if let Some(pc) = pc.as_deref_mut() {
                        perf_inter_count(pc, td, section, true, 4 << plane_bw, 4 << plane_bh, 2, mi, is_warp_compound);
                    }
                } else {
                    let section = if is_chroma_warp { AV1_PERF_INTER_WARP } else { AV1_PERF_INTER_SINGLE };
                    if is_chroma_warp {
                        push(take(tile.gen_block_map_wrp.offset(block_size_id_uv as isize), 2));
                    } else {
                        push(take(map.offset(block_size_id_uv as isize), 2));
                    }
                    if let Some(pc) = pc.as_deref_mut() {
                        perf_inter_count(pc, td, section, true, 4 << plane_bw, 4 << plane_bh, 1, mi, is_chroma_warp);
                    }
                }
            }

            if is_obmc {
                // The blocks above, then the blocks to the left, that the prediction is blended with: at most
                // max_neighbor_obmc of each, one prediction block per neighbour and plane.
                let mut count = 0;
                if xd.up_available != 0 {
                    let x_mis = bw.min((*cm).mi_cols - mi_col);
                    let h = if bh_log > 4 { 3 } else { bh_log - 1 };
                    let huv = if h == 0 { 0 } else { h - 1 };
                    let obmc_chroma =
                        bsize > BLOCK_16X8 as u8 && bsize != BLOCK_4X16 as u8 && bsize != BLOCK_16X4 as u8;
                    let mut col = 0;
                    while col < x_mis && count < MAX_NEIGHBOR_OBMC[bw_log as usize] {
                        let mut above = col;
                        let mut w = c_int::from(MI_SIZE_WIDE_LOG2[neighbour(-1, above).sb_type as usize]);
                        if w == 0 {
                            w = 1;
                            above += 1;
                        }
                        // AV1 spec 7.11.3.9 (Overlapped motion compensation process):
                        // step4 = Clip3(2, 16, Num_4x4_Blocks_Wide[candSz]), capping each OBMC
                        // neighbor block at 64 samples (w <= 4) so scaled motion resets every 64 px.
                        w = w.min(bw_log).min(4);
                        let above_mi = neighbour(-1, above);
                        if above_mi.ref_frame[0] > INTRA {
                            count += 1;
                            let type_index_y = (ObmcAbove - 1) * SIZES + ((w << 2) | h);
                            push(take(map.offset(type_index_y as isize), 1));
                            if let Some(pc) = pc.as_deref_mut() {
                                perf_inter_count(
                                    pc,
                                    td,
                                    AV1_PERF_INTER_OBMC_ABOVE,
                                    false,
                                    4 << w,
                                    4 << h,
                                    1,
                                    above_mi,
                                    false,
                                );
                            }
                            if obmc_chroma {
                                let type_index_uv = (ObmcAbove - 1) * SIZES + (((w - 1) << 2) | huv);
                                push(take(map.offset(type_index_uv as isize), 2));
                                if let Some(pc) = pc.as_deref_mut() {
                                    perf_inter_count(
                                        pc,
                                        td,
                                        AV1_PERF_INTER_OBMC_ABOVE,
                                        true,
                                        4 << (w - 1),
                                        4 << huv,
                                        1,
                                        above_mi,
                                        false,
                                    );
                                }
                            }
                        }

                        assert!(above_mi.use_intrabc == 0);
                        col += 1 << w;
                    }
                }
                count = 0;
                if xd.left_available != 0 {
                    let y_mis = bh.min((*cm).mi_rows - mi_row);
                    let w = if bw_log > 4 { 3 } else { bw_log - 1 };
                    let wuv = if w == 0 { 0 } else { w - 1 };
                    let mut row = 0;
                    while row < y_mis && count < MAX_NEIGHBOR_OBMC[bh_log as usize] {
                        let mut left = row;
                        let mut h = c_int::from(MI_SIZE_HIGH_LOG2[neighbour(left, -1).sb_type as usize]);
                        if h == 0 {
                            h = 1;
                            left += 1;
                        }
                        // AV1 spec 7.11.3.9: step4 = Clip3(2, 16, Num_4x4_Blocks_High[candSz]),
                        // capping each left OBMC neighbor block at 64 samples (h <= 4).
                        h = h.min(bh_log).min(4);
                        let left_mi = neighbour(left, -1);
                        if left_mi.ref_frame[0] > INTRA {
                            count += 1;

                            let type_index_y = (ObmcLeft - 1) * SIZES + ((h << 2) | w);
                            let type_index_uv = (ObmcLeft - 1) * SIZES + (((h - 1) << 2) | wuv);
                            push(take(map.offset(type_index_y as isize), 1));
                            push(take(map.offset(type_index_uv as isize), 2));
                            if let Some(pc) = pc.as_deref_mut() {
                                perf_inter_count(
                                    pc,
                                    td,
                                    AV1_PERF_INTER_OBMC_LEFT,
                                    false,
                                    4 << w,
                                    4 << h,
                                    1,
                                    left_mi,
                                    false,
                                );
                                perf_inter_count(
                                    pc,
                                    td,
                                    AV1_PERF_INTER_OBMC_LEFT,
                                    true,
                                    4 << wuv,
                                    4 << (h - 1),
                                    1,
                                    left_mi,
                                    false,
                                );
                            }
                        }
                        assert!(left_mi.use_intrabc == 0);
                        row += 1 << h;
                    }
                }
            }
        }

        let y_use_palette = mi.palette_size[0] > 0;
        let uv_use_palette = mi.palette_size[1] > 0;
        // -parseopt time: the wavefront and the intra lists from here to the reconstruction blocks.
        let intra_begin = if INTRA_STAMPS.with(|stamps| stamps.get().0) { intra_time_stamp() } else { 0 };
        if let Some(edges) = wave.as_mut() {
            edges.at(mi_row >> (*cm).seq_params.mib_size_log2);
            if !is_inter || is_inter_intra {
                // The block has, or may have, transform blocks of the wavefront.
                edges.wake();
            }
        }
        if !is_inter || is_inter_intra {
            // AV1 spec 6.10.25 (is_mv_valid): an IntraBC motion vector cannot reference samples
            // within the current superblock (srcSbRow < activeSbRow, or srcSbRow == activeSbRow
            // with srcSb64Col < activeSb64Col - INTRABC_DELAY_SB64). Snapshot the highest
            // iteration reached before entering each superblock so all IntraBC blocks in the
            // same superblock share one wavefront iteration instead of serializing block by block.
            if (*cm).allow_intrabc != 0 {
                let sb_shift = (*cm).seq_params.mib_size_log2;
                let sb_key = ((mi_row >> sb_shift) << 16) | (mi_col >> sb_shift);
                if sb_key != tile.intrabc_sb {
                    tile.intrabc_sb = sb_key;
                    tile.intra_iter_max = tile.gen_intra_iter_y;
                    tile.intra_iter_max_uv = tile.gen_intra_iter_uv;
                }
            }
            let is_intrabc = mi.use_intrabc != 0;
            let bsize_uv = scale_chroma_bsize_420(bsize);
            // av1_get_tx_size: 4x4 for a lossless segment, else the block's transform size for luma and the
            // largest of the chroma block for chroma.
            let lossless = xd.lossless[mi.segment_id as usize] != 0;
            let tx_sizes = [
                if lossless { TX_4X4 as u8 } else { mi.tx_size },
                if lossless {
                    TX_4X4 as u8
                } else {
                    max_uv_txsize(mi.sb_type, xd.plane[1].subsampling_x, xd.plane[1].subsampling_y)
                },
            ];
            // The intra mode of the intra part of an inter-intra block.
            let interintra_mode =
                if is_inter_intra { u32::from(INTERINTRA_TO_INTRA_MODE[mi.interintra_mode as usize]) } else { 0 };
            // A block of 128 samples is predicted as units of 64.
            let unit_x_log = c_int::from(bw_log == 5 && !is_intrabc);
            let unit_y_log = c_int::from(bh_log == 5 && !is_intrabc);
            // With the edges: the highest iteration of the luma under the block's chroma, which a block
            // predicted from luma (CFL) waits for. The luma of the block itself is counted below. A block
            // under 8x8 carries the chroma of the blocks to its left and above it too: their luma is at
            // the edges now, before the block's own luma is entered there.
            let mut luma_under = NO_ITERATION;
            if let Some(edges) = wave.as_ref()
                && !is_chroma_ref
                && !uv_use_palette
                && !is_inter_intra
                && u32::from(mi.uv_mode) == UV_CFL_PRED as u32
                && (bw == 1 || bh == 1)
            {
                let (luma, legacy) = (&edges.planes[0], &edges.legacy[0]);
                let left = |row: c_int| {
                    if fast_txbs {
                        wave_iteration(luma.left[row as usize & WAVE_ROW_MASK])
                    } else {
                        legacy.rows[row as usize & WAVE_ROW_MASK][LEFT]
                    }
                };
                // The luma units under the chroma transform block: twice its size, from the even unit.
                let (first_col, first_row) = (mi_col & !1, mi_row & !1);
                let end_col = first_col + (2 << (TX_SIZE_WIDE_LOG2[tx_sizes[1] as usize] - 2));
                let end_row = first_row + (2 << (TX_SIZE_HIGH_LOG2[tx_sizes[1] as usize] - 2));
                if mi_col > first_col {
                    for row in mi_row..end_row {
                        luma_under = luma_under.max(left(row));
                    }
                }
                if mi_row > first_row {
                    for col in mi_col..end_col {
                        luma_under = luma_under.max(if fast_txbs {
                            wave_iteration(*luma.columns.offset(col as isize))
                        } else {
                            *legacy.above.offset(col as isize)
                        });
                    }
                }
                if mi_col > first_col && mi_row > first_row {
                    luma_under = luma_under.max(if fast_txbs {
                        wave_iteration(luma.corner[mi_row as usize & WAVE_ROW_MASK])
                    } else {
                        legacy.rows[mi_row as usize & WAVE_ROW_MASK][CORNER]
                    });
                }
            }
            if fast_txbs && let Some(edges) = wave.as_mut() {
                let block = IntraBlock {
                    bsize,
                    bsize_uv,
                    bw_log,
                    bh_log,
                    is_inter_intra,
                    interintra_mode,
                    tx_sizes,
                    unit_x_log,
                    unit_y_log,
                    y_use_palette,
                    uv_use_palette,
                    is_chroma_ref,
                    luma_under,
                };
                intra_block_edges(cm, xd, mi, td, tile, edges, map, &block);
            } else {
                if !y_use_palette {
                    let txw = if is_intrabc {
                        bw_log.min(4)
                    } else if is_inter_intra {
                        bw_log
                    } else {
                        TX_SIZE_WIDE_LOG2[tx_sizes[0] as usize] - 2
                    };
                    let txh = if is_intrabc {
                        bh_log.min(4)
                    } else if is_inter_intra {
                        bh_log
                    } else {
                        TX_SIZE_HIGH_LOG2[tx_sizes[0] as usize] - 2
                    };
                    let max_cnt_x = ((*cm).mi_cols - mi_col + (1 << txw) - 1) >> txw;
                    let max_cnt_y = ((*cm).mi_rows - mi_row + (1 << txh) - 1) >> txh;
                    let cnt_y = (1 << (bh_log - txh)) >> unit_y_log;
                    let cnt_x = (1 << (bw_log - txw)) >> unit_x_log;
                    let iter_grid_stride = td.iter_grid_stride;
                    let plane = IntraPlane {
                        iter_grid: td.gen_intra_iter_y.offset((mi_col + mi_row * iter_grid_stride) as isize),
                        iter_grid_stride,
                        mode: if is_inter_intra { interintra_mode } else { u32::from(mi.mode) },
                        txw,
                        txh,
                        is_intrabc,
                    };

                    let need_above = plane.need(NEED_ABOVE_LUT) && !is_intrabc;
                    let need_left = plane.need(NEED_LEFT_LUT) && !is_intrabc;
                    let need_right = plane.need(NEED_RIGHT_LUT);
                    let need_bot = plane.need(NEED_BOT_LUT);
                    let use_filter = mi.flags & MB_MODE_INFO::USE_FILTER_INTRA != 0;
                    let edges = plane.edge_limits(mi.angle_delta[0], use_filter, &mut tile.intra_single_edge);

                    let type_size = txw + txh;
                    let type_idx_base = if use_filter { IntraBlockOffset } else { IntraBlockOffset - 1 - type_size };
                    // The size of a transform block in 4x4 units. (The C++ had to declare these outside its loops:
                    // MSVC 14.51 at /O1 /Ot without /GL read subblk_w from a stack temporary it had not written
                    // yet when the declaration was in the innermost loop; docs/rust-port.md has the listing.)
                    let subblk_w = 1 << txw;
                    let subblk_h = 1 << txh;

                    for unit_y in 0..=unit_y_log {
                        for unit_x in 0..=unit_x_log {
                            let x_start = unit_x * cnt_x;
                            let x_end = (x_start + cnt_x).min(max_cnt_x);
                            let y_start = unit_y * cnt_y;
                            let y_end = (y_start + cnt_y).min(max_cnt_y);
                            for y in y_start..y_end {
                                for x in x_start..x_end {
                                    let col_off = x << txw;
                                    let row_off = y << txh;
                                    let have_top = y != 0 || xd.up_available != 0;
                                    let have_left = x != 0 || xd.left_available != 0;

                                    // Units above the block that are decoded, with those to the right of it.
                                    let mut above_available = c_int::from(have_top);
                                    let mut have_top_right = 0;
                                    if need_above {
                                        let xr =
                                            (xd.mb_to_right_edge >> 3) + ((4 << bw_log) - (col_off << 2) - (4 << txw));
                                        if need_right {
                                            let right_available = mi_col + (col_off + subblk_w) < xd.tile.mi_col_end;
                                            have_top_right = has_top_right(
                                                cm,
                                                bsize,
                                                mi_row,
                                                mi_col,
                                                c_int::from(have_top),
                                                c_int::from(right_available),
                                                mi.partition,
                                                tx_sizes[0],
                                                row_off,
                                                col_off,
                                                0,
                                                0,
                                            );
                                        }
                                        above_available =
                                            (if have_top { subblk_w.min(subblk_w + (xr >> 2)) } else { 0 })
                                                + (if have_top_right != 0 { subblk_w.min(xr >> 2) } else { 0 });
                                    }

                                    // The same to the left, with the units below.
                                    let mut left_available = c_int::from(have_left);
                                    let mut have_bottom_left = 0;
                                    if need_left {
                                        let yd =
                                            (xd.mb_to_bottom_edge >> 3) + ((4 << bh_log) - (row_off << 2) - (4 << txh));
                                        if need_bot {
                                            let bottom_available =
                                                yd > 0 && (mi_row + row_off + subblk_h) < xd.tile.mi_row_end;
                                            have_bottom_left = has_bottom_left(
                                                cm,
                                                bsize,
                                                mi_row,
                                                mi_col,
                                                c_int::from(bottom_available),
                                                c_int::from(have_left),
                                                mi.partition,
                                                tx_sizes[0],
                                                row_off,
                                                col_off,
                                                0,
                                                0,
                                            );
                                        }
                                        left_available =
                                            (if have_left { subblk_h.min(subblk_h + (yd >> 2)) } else { 0 })
                                                + (if have_bottom_left != 0 { subblk_h.min(yd >> 2) } else { 0 });
                                    }

                                    let iter_grid_blk = plane
                                        .iter_grid
                                        .offset((subblk_w * x + subblk_h * y * iter_grid_stride) as isize);
                                    let (above_left, above_available, left_available) =
                                        edges.dependencies(have_top, have_left, above_available, left_available);
                                    let iter;
                                    if let Some(edges) = wave.as_mut() {
                                        iter = wavefront_iteration_edges_legacy(
                                            &plane,
                                            &mut edges.legacy[0],
                                            mi_col + col_off,
                                            mi_row + row_off,
                                            above_left,
                                            above_available,
                                            left_available,
                                            NO_ITERATION,
                                            tile.intra_iter_max,
                                            tile.gen_intra_max_iter,
                                        );
                                        tile.gen_intra_iter_y = iter.max(tile.gen_intra_iter_y);
                                        luma_under = luma_under.max(iter);
                                        // The one entry of the grid that gen_pred_blocks.hlsl reads.
                                        *iter_grid_blk.offset((iter_grid_stride + subblk_w) as isize) = iter;
                                    } else {
                                        iter = wavefront_iteration(
                                            &plane,
                                            iter_grid_blk,
                                            above_left,
                                            above_available,
                                            left_available,
                                            -1,
                                            tile.intra_iter_max,
                                            tile.gen_intra_max_iter,
                                        );
                                        tile.gen_intra_iter_y = iter.max(tile.gen_intra_iter_y);
                                    }

                                    // Intra step timing (step_time.rs): the block's kind into its step.
                                    if !tile.perf_steps.is_null() {
                                        let kind = step_time::kind(
                                            plane.mode,
                                            mi.angle_delta[0],
                                            use_filter,
                                            is_intrabc,
                                            is_inter_intra,
                                        );
                                        // Filter intra runs its 4x2 units in diagonals: columns + rows - 1.
                                        let diagonals =
                                            if use_filter { ((1 << txw) + (2 << txh) - 1) as u32 } else { 0 };
                                        step_time::count(tile.perf_steps, iter, 0, kind, diagonals);
                                    }
                                    // The first block of an iteration the tile has not had: its lists start empty.
                                    if iter > tile.gen_intra_iter_set {
                                        clear_iteration_lists(map, tile, iter);
                                    }

                                    let type_index = iter * IntraTypeCount + type_idx_base;
                                    let list = map.offset(type_index as isize);
                                    *index_arr.offset(tile.gen_index_ptr as isize) =
                                        ((take(list, 1) << 2) | have_top_right | (have_bottom_left << 1)) as u32;
                                    tile.gen_index_ptr += 1;
                                }
                            }
                        }
                    }
                } else if let Some(edges) = wave.as_mut() {
                    // The luma of a palette block is not of the wavefront.
                    edges.legacy[0].pass(mi_col, mi_row, bw, bh);
                }

                if !uv_use_palette && !is_chroma_ref {
                    let mi_col_uv = mi_col >> 1;
                    let mi_row_uv = mi_row >> 1;
                    let iter_grid_stride_uv = td.iter_grid_stride_uv;
                    let txw = if is_intrabc || is_inter_intra {
                        bw_log_uv
                    } else {
                        TX_SIZE_WIDE_LOG2[tx_sizes[1] as usize] - 2
                    };
                    let txh = if is_intrabc || is_inter_intra {
                        bh_log_uv
                    } else {
                        TX_SIZE_HIGH_LOG2[tx_sizes[1] as usize] - 2
                    };
                    let plane = IntraPlane {
                        iter_grid: td.gen_intra_iter_uv.offset((mi_col_uv + mi_row_uv * iter_grid_stride_uv) as isize),
                        iter_grid_stride: iter_grid_stride_uv,
                        mode: if is_inter_intra { interintra_mode } else { u32::from(mi.uv_mode) },
                        txw,
                        txh,
                        is_intrabc,
                    };

                    let need_above = plane.need(NEED_ABOVE_LUT) && !is_intrabc;
                    let need_left = plane.need(NEED_LEFT_LUT) && !is_intrabc;
                    let need_right = plane.need(NEED_RIGHT_LUT);
                    let need_bot = plane.need(NEED_BOT_LUT);
                    let edges = plane.edge_limits(mi.angle_delta[1], false, &mut tile.intra_single_edge);
                    let is_cfl = plane.mode == UV_CFL_PRED as u32;

                    let cnt_y = 1 << (bh_log_uv - txh - unit_y_log);
                    let cnt_x = 1 << (bw_log_uv - txw - unit_x_log);

                    let type_size = txw + txh;
                    let subblk_w = 1 << txw;
                    let subblk_h = 1 << txh;

                    for unit_y in 0..=unit_y_log {
                        for unit_x in 0..=unit_x_log {
                            for suby in 0..cnt_y {
                                for subx in 0..cnt_x {
                                    let x = subx + unit_x * cnt_x;
                                    let y = suby + unit_y * cnt_y;
                                    let col_off = x << txw;
                                    let row_off = y << txh;
                                    let have_top = y != 0 || xd.chroma_up_available != 0;
                                    let have_left = x != 0 || xd.chroma_left_available != 0;
                                    let mut above_available = c_int::from(have_top);
                                    let mut have_top_right = 0;
                                    if need_above {
                                        let xr = (xd.mb_to_right_edge >> 4)
                                            + ((4 << bw_log_uv) - (col_off << 2) - (4 << txw));
                                        if need_right {
                                            let right_available =
                                                mi_col + ((col_off + subblk_w) << 1) < xd.tile.mi_col_end;
                                            have_top_right = has_top_right(
                                                cm,
                                                bsize_uv,
                                                mi_row,
                                                mi_col,
                                                c_int::from(have_top),
                                                c_int::from(right_available),
                                                mi.partition,
                                                tx_sizes[1],
                                                row_off,
                                                col_off,
                                                1,
                                                1,
                                            );
                                        }
                                        above_available =
                                            (if have_top { subblk_w.min(subblk_w + (xr >> 2)) } else { 0 })
                                                + (if have_top_right != 0 { subblk_w.min(xr >> 2) } else { 0 });
                                    }

                                    let mut left_available = c_int::from(have_left);
                                    let mut have_bottom_left = 0;
                                    if need_left {
                                        let yd = (xd.mb_to_bottom_edge >> 4)
                                            + ((4 << bh_log_uv) - (row_off << 2) - (4 << txh));
                                        if need_bot {
                                            let bottom_available =
                                                yd > 0 && (mi_row + ((row_off + subblk_h) << 1)) < xd.tile.mi_row_end;
                                            have_bottom_left = has_bottom_left(
                                                cm,
                                                bsize_uv,
                                                mi_row,
                                                mi_col,
                                                c_int::from(bottom_available),
                                                c_int::from(have_left),
                                                mi.partition,
                                                tx_sizes[1],
                                                row_off,
                                                col_off,
                                                1,
                                                1,
                                            );
                                        }
                                        left_available =
                                            (if have_left { subblk_h.min(subblk_h + (yd >> 2)) } else { 0 })
                                                + (if have_bottom_left != 0 { subblk_h.min(yd >> 2) } else { 0 });
                                    }

                                    let iter_grid_blk = plane
                                        .iter_grid
                                        .offset((subblk_w * x + subblk_h * y * iter_grid_stride_uv) as isize);
                                    let (above_left, above_available, left_available) =
                                        edges.dependencies(have_top, have_left, above_available, left_available);
                                    let iter;
                                    if let Some(edges) = wave.as_mut() {
                                        iter = wavefront_iteration_edges_legacy(
                                            &plane,
                                            &mut edges.legacy[1],
                                            mi_col_uv + col_off,
                                            mi_row_uv + row_off,
                                            above_left,
                                            above_available,
                                            left_available,
                                            // A CFL block also reads the luma under it.
                                            if is_cfl { luma_under } else { NO_ITERATION },
                                            tile.intra_iter_max_uv,
                                            tile.gen_intra_max_iter,
                                        );
                                        tile.gen_intra_iter_uv = iter.max(tile.gen_intra_iter_uv);
                                        // The one entry of the grid that gen_pred_blocks.hlsl reads.
                                        *iter_grid_blk.offset((iter_grid_stride_uv + subblk_w) as isize) = iter;
                                    } else {
                                        // A CFL block also reads the luma under it.
                                        let mut luma_iter = -1;
                                        if is_cfl {
                                            let iter_grid_stride = td.iter_grid_stride;
                                            let y_grid = td.gen_intra_iter_y.offset(
                                                (((mi_col_uv + col_off) << 1)
                                                    + ((mi_row_uv + row_off) << 1) * iter_grid_stride)
                                                    as isize,
                                            );
                                            for yit in 1..=(subblk_h << 1) {
                                                for xit in 1..=(subblk_w << 1) {
                                                    luma_iter = luma_iter
                                                        .max(*y_grid.offset((xit + yit * iter_grid_stride) as isize));
                                                }
                                            }
                                        }
                                        iter = wavefront_iteration(
                                            &plane,
                                            iter_grid_blk,
                                            above_left,
                                            above_available,
                                            left_available,
                                            luma_iter,
                                            tile.intra_iter_max_uv,
                                            tile.gen_intra_max_iter,
                                        );
                                        tile.gen_intra_iter_uv = iter.max(tile.gen_intra_iter_uv);
                                    }

                                    // Intra step timing (step_time.rs): the block's kind into its step.
                                    if !tile.perf_steps.is_null() {
                                        let kind = step_time::kind(
                                            plane.mode,
                                            mi.angle_delta[1],
                                            false,
                                            is_intrabc,
                                            is_inter_intra,
                                        );
                                        step_time::count(tile.perf_steps, iter, 1, kind, 0);
                                    }
                                    // The first block of an iteration the tile has not had: its lists start empty.
                                    if iter > tile.gen_intra_iter_set {
                                        clear_iteration_lists(map, tile, iter);
                                    }

                                    let type_index = iter * IntraTypeCount + IntraBlockOffset - 1 - type_size;
                                    let list = map.offset(type_index as isize);
                                    *index_arr.offset(tile.gen_index_ptr as isize) =
                                        ((take(list, 2) << 2) | have_top_right | (have_bottom_left << 1)) as u32;
                                    tile.gen_index_ptr += 1;
                                }
                            }
                        }
                    }
                } else if !is_chroma_ref && let Some(edges) = wave.as_mut() {
                    // The chroma of a palette block.
                    edges.legacy[1].pass(mi_col >> 1, mi_row >> 1, 1 << bw_log_uv, 1 << bh_log_uv);
                }
            }
        } else if let Some(edges) = wave.as_mut()
            && edges.idle == 0
        {
            // An inter block is predicted before the wavefront: the intra blocks next to it do not wait
            // for it. (Nothing to enter while the tile is idle.)
            if fast_txbs {
                edges.planes[0].pass(mi_col, mi_row, bw, bh);
                if !is_chroma_ref {
                    edges.planes[1].pass(mi_col >> 1, mi_row >> 1, 1 << bw_log_uv, 1 << bh_log_uv);
                }
            } else {
                edges.legacy[0].pass(mi_col, mi_row, bw, bh);
                if !is_chroma_ref {
                    edges.legacy[1].pass(mi_col >> 1, mi_row >> 1, 1 << bw_log_uv, 1 << bh_log_uv);
                }
            }
        }

        if intra_begin != 0 {
            let took = intra_time_stamp().wrapping_sub(intra_begin);
            INTRA_STAMPS.with(|stamps| {
                let (count, sum) = stamps.get();
                stamps.set((count, sum + took));
            });
        }

        // Palette prediction is copied even when the block has no residual. OBMC needs this pass
        // only to add a residual after blending. Match the records in gen_pred_blocks.hlsl.
        let obmc_residual = is_obmc && mi.skip == 0;
        if y_use_palette || obmc_residual {
            let type_index = ReconBlockOffset + bw_log + 6 * bh_log;
            *index_arr.offset(tile.gen_index_ptr as isize) = take(map.offset(type_index as isize), 1) as u32;
            tile.gen_index_ptr += 1;
        }
        if (uv_use_palette || obmc_residual) && !is_chroma_ref {
            let type_index = ReconBlockOffset + bw_log_uv + 6 * bh_log_uv;
            *index_arr.offset(tile.gen_index_ptr as isize) = take(map.offset(type_index as isize), 2) as u32;
            tile.gen_index_ptr += 1;
        }
    }
}

/// The wavefront iterations whose lists are cleared at once when a tile reaches an iteration whose lists
/// are not empty yet: 40 KiB of counters.
const ITERATION_CLEAR_STEP: c_int = 1024;

/// The lists of the wavefront iterations a tile has not had start empty. The setup of a tile clears those
/// of its first iterations (`gen_intra_iter_set`, and 16 more: `setup_tile`); a block of a later
/// iteration clears the lists from where the cleared ones end up to those of
/// [`ITERATION_CLEAR_STEP`] iterations past its own, or to the end of the tile's lists. Everything that
/// reads the lists reads those of the iterations the tile has reached, and one counter more (the
/// recording, `rav1g_decode_frame_record`).
///
/// The C++ cleared all the lists the tile can have on the first such block: 5.2 MB for a 4K frame with
/// one tile, in every frame whose intra blocks reach 257 iterations (a third of the frames of a heavy 4K
/// clip), where the frame then uses a few thousand counters.
///
/// # Safety
/// `map` is the block map of `tile`, whose lists are as its setup left them or as this function did.
#[cold]
#[inline(never)]
unsafe fn clear_iteration_lists(map: *mut c_int, tile: &mut av1_tile_data, iter: c_int) {
    let max_iter = tile.gen_intra_max_iter;
    // Where the lists of the tile end, as the setup has it: `gen_iter_clear_offset` and the bytes behind.
    let end_of_lists = tile.gen_iter_clear_offset + tile.gen_iter_clear_size / size_of::<c_int>() as c_int;
    let reached = iter.saturating_add(ITERATION_CLEAR_STEP).min(max_iter);
    // The lists of the iterations up to `reached`, and of 16 more, as the setup clears them.
    let end = if reached >= max_iter { end_of_lists } else { ((reached + 16) * 10 + 256).min(end_of_lists) };
    let from = tile.gen_iter_clear_offset;
    if end > from {
        // SAFETY: the caller's contract: inside the tile's part of the block map.
        unsafe { map.offset(from as isize).write_bytes(0, (end - from) as usize) };
        tile.gen_iter_clear_offset = end;
        tile.gen_iter_clear_size = (end_of_lists - end) * size_of::<c_int>() as c_int;
    }
    tile.gen_intra_iter_set = reached;
}

/// The wavefront iteration of a transform block: one more than the highest iteration of the units it
/// reads (the row above from `1 - above_left` to `above_available`, the column to the left down to
/// `left_available`, and `other`, the luma under a CFL block), written to the units along its right and
/// bottom edge, where the blocks that read it look.
///
/// An intra block copy block reads samples anywhere in what the tile has decoded, so it takes an
/// iteration of its own behind the last one of the tile (`last_iter`). `max_iter` is where the tile's
/// lists end.
///
/// # Safety
/// `iter_grid_blk` is the grid of the plane at the block; the block and the units it reads are in it.
#[expect(clippy::too_many_arguments, reason = "what the two planes share of the C++ loop body")]
#[inline(always)]
unsafe fn wavefront_iteration(
    plane: &IntraPlane,
    iter_grid_blk: *mut c_int,
    above_left: c_int,
    above_available: c_int,
    left_available: c_int,
    other: c_int,
    last_iter: c_int,
    max_iter: c_int,
) -> c_int {
    let stride = plane.iter_grid_stride as isize;
    let subblk_w = 1isize << plane.txw;
    let subblk_h = 1isize << plane.txh;
    // SAFETY: the caller's contract.
    unsafe {
        let mut iter = -1;
        for it in (1 - above_left) as isize..=above_available as isize {
            iter = iter.max(*iter_grid_blk.offset(it));
        }
        for it in 1..=left_available as isize {
            iter = iter.max(*iter_grid_blk.offset(it * stride));
        }
        iter = iter.max(other);
        iter += 1;
        if plane.is_intrabc {
            iter = last_iter + 1;
        }
        iter = iter.min(max_iter);
        for it in 1..=subblk_h {
            *iter_grid_blk.offset(it * stride + subblk_w) = iter;
        }
        for it in 1..=subblk_w {
            *iter_grid_blk.offset(it + subblk_h * stride) = iter;
        }
        iter
    }
}

/// What [`av1_mi_push_block`] has worked out of an intra block (or the intra part of an inter-intra
/// block) for [`intra_block_edges`].
struct IntraBlock {
    bsize: u8,
    bsize_uv: u8,
    bw_log: c_int,
    bh_log: c_int,
    is_inter_intra: bool,
    interintra_mode: u32,
    tx_sizes: [u8; 2],
    unit_x_log: c_int,
    unit_y_log: c_int,
    y_use_palette: bool,
    uv_use_palette: bool,
    is_chroma_ref: bool,
    /// The highest iteration of the luma under the block's chroma before the block's own luma.
    luma_under: c_int,
}

/// The wavefront and the intra lists of a block, with the wavefront at the edges of the tile
/// ([`WaveEdges`]): what the loops of [`av1_mi_push_block`] do for its luma and its chroma, transform block
/// by transform block in the same order and with the same arithmetic, in a function of its own.
///
/// In the body of `push_block` the tile, the edges and the lists are all reached through raw pointers,
/// so every store into a list made the compiler read the tile's fields and the loop's values again, and
/// the body has more values than registers: a block of a heavy key frame took about 1700 instructions
/// there (docs/phase2-rav1d.md, "The block lists on the CPU"). Here the tile and the edges are references
/// the lists cannot alias, and the tile's counters stay in registers through the loop.
///
/// # Safety
/// As the loops of [`push_block`]: `edges` are the edges of the block's tile, `map` its block map, and its
/// index list has room for an entry for each transform block.
#[expect(clippy::too_many_arguments, reason = "what push_block has worked out of the block")]
#[inline(never)]
#[target_feature(enable = "sse4.1")]
unsafe fn intra_block_edges(
    cm: *mut AV1_COMMON,
    xd: &MACROBLOCKD,
    mi: &MB_MODE_INFO,
    td: &av1_frame_thread_data,
    tile: &mut av1_tile_data,
    edges: &mut WaveEdges,
    map: *mut c_int,
    b: &IntraBlock,
) {
    let mi_row = i32::from(mi.mi_row);
    let mi_col = i32::from(mi.mi_col);
    // SAFETY: the caller's contract.
    unsafe {
        let mut luma_under = wave_entry(b.luma_under);
        if !b.y_use_palette {
            let highest = intra_plane::<false>(cm, xd, mi, td, tile, &mut edges.planes[0], map, b, NO_ENTRY);
            luma_under = luma_under.min(highest);
        } else {
            // The luma of a palette block is not of the wavefront.
            edges.planes[0].pass(mi_col, mi_row, 1 << b.bw_log, 1 << b.bh_log);
        }
        if b.is_chroma_ref {
            return;
        }
        if !b.uv_use_palette {
            intra_plane::<true>(cm, xd, mi, td, tile, &mut edges.planes[1], map, b, luma_under);
        } else {
            // The chroma of a palette block.
            let (bw_log_uv, bh_log_uv) = ((b.bw_log - 1).max(0), (b.bh_log - 1).max(0));
            edges.planes[1].pass(mi_col >> 1, mi_row >> 1, 1 << bw_log_uv, 1 << bh_log_uv);
        }
    }
}

// What a mode reads of its neighbours (`IntraPlane::need`, `IntraPlane::edge_limits`), a bit each.
const RULE_NEED_ABOVE: u16 = 1 << 0;
const RULE_NEED_LEFT: u16 = 1 << 1;
const RULE_NEED_RIGHT: u16 = 1 << 2;
const RULE_NEED_BOT: u16 = 1 << 3;
const RULE_CORNER: u16 = 1 << 4;
const RULE_CLIPPED_CORNER: u16 = 1 << 5;
/// The units of the row above it reads: the transform block's width, its height, or all there are.
const RULE_ABOVE_W: u32 = 6;
const RULE_ABOVE_H: u32 = 7;
const RULE_ABOVE_ALL: u32 = 8;
/// The same of the column to the left: height, width, all.
const RULE_LEFT_H: u32 = 9;
const RULE_LEFT_W: u32 = 10;
const RULE_LEFT_ALL: u32 = 11;
const RULE_SINGLE_EDGE: u16 = 1 << 12;
/// The row of filter intra, behind the 14 modes.
const RULE_FILTER_INTRA: usize = 14 * 8;

/// By mode and `(angle delta + 3) & 7`.
static INTRA_RULES: [u16; 15 * 8] = intra_rules();

const fn intra_rules() -> [u16; 15 * 8] {
    let mut rules = [0u16; 15 * 8];
    let mut at = 0;
    while at < rules.len() {
        let filter = at >= RULE_FILTER_INTRA;
        let mode = if filter { 0 } else { at / 8 };
        let delta = (at % 8) as i32 - 3;
        let mut rule = 0;
        if NEED_ABOVE_LUT >> mode & 1 != 0 {
            rule |= RULE_NEED_ABOVE;
        }
        if NEED_LEFT_LUT >> mode & 1 != 0 {
            rule |= RULE_NEED_LEFT;
        }
        if NEED_RIGHT_LUT >> mode & 1 != 0 {
            rule |= RULE_NEED_RIGHT;
        }
        if NEED_BOT_LUT >> mode & 1 != 0 {
            rule |= RULE_NEED_BOT;
        }
        if NEED_ABOVE_LEFT_LUT >> mode & 1 != 0 {
            rule |= RULE_CORNER | RULE_CLIPPED_CORNER;
        }
        let all = 1 << RULE_ABOVE_ALL | 1 << RULE_LEFT_ALL;
        if filter || mode > 8 {
            rule |= all;
        } else if mode == 0 {
            rule = rule & !RULE_CORNER | all;
        } else if mode <= 2 && delta == 0 {
            rule &= !RULE_CORNER;
            rule |= if mode == 1 { 1 << RULE_ABOVE_W } else { 1 << RULE_LEFT_H };
        } else if delta <= 3 {
            let flags = INTRA_MODE_SHADER_PARAMS[((mode - 1) * 7 + (delta + 3) as usize) * 4 + 2];
            rule |= ((flags >> 4 & 1) as u16) << RULE_ABOVE_W | ((flags >> 5 & 1) as u16) << RULE_ABOVE_H;
            rule |= ((flags >> 6 & 1) as u16) << RULE_LEFT_H | ((flags >> 7 & 1) as u16) << RULE_LEFT_W;
            if flags >> 4 & 3 == 0 || flags >> 6 & 3 == 0 {
                rule |= RULE_SINGLE_EDGE;
            }
        }
        rules[at] = rule;
        at += 1;
    }
    rules
}

/// `count` entries from `first` on become `value`, the others of the eight stay as they are.
///
/// # Safety
/// `first` is valid for reading and writing `count` entries rounded up to eight.
#[inline(always)]
unsafe fn blend_entries(first: *mut u16, count: usize, value: std::arch::x86_64::__m128i) {
    use std::arch::x86_64::*;
    // SAFETY: the caller's contract; SSE2.
    unsafe {
        let mut at = 0;
        loop {
            let mask = _mm_loadu_si128(ENTRY_MASK.as_ptr().add(8 - (count - at).min(8)).cast());
            let old = _mm_loadu_si128(first.add(at).cast());
            _mm_storeu_si128(
                first.add(at).cast(),
                _mm_or_si128(_mm_and_si128(mask, old), _mm_andnot_si128(mask, value)),
            );
            at += 8;
            if at >= count {
                return;
            }
        }
    }
}

/// [`intra_plane_edges`], with the way of its own for a block that is one transform block in the plane.
///
/// # Safety
/// As for [`intra_block_edges`].
#[expect(clippy::too_many_arguments, reason = "the arguments of intra_block_edges, and the plane")]
#[inline]
#[target_feature(enable = "sse4.1")]
unsafe fn intra_plane<const CHROMA: bool>(
    cm: *mut AV1_COMMON,
    xd: &MACROBLOCKD,
    mi: &MB_MODE_INFO,
    td: &av1_frame_thread_data,
    tile: &mut av1_tile_data,
    edges: &mut WavePlane,
    map: *mut c_int,
    b: &IntraBlock,
    luma_under: u16,
) -> u16 {
    use std::arch::x86_64::{_mm_cvtsi128_si32, _mm_min_epu16, _mm_minpos_epu16, _mm_set1_epi16};
    // SAFETY: the caller's contract.
    unsafe {
        let tx_size = b.tx_sizes[usize::from(CHROMA)];
        let (txw, txh) = (TX_SIZE_WIDE_LOG2[tx_size as usize] - 2, TX_SIZE_HIGH_LOG2[tx_size as usize] - 2);
        let (bw_log, bh_log) =
            if CHROMA { ((b.bw_log - 1).max(0), (b.bh_log - 1).max(0)) } else { (b.bw_log, b.bh_log) };
        if (txw ^ bw_log) | (txh ^ bh_log) | c_int::from(b.is_inter_intra) != 0 {
            return intra_plane_edges::<CHROMA>(cm, xd, mi, td, tile, edges, map, b, luma_under);
        }
        let ss = c_int::from(CHROMA);
        let (w, h) = (1 << txw, 1 << txh);
        let mode = if CHROMA { mi.uv_mode } else { mi.mode } as usize;
        let use_filter = !CHROMA && mi.flags & MB_MODE_INFO::USE_FILTER_INTRA != 0;
        let rule = if use_filter {
            INTRA_RULES[RULE_FILTER_INTRA]
        } else {
            INTRA_RULES[mode * 8 + ((mi.angle_delta[usize::from(CHROMA)] + 3) as usize & 7)]
        };
        let (have_top, have_left) = if CHROMA {
            (xd.chroma_up_available != 0, xd.chroma_left_available != 0)
        } else {
            (xd.up_available != 0, xd.left_available != 0)
        };
        // From the block's right and bottom edge to the frame's, in units of the plane.
        let to_right = (xd.mb_to_right_edge >> (3 + ss)) >> 2;
        let to_bottom = (xd.mb_to_bottom_edge >> (3 + ss)) >> 2;
        let (mi_row, mi_col) = (i32::from(mi.mi_row), i32::from(mi.mi_col));
        // The units above the block that are decoded, and to the left: 0 or 1 for a mode that reads none.
        let mut above = c_int::from(have_top) * if rule & RULE_NEED_ABOVE != 0 { w.min(w + to_right) } else { 1 };
        let mut left = c_int::from(have_left) * if rule & RULE_NEED_LEFT != 0 { h.min(h + to_bottom) } else { 1 };
        let mut corners = 0;
        if rule & (RULE_NEED_RIGHT | RULE_NEED_BOT) != 0 {
            let bsize = if CHROMA { b.bsize_uv } else { b.bsize };
            if rule & RULE_SINGLE_EDGE != 0 {
                tile.intra_single_edge = 1;
            }
            if rule & RULE_NEED_RIGHT != 0
                && have_top
                && mi_col + (w << ss) < xd.tile.mi_col_end
                && has_top_right(cm, bsize, mi_row, mi_col, 1, 1, mi.partition, tx_size, 0, 0, ss, ss) != 0
            {
                corners = 1;
                above += w.min(to_right);
            }
            if rule & RULE_NEED_BOT != 0
                && have_left
                && to_bottom > 0
                && mi_row + (h << ss) < xd.tile.mi_row_end
                && has_bottom_left(cm, bsize, mi_row, mi_col, 1, 1, mi.partition, tx_size, 0, 0, ss, ss) != 0
            {
                corners |= 2;
                left += h.min(to_bottom);
            }
        }
        // What it waits for (`IntraEdgeLimits::dependencies`).
        let bit = |at: u32| c_int::from(rule >> at & 1);
        let above_limit = (bit(RULE_ABOVE_W) << txw) + (bit(RULE_ABOVE_H) << txh) + (bit(RULE_ABOVE_ALL) << 20);
        let left_limit = (bit(RULE_LEFT_H) << txh) + (bit(RULE_LEFT_W) << txw) + (bit(RULE_LEFT_ALL) << 20);
        let wait_above = above.min(above_limit.max(c_int::from(left == 0)));
        let wait_left = left.min(left_limit.max(c_int::from(above == 0)));
        let (col, row) = (mi_col >> ss, mi_row >> ss);
        let first = row as usize & WAVE_ROW_MASK;
        let columns = edges.columns.offset(col as isize);
        let around = _mm_min_epu16(lowest(columns, wait_above), lowest(edges.left.as_ptr().add(first), wait_left));
        let mut entry = _mm_cvtsi128_si32(_mm_minpos_epu16(around)) as u16;
        if CHROMA && mode == UV_CFL_PRED as usize {
            entry = entry.min(luma_under);
        }
        // (An unavailable neighbour's corner is "no iteration" or not asked for.)
        if have_top & have_left & (rule & RULE_CORNER != 0) {
            entry = entry.min(*edges.corner.as_ptr().add(first));
        }
        entry = entry.wrapping_sub(1).max((0xFFFE - tile.gen_intra_max_iter).max(0) as u16);
        // `WavePlane::commit`.
        let value = _mm_set1_epi16(entry as i16);
        let above_right = *columns.add(w as usize - 1);
        blend_entries(columns, w as usize, value);
        blend_entries(edges.left.as_mut_ptr().add(first), h as usize, value);
        blend_entries(edges.corner.as_mut_ptr().add(first), h as usize, value);
        *edges.corner.as_mut_ptr().add(first) = above_right;
        let iter = wave_iteration(entry);
        // The one entry of the grid that gen_pred_blocks.hlsl reads.
        let stride = (if CHROMA { td.iter_grid_stride_uv } else { td.iter_grid_stride }) as isize;
        let grid = if CHROMA { td.gen_intra_iter_uv } else { td.gen_intra_iter_y };
        *grid.offset((col + w) as isize + (row as isize + 1) * stride) = iter;
        if iter > tile.gen_intra_iter_set {
            clear_iteration_lists(map, tile, iter);
        }
        let type_base = if use_filter { IntraBlockOffset } else { IntraBlockOffset - 1 - (txw + txh) };
        let list = map.offset((iter * IntraTypeCount + type_base) as isize);
        let index_ptr = tile.gen_index_ptr;
        *tile.gen_indexes.offset(index_ptr as isize) = ((take(list, 1 + c_int::from(CHROMA)) << 2) | corners) as u32;
        tile.gen_index_ptr = index_ptr + 1;
        let iter_high = if CHROMA { &mut tile.gen_intra_iter_uv } else { &mut tile.gen_intra_iter_y };
        *iter_high = (*iter_high).max(iter);
        entry
    }
}

/// [`intra_block_edges`] for one plane: luma, or the chroma of 4:2:0 (`CHROMA`). `luma_under` is what a CFL
/// block of chroma waits for besides its neighbours. Returns the lowest entry (the highest iteration) it gave.
///
/// What does not differ between the transform blocks of the block is worked out once: the rule of the mode, and
/// whether the samples right of the block's top right corner and below its bottom left one are decoded (the tables
/// of `has_top_right` and `has_bottom_left`; inside the block it is the transform block's place that says).
///
/// # Safety
/// As for [`intra_block_edges`].
#[expect(clippy::too_many_arguments, reason = "the arguments of intra_block_edges, and the plane")]
#[inline(never)]
#[target_feature(enable = "sse4.1")]
unsafe fn intra_plane_edges<const CHROMA: bool>(
    cm: *mut AV1_COMMON,
    xd: &MACROBLOCKD,
    mi: &MB_MODE_INFO,
    td: &av1_frame_thread_data,
    tile: &mut av1_tile_data,
    edges: &mut WavePlane,
    map: *mut c_int,
    b: &IntraBlock,
    luma_under: u16,
) -> u16 {
    use std::arch::x86_64::{_mm_cvtsi128_si32, _mm_min_epu16, _mm_minpos_epu16};
    let mi_row = i32::from(mi.mi_row);
    let mi_col = i32::from(mi.mi_col);
    let ss = c_int::from(CHROMA);
    // SAFETY: the caller's contract.
    unsafe {
        let (bw_log, bh_log) =
            if CHROMA { ((b.bw_log - 1).max(0), (b.bh_log - 1).max(0)) } else { (b.bw_log, b.bh_log) };
        let tx_size = b.tx_sizes[usize::from(CHROMA)];
        // The intra part of an inter-intra block is one unit of prediction.
        let whole = b.is_inter_intra;
        let (txw, txh) = if whole {
            (bw_log, bh_log)
        } else {
            (TX_SIZE_WIDE_LOG2[tx_size as usize] - 2, TX_SIZE_HIGH_LOG2[tx_size as usize] - 2)
        };
        let (w, h) = (1 << txw, 1 << txh);
        let (plane_bw, plane_bh) = (1 << bw_log, 1 << bh_log);
        // The units of the plane the transform blocks begin in: luma has none outside the frame.
        let (col_end, row_end) = if CHROMA {
            (plane_bw, plane_bh)
        } else {
            (plane_bw.min((*cm).mi_cols - mi_col), plane_bh.min((*cm).mi_rows - mi_row))
        };
        let (unit_w, unit_h) = (plane_bw >> b.unit_x_log, plane_bh >> b.unit_y_log);
        let (plane_col, plane_row) = (mi_col >> ss, mi_row >> ss);
        let mode = if b.is_inter_intra {
            b.interintra_mode
        } else if CHROMA {
            u32::from(mi.uv_mode)
        } else {
            u32::from(mi.mode)
        } as usize;
        let use_filter = !CHROMA && mi.flags & MB_MODE_INFO::USE_FILTER_INTRA != 0;
        let delta = mi.angle_delta[usize::from(CHROMA)];
        let rule = if use_filter {
            INTRA_RULES[RULE_FILTER_INTRA]
        } else {
            INTRA_RULES[mode * 8 + ((delta + 3) as usize & 7)]
        };
        if rule & RULE_SINGLE_EDGE != 0 {
            tile.intra_single_edge = 1;
        }
        let bit = |at: u32| c_int::from(rule >> at & 1);
        let above_limit = (bit(RULE_ABOVE_W) << txw) + (bit(RULE_ABOVE_H) << txh) + (bit(RULE_ABOVE_ALL) << 20);
        let left_limit = (bit(RULE_LEFT_H) << txh) + (bit(RULE_LEFT_W) << txw) + (bit(RULE_LEFT_ALL) << 20);
        let type_base = if use_filter { IntraBlockOffset } else { IntraBlockOffset - 1 - (txw + txh) };
        // A CFL block also reads the luma under it.
        let other = if CHROMA && mode == UV_CFL_PRED as usize { luma_under } else { NO_ENTRY };
        let (up_available, left_available) = if CHROMA {
            (xd.chroma_up_available != 0, xd.chroma_left_available != 0)
        } else {
            (xd.up_available != 0, xd.left_available != 0)
        };
        let bsize = if CHROMA { b.bsize_uv } else { b.bsize };
        let need_right = rule & RULE_NEED_RIGHT != 0;
        let need_bot = rule & RULE_NEED_BOT != 0;
        // The long way for each transform block: an inter-intra block is asked with the size of its residual
        // transform, and in a block wider than 64 samples the parts of 64 have edges of their own.
        let long_way = whole || b.bw_log == 5;
        let corner_right = need_right
            && !long_way
            && has_top_right(cm, bsize, mi_row, mi_col, 1, 1, mi.partition, tx_size, 0, plane_bw - w, ss, ss) != 0;
        let corner_bottom = need_bot
            && !long_way
            && has_bottom_left(cm, bsize, mi_row, mi_col, 1, 1, mi.partition, tx_size, plane_bh - h, 0, ss, ss) != 0;
        let (tile_col_end, tile_row_end) = (xd.tile.mi_col_end, xd.tile.mi_row_end);
        // From the block's right and bottom edge to the frame's, in units of the plane.
        let to_right = (xd.mb_to_right_edge >> (3 + ss)) >> 2;
        let to_bottom = (xd.mb_to_bottom_edge >> (3 + ss)) >> 2;

        let stride = (if CHROMA { td.iter_grid_stride_uv } else { td.iter_grid_stride }) as isize;
        let grid = if CHROMA { td.gen_intra_iter_uv } else { td.gen_intra_iter_y }
            .offset(plane_col as isize + w as isize + (plane_row as isize + 1) * stride);
        let index_arr = tile.gen_indexes;
        let mut index_ptr = tile.gen_index_ptr;
        let mut iter_set = tile.gen_intra_iter_set;
        let max_entry = (0xFFFE - tile.gen_intra_max_iter).max(0) as u16;
        let take_by = 1 + c_int::from(CHROMA);
        let mut highest = NO_ENTRY;
        for unit_y in 0..=b.unit_y_log {
            for unit_x in 0..=b.unit_x_log {
                let mut row_off = unit_y * unit_h;
                let y_end = (row_off + unit_h).min(row_end);
                let x_start = unit_x * unit_w;
                let x_end = (x_start + unit_w).min(col_end);
                while row_off < y_end {
                    let have_top = row_off != 0 || up_available;
                    let yd = to_bottom + plane_bh - row_off - h;
                    let mut col_off = x_start;
                    while col_off < x_end {
                        let have_left = col_off != 0 || left_available;
                        let xr = to_right + plane_bw - col_off - w;
                        let mut top_right = false;
                        if need_right {
                            let there = have_top && mi_col + ((col_off + w) << ss) < tile_col_end;
                            top_right = if !long_way {
                                there && (col_off + w < plane_bw || (row_off == 0 && corner_right))
                            } else {
                                there
                                    && has_top_right(
                                        cm,
                                        bsize,
                                        mi_row,
                                        mi_col,
                                        1,
                                        1,
                                        mi.partition,
                                        tx_size,
                                        row_off,
                                        col_off,
                                        ss,
                                        ss,
                                    ) != 0
                            };
                        }
                        let mut bottom_left = false;
                        if need_bot {
                            let there = have_left && yd > 0 && mi_row + ((row_off + h) << ss) < tile_row_end;
                            bottom_left = if !long_way {
                                there && col_off == 0 && (row_off + h < plane_bh || corner_bottom)
                            } else {
                                there
                                    && has_bottom_left(
                                        cm,
                                        bsize,
                                        mi_row,
                                        mi_col,
                                        1,
                                        1,
                                        mi.partition,
                                        tx_size,
                                        row_off,
                                        col_off,
                                        ss,
                                        ss,
                                    ) != 0
                            };
                        }
                        // The units above the block that are decoded, with those to the right of it, and to the left,
                        // with those below: 0 or 1 for a mode that reads none.
                        let above = if rule & RULE_NEED_ABOVE != 0 {
                            (if have_top { w.min(w + xr) } else { 0 }) + (if top_right { w.min(xr) } else { 0 })
                        } else {
                            c_int::from(have_top)
                        };
                        let left = if rule & RULE_NEED_LEFT != 0 {
                            (if have_left { h.min(h + yd) } else { 0 }) + (if bottom_left { h.min(yd) } else { 0 })
                        } else {
                            c_int::from(have_left)
                        };
                        // What it waits for (`IntraEdgeLimits::dependencies`).
                        let (corner_rule, wait_above, wait_left) = if (above | left) < 0 {
                            // Chroma outside the frame.
                            (if above < 0 { 0 } else { RULE_CLIPPED_CORNER }, above.max(0), left.max(0))
                        } else {
                            (
                                RULE_CORNER,
                                above.min(above_limit.max(c_int::from(left == 0))),
                                left.min(left_limit.max(c_int::from(above == 0))),
                            )
                        };
                        let (col, row) = (plane_col + col_off, plane_row + row_off);
                        let first = row as usize & WAVE_ROW_MASK;
                        let around = _mm_min_epu16(
                            lowest(edges.columns.offset(col as isize), wait_above),
                            lowest(edges.left.as_ptr().add(first), wait_left),
                        );
                        let mut entry = (_mm_cvtsi128_si32(_mm_minpos_epu16(around)) as u16).min(other);
                        if have_top && have_left && rule & corner_rule != 0 {
                            entry = entry.min(*edges.corner.as_ptr().add(first));
                        }
                        entry = entry.wrapping_sub(1).max(max_entry);
                        edges.commit(col, row, w, h, entry);
                        highest = highest.min(entry);
                        let iter = wave_iteration(entry);
                        // The one entry of the grid that gen_pred_blocks.hlsl reads.
                        *grid.offset(col_off as isize + row_off as isize * stride) = iter;
                        // The first block of an iteration the tile has not had: its lists start empty.
                        if iter > iter_set {
                            clear_iteration_lists(map, tile, iter);
                            iter_set = tile.gen_intra_iter_set;
                        }
                        let list = map.offset((iter * IntraTypeCount + type_base) as isize);
                        *index_arr.offset(index_ptr as isize) =
                            ((take(list, take_by) << 2) | c_int::from(top_right) | (c_int::from(bottom_left) << 1))
                                as u32;
                        index_ptr += 1;
                        col_off += w;
                    }
                    row_off += h;
                }
            }
        }
        tile.gen_index_ptr = index_ptr;
        let iter_high = if CHROMA { &mut tile.gen_intra_iter_uv } else { &mut tile.gen_intra_iter_y };
        *iter_high = (*iter_high).max(wave_iteration(highest));
        highest
    }
}

/// The loops of [`av1_mi_push_block`]: [`wavefront_iteration_edges`] on [`LegacyWavePlane`]. [`wavefront_iteration`] with the
/// iterations of the neighbours at the edges of the tile instead of in
/// the wavefront grid: the transform block of `plane` at `col`, `row` of the plane takes its iteration
/// from the units the grid version reads (the row above from the unit above and to the left, if
/// `above_left`, to `above_available` units; `left_available` units of the column to the left; `other`),
/// and is entered at the edges with it.
///
/// # Safety
/// `edges` are the edges of the block's tile in the plane, with every block the tile has decoded; the
/// units over the block's width in the row above are decoded if `above_available` is not 0, the ones over
/// its height in the column to its left if `left_available` is not 0, and the corner if `above_left`.
#[expect(clippy::too_many_arguments, reason = "the arguments of wavefront_iteration, and where the block is")]
#[inline(always)]
unsafe fn wavefront_iteration_edges_legacy(
    plane: &IntraPlane,
    edges: &mut LegacyWavePlane,
    col: c_int,
    row: c_int,
    above_left: c_int,
    above_available: c_int,
    left_available: c_int,
    other: c_int,
    last_iter: c_int,
    max_iter: c_int,
) -> c_int {
    let (w, h) = (1 << plane.txw, 1 << plane.txh);
    // SAFETY: the caller's contract: the columns read are columns of the tile.
    unsafe {
        let above = edges.above.offset(col as isize);
        let mut iter = other;
        // (The grid version reads the row above from the corner to the last unit that counts: for a
        // chroma block outside the frame, whose count is below 0, not even the corner.)
        if above_left != 0 && above_available >= 0 {
            iter = iter.max(edges.rows[row as usize & WAVE_ROW_MASK][CORNER]);
        }
        // Over the width of the block the row above is decoded; further to the right a unit counts if it
        // is the decoded one of its column.
        for it in 0..above_available.min(w) {
            iter = iter.max(*above.offset(it as isize));
        }
        if above_available > w {
            let above_end = edges.above_end.offset(col as isize);
            let here = edges.stamp | i64::from(row);
            for it in w..above_available {
                if *above_end.offset(it as isize) == here {
                    iter = iter.max(*above.offset(it as isize));
                }
            }
        }
        // The same for the column to the left, over the height of the block and further down. (The
        // counts are below 0 for a chroma block outside the frame: nothing is read then.)
        for it in 0..left_available.min(h) {
            iter = iter.max(edges.rows[(row + it) as usize & WAVE_ROW_MASK][LEFT]);
        }
        if left_available > h {
            let here = edges.stamp | i64::from(col);
            for it in h..left_available {
                if edges.left_end[(row + it) as usize & WAVE_ROW_MASK] == here {
                    iter = iter.max(edges.rows[(row + it) as usize & WAVE_ROW_MASK][LEFT]);
                }
            }
        }
        iter = iter.max(NO_ITERATION) + 1;
        if plane.is_intrabc {
            iter = last_iter + 1;
        }
        iter = iter.min(max_iter);
        edges.commit(col, row, w, h, iter);
        iter
    }
}
