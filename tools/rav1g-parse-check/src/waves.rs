// SPDX-License-Identifier: BSD-2-Clause

//! The wavefront of intra prediction against the specification (AV1 v1.0.0 with Errata 1).
//!
//! The host gives every intra transform block the step of the wavefront it is predicted in, its number in the
//! list of that step, and two bits for the samples it may read (`av1_mi_push_block`). `compare` says that two
//! parses have the same steps. This says that the steps are right: it goes through the blocks of every tile
//! in the order they were decoded and works out from the specification, with nothing of the host but the lists,
//! what each block reads:
//!
//! - whether the samples above and to the right, and to the left and below, are decoded: `BlockDecoded`
//!   (5.11.3, 5.11.35);
//! - the samples its mode and angle use (7.11.2), the luma under a block predicted from luma (7.11.5), the
//!   block a block of intra block copy copies (7.11.3.4).
//!
//! A transform block then has to be in a later step than every other one it reads, and at most one step
//! behind the last of the neighbours it has. Its bits have to be the flags, its number the next one of
//! its list, and the lists of the tile have to be as long as they were counted.

use std::ffi::c_int;

use crate::compare::Report;
use crate::host::blocks::{BLOCK_MAP_WARP, is_interintra_pred};
use crate::host::tables::{MI_SIZE_HIGH_LOG2, MI_SIZE_WIDE_LOG2, TX_SIZE_HIGH_LOG2, TX_SIZE_WIDE_LOG2};
use crate::host::types::{IntraBlockOffset, IntraFilterList, IntraKinds, IntraSizeLists, IntraTypeCount};
use crate::plain::{Arena, TileBounds};
use crate::sys::{MB_MODE_INFO, av1_tile_data};

// The intra modes (6.10.8).
const DC_PRED: u8 = 0;
const V_PRED: u8 = 1;
const D67_PRED: u8 = 8;
const SMOOTH_PRED: u8 = 9;
const SMOOTH_V_PRED: u8 = 10;
const SMOOTH_H_PRED: u8 = 11;
const UV_CFL_PRED: u8 = 13;
/// `Mode_To_Angle`, from `V_PRED` on.
const MODE_TO_ANGLE: [c_int; 8] = [90, 180, 45, 135, 113, 157, 203, 67];
/// The step of a unit that is none of the wavefront.
const NO_STEP: c_int = -1;

/// `pAngle` of a directional mode (7.11.2.4).
fn angle(mode: u8, delta: i8) -> c_int {
    MODE_TO_ANGLE[usize::from(mode - V_PRED)] + 3 * c_int::from(delta)
}

/// A transform block of the wavefront, in units of 4x4 samples of its plane (0: luma, 1: both chroma planes).
#[derive(Clone, Copy, Debug)]
struct Txb {
    plane: usize,
    col: c_int,
    row: c_int,
    w: c_int,
    h: c_int,
    have_left: bool,
    have_above: bool,
}

/// How a transform block is predicted.
#[derive(Clone, Copy, Debug)]
enum Prediction {
    /// Mode, angle delta, filter intra.
    Intra(u8, i8, bool),
    /// Row and column of the motion vector, in eighths of a sample of luma.
    Copy(c_int, c_int),
}

struct Plane {
    cols: c_int,
    rows: c_int,
    steps: Vec<c_int>,
    /// `BlockDecoded` of the superblock, by row and column, both from -1 on.
    decoded: [[bool; 34]; 34],
    /// The highest step so far.
    highest: c_int,
}

impl Plane {
    fn step(&self, col: c_int, row: c_int) -> c_int {
        assert!((0..self.cols).contains(&col) && (0..self.rows).contains(&row), "a unit of the frame");
        self.steps[(row * self.cols + col) as usize]
    }

    fn enter(&mut self, t: &Txb, step: c_int) {
        for row in t.row..(t.row + t.h).min(self.rows) {
            for col in t.col..(t.col + t.w).min(self.cols) {
                self.steps[(row * self.cols + col) as usize] = step;
            }
        }
        self.highest = self.highest.max(step);
    }
}

/// A tile on its way through its blocks.
struct Tile<'a> {
    number: u64,
    index: usize,
    bounds: TileBounds,
    lossless: [bool; 8],
    /// Units of luma in a superblock.
    sb_units: c_int,
    planes: [Plane; 2],
    /// The tile's index list, and the next word of it.
    list: &'a [u32],
    at: usize,
    /// How often every list was counted into, by its place in the block map.
    counts: Vec<c_int>,
    checked: u64,
}

impl Tile<'_> {
    /// `clear_block_decoded_flags` for the superblock at `row`, `col`.
    fn start_superblock(&mut self, row: c_int, col: c_int) {
        for (sub, plane) in self.planes.iter_mut().enumerate() {
            let (sb_width, sb_height) = ((self.bounds.col_end - col) >> sub, (self.bounds.row_end - row) >> sub);
            let size = self.sb_units >> sub;
            for y in -1..=size {
                for x in -1..=size {
                    plane.decoded[(y + 1) as usize][(x + 1) as usize] =
                        (y < 0 && x < sb_width) || (x < 0 && y < sb_height);
                }
            }
            plane.decoded[(size + 1) as usize][0] = false;
        }
    }

    fn decoded(&self, t: &Txb, rows: c_int, cols: c_int) -> bool {
        let mask = (self.sb_units >> t.plane) - 1;
        self.planes[t.plane].decoded[((t.row & mask) + rows + 1) as usize][((t.col & mask) + cols + 1) as usize]
    }

    /// The units of a block are decoded (the end of `transform_block`).
    fn mark(&mut self, t: &Txb) {
        let mask = (self.sb_units >> t.plane) - 1;
        for y in 0..t.h {
            for x in 0..t.w {
                self.planes[t.plane].decoded[((t.row & mask) + y + 1) as usize][((t.col & mask) + x + 1) as usize] =
                    true;
            }
        }
    }

    /// The last step of the units a transform block reads for its prediction, and of all the neighbours it has.
    fn read(&self, t: &Txb, prediction: Prediction, right: bool, below: bool) -> (c_int, c_int) {
        let plane = &self.planes[t.plane];
        let (mode, delta, filter_intra) = match prediction {
            Prediction::Intra(mode, delta, filter_intra) => (mode, delta, filter_intra),
            Prediction::Copy(mv_row, mv_col) => {
                // The block it copies: for chroma with one sample more behind a motion vector between two.
                let shift = 3 + t.plane as c_int;
                let units = |at: c_int, size: c_int, mv: c_int, end: c_int| {
                    let first = 4 * at + (mv >> shift);
                    let last = first + 4 * size - 1 + c_int::from(mv & ((1 << shift) - 1) != 0);
                    (first >> 2).max(0)..((last >> 2) + 1).min(end)
                };
                let mut last = NO_STEP;
                for row in units(t.row, t.h, mv_row, plane.rows) {
                    for col in units(t.col, t.w, mv_col, plane.cols) {
                        last = last.max(plane.step(col, row));
                    }
                }
                return (last, plane.highest);
            }
        };
        let (w, h) = (t.w, t.h);
        // AboveRow[ i ], LeftCol[ i ] and AboveRow[ -1 ] in units (7.11.2).
        let above = |unit: c_int| match (t.have_above, t.have_left) {
            (true, _) => {
                let limit = (plane.cols - 1).min(t.col + if right { 2 * w } else { w } - 1);
                plane.step(limit.min(t.col + unit), t.row - 1)
            }
            (false, true) => plane.step(t.col - 1, t.row),
            (false, false) => NO_STEP,
        };
        let left = |unit: c_int| match (t.have_left, t.have_above) {
            (true, _) => {
                let limit = (plane.rows - 1).min(t.row + if below { 2 * h } else { h } - 1);
                plane.step(t.col - 1, limit.min(t.row + unit))
            }
            (false, true) => plane.step(t.col, t.row - 1),
            (false, false) => NO_STEP,
        };
        let corner = match (t.have_above, t.have_left) {
            (true, true) => plane.step(t.col - 1, t.row - 1),
            (true, false) => plane.step(t.col, t.row - 1),
            (false, true) => plane.step(t.col - 1, t.row),
            (false, false) => NO_STEP,
        };
        let last = |above_units: std::ops::Range<c_int>, left_units: std::ops::Range<c_int>, corner: c_int| {
            above_units.map(above).chain(left_units.map(left)).fold(corner, c_int::max)
        };
        let neighbours = last(0..2 * w, 0..2 * h, corner);
        let used = match mode {
            // The angles read one edge or both. The filter of the edge takes the corner in (7.11.2.12).
            V_PRED..=D67_PRED => match angle(mode, delta) {
                90 => last(0..w, 0..0, NO_STEP),
                180 => last(0..0, 0..h, NO_STEP),
                angle if angle < 90 => last(0..w + h, 0..0, corner),
                angle if angle < 180 => last(0..w, 0..h, corner),
                _ => last(0..0, 0..w + h, corner),
            },
            SMOOTH_V_PRED => last(0..w, h - 1..h, NO_STEP),
            SMOOTH_H_PRED => last(w - 1..w, 0..h, NO_STEP),
            SMOOTH_PRED => last(0..w, 0..h, NO_STEP),
            DC_PRED | UV_CFL_PRED if !filter_intra => last(0..w, 0..h, NO_STEP),
            _ => last(0..w, 0..h, corner),
        };
        (used, neighbours)
    }

    /// The next entry of the index list is that of the transform block `t`, whose luma under it (for a block
    /// predicted from luma) has `luma_under` as its last step.
    fn transform_block(&mut self, report: &mut Report, t: &Txb, prediction: Prediction, luma_under: c_int) {
        let Some(&[number, list]) = self.list.get(self.at..).and_then(|rest| rest.first_chunk::<2>()) else {
            report.difference("wavefront list", || format!("{}: no entry for {t:?}", self.name()));
            return;
        };
        self.at += 2;
        let (above_right, below_left) = (number & 1 != 0, number & 2 != 0);
        let (number, list) = ((number >> 2) as c_int, list as c_int);
        let step = (list - IntraBlockOffset).div_euclid(IntraTypeCount);

        // Its place in the lists of the blocks: chroma has two blocks an entry, U and V.
        let filter_intra = matches!(prediction, Prediction::Intra(_, _, true));
        let size = (t.w.ilog2() + t.h.ilog2()) as c_int;
        let kind = match prediction {
            // The angles; V and H without a delta are copies, as the intra block copy is.
            Prediction::Intra(V_PRED..=D67_PRED, delta, false) if delta != 0 => 5,
            Prediction::Intra(1 | 2, _, false) => 0,
            Prediction::Intra(V_PRED..=D67_PRED, _, false) => 5,
            Prediction::Intra(SMOOTH_PRED..=11, _, false) => 3,
            Prediction::Intra(12, _, false) => 4,
            Prediction::Intra(UV_CFL_PRED, _, false) => 2,
            Prediction::Intra(..) => 1,
            _ => 0,
        };
        let place = if filter_intra { IntraFilterList } else { IntraSizeLists + (8 - size) * IntraKinds + kind };
        if step < 0 || list != IntraBlockOffset + step * IntraTypeCount + place || list > 1 << 26 {
            report.difference("wavefront step", || format!("{}: step {step} of {t:?}", self.name()));
            return;
        }
        if self.counts.len() <= list as usize {
            self.counts.resize(list as usize + 1, 0);
        }
        let count = &mut self.counts[list as usize];
        let expected = *count;
        *count += 1 + t.plane as c_int;
        if number != expected {
            report.difference("wavefront number", || {
                format!("{}: {t:?} in step {step} has the number {number}, not {expected}", self.name())
            });
        }

        // A block that starts outside the frame has a place in the lists (of chroma), and is not predicted by the
        // specification.
        let plane = &self.planes[t.plane];
        if t.col >= plane.cols || t.row >= plane.rows {
            return;
        }
        self.checked += 1;
        let right = t.have_above && self.decoded(t, -1, t.w);
        let below = t.have_left && self.decoded(t, t.h, -1);
        // The two bits count for the angles that read those samples, as far as the frame has them (aboveLimit,
        // leftLimit).
        let angle = match prediction {
            Prediction::Intra(mode @ V_PRED..=D67_PRED, delta, _) => angle(mode, delta),
            _ => 90,
        };
        if (angle < 90 && t.col + t.w < plane.cols && above_right != right)
            || (angle > 180 && t.row + t.h < plane.rows && below_left != below)
        {
            report.difference("wavefront corners", || {
                format!(
                    "{}: {t:?} {prediction:?} has above right {above_right} and below left {below_left}, decoded are \
                     {right} and {below}",
                    self.name()
                )
            });
        }
        let (used, neighbours) = self.read(t, prediction, right, below);
        let (used, neighbours) = (used.max(luma_under), neighbours.max(luma_under));
        if step <= used {
            report.difference("wavefront order", || {
                format!("{}: {t:?} {prediction:?} is in step {step} and reads step {used}", self.name())
            });
        } else if step > neighbours + 1 {
            report.difference("wavefront delay", || {
                format!(
                    "{}: {t:?} {prediction:?} is in step {step}, the last step around it is {neighbours}",
                    self.name()
                )
            });
        }
        self.planes[t.plane].enter(t, step);
    }

    fn name(&self) -> String {
        format!("frame {} tile {}", self.number, self.index)
    }

    /// The transform blocks of an intra block, or the intra part of an inter-intra block, in the order of `residual`
    /// (5.11.34), luma first; other blocks are only marked as decoded.
    fn block(&mut self, report: &mut Report, mi: &MB_MODE_INFO) {
        let (mi_row, mi_col) = (c_int::from(mi.mi_row), c_int::from(mi.mi_col));
        let (bw_log, bh_log): (c_int, c_int) =
            (MI_SIZE_WIDE_LOG2[mi.sb_type as usize].into(), MI_SIZE_HIGH_LOG2[mi.sb_type as usize].into());
        let (bw, bh): (c_int, c_int) = (1 << bw_log, 1 << bh_log);
        let has_chroma = (mi_row & 1 != 0 || bh & 1 == 0) && (mi_col & 1 != 0 || bw & 1 == 0);
        let copy = mi.use_intrabc != 0;
        let inter = mi.ref_frame[0] > 0;
        let inter_intra = is_interintra_pred(mi.sb_type, mi.mode, mi.ref_frame);
        self.at = mi.index_base as usize;
        if inter_intra {
            // The words of its inter prediction are in front.
            self.at += 1 + usize::from(has_chroma);
        }
        // The largest unit and the last column and row of the luma of the block (MaxLumaW, MaxLumaH).
        let (mut max_luma_col, mut max_luma_row) = (0, 0);
        for plane in 0..1 + usize::from(has_chroma) {
            let (col, row) = (mi_col >> plane, mi_row >> plane);
            let (w_log, h_log): (c_int, c_int) = ((bw_log - plane as c_int).max(0), (bh_log - plane as c_int).max(0));
            let whole = Txb {
                plane,
                col,
                row,
                w: 1 << w_log,
                h: 1 << h_log,
                have_left: col << plane > self.bounds.col_start,
                have_above: row << plane > self.bounds.row_start,
            };
            if (inter && !inter_intra) || (!inter && mi.palette_size[plane] != 0) {
                self.planes[plane].enter(&whole, NO_STEP);
                self.mark(&whole);
                continue;
            }
            let mode = if plane == 0 { mi.mode } else { mi.uv_mode };
            let (prediction, tx_w_log, tx_h_log) = if inter_intra {
                // compute_prediction: the whole block, with the mode of interintra_mode.
                let mode = [DC_PRED, V_PRED, V_PRED + 1, SMOOTH_PRED][mi.interintra_mode as usize];
                (Prediction::Intra(mode, 0, false), w_log, h_log)
            } else if copy {
                // SAFETY: every value of the union is one of both.
                let mv = unsafe { mi.mv[0].as_mv };
                (Prediction::Copy(mv.row.into(), mv.col.into()), w_log.min(4), h_log.min(4))
            } else {
                // get_tx_size: 4x4 of a lossless segment, else the largest transform chroma has, 32x32.
                let (w, h) = if self.lossless[mi.segment_id as usize] {
                    (0, 0)
                } else if plane == 0 {
                    let tx = mi.tx_size as usize;
                    (c_int::from(TX_SIZE_WIDE_LOG2[tx]) - 2, c_int::from(TX_SIZE_HIGH_LOG2[tx]) - 2)
                } else {
                    (w_log.min(3), h_log.min(3))
                };
                let filter_intra = plane == 0 && mi.flags & MB_MODE_INFO::USE_FILTER_INTRA != 0;
                (Prediction::Intra(mode, mi.angle_delta[plane], filter_intra), w, h)
            };
            // A block of 128 samples goes through its parts of 64x64 one by one, but for a copied one.
            let part = if copy { 32 } else { 16 >> plane };
            let (tx_w, tx_h) = (1 << tx_w_log, 1 << tx_h_log);
            for part_y in (0..whole.h).step_by(part) {
                for part_x in (0..whole.w).step_by(part) {
                    for y in (part_y..(part_y + part as c_int).min(whole.h)).step_by(tx_h) {
                        for x in (part_x..(part_x + part as c_int).min(whole.w)).step_by(tx_w) {
                            let t = Txb {
                                plane,
                                col: col + x,
                                row: row + y,
                                w: tx_w as c_int,
                                h: tx_h as c_int,
                                have_left: x > 0 || whole.have_left,
                                have_above: y > 0 || whole.have_above,
                            };
                            let inside = t.col < self.planes[plane].cols && t.row < self.planes[plane].rows;
                            if plane == 0 && !inside {
                                continue;
                            }
                            let mut luma_under = NO_STEP;
                            if plane == 1 && !inter && !copy && mode == UV_CFL_PRED && inside {
                                for luma_row in 2 * t.row..(2 * (t.row + t.h)).min(max_luma_row) {
                                    for luma_col in 2 * t.col..(2 * (t.col + t.w)).min(max_luma_col) {
                                        luma_under = luma_under.max(self.planes[0].step(luma_col, luma_row));
                                    }
                                }
                            }
                            self.transform_block(report, &t, prediction, luma_under);
                            if inside && !inter {
                                self.mark(&t);
                            }
                            if plane == 0 {
                                max_luma_col = (t.col + t.w).min(self.planes[0].cols);
                                max_luma_row = (t.row + t.h).min(self.planes[0].rows);
                            }
                        }
                    }
                }
            }
            if inter {
                self.mark(&whole);
            }
        }
        // The words of its palettes are behind.
        if !inter {
            self.at += usize::from(mi.palette_size[0] != 0) + usize::from(has_chroma && mi.palette_size[1] != 0);
        }
    }
}

/// Holds the intra lists of a parsed frame against the specification.
pub fn frame(report: &mut Report, number: u64, arena: &Arena) {
    let size = &arena.size;
    for index in 0..arena.tiles.len() {
        // SAFETY: a tile of a parsed frame: its data, the records of its part of the pool, its index list and
        // its block map, which nothing writes any more.
        let (data, records, list, map, bounds) = unsafe {
            let data: &av1_tile_data = &*arena.tiles.ptr().add(index);
            let records =
                std::slice::from_raw_parts(arena.mi_pool.ptr().add(data.mi_offset as usize), data.mi_count as usize);
            let list = &arena.gen_indexes.values()[data.gen_index_base as usize..][..data.gen_index_ptr as usize];
            let map = &arena.block_map(index)[BLOCK_MAP_WARP as usize..];
            (data, records, list, map, arena.bounds.values()[index])
        };
        let plane = |sub: c_int| Plane {
            cols: size.mi_cols >> sub,
            rows: size.mi_rows >> sub,
            steps: vec![NO_STEP; ((size.mi_cols >> sub) * (size.mi_rows >> sub)) as usize],
            decoded: [[false; 34]; 34],
            highest: NO_STEP,
        };
        let mut tile = Tile {
            number,
            index,
            bounds,
            lossless: arena.lossless,
            sb_units: if arena.sb128 { 32 } else { 16 },
            planes: [plane(0), plane(1)],
            list,
            at: 0,
            counts: Vec::new(),
            checked: 0,
        };
        let mut superblock = (-1, -1);
        for (at, mi) in records.iter().enumerate() {
            let mask = !(tile.sb_units - 1);
            let start = (c_int::from(mi.mi_row) & mask, c_int::from(mi.mi_col) & mask);
            if start != superblock {
                superblock = start;
                tile.start_superblock(start.0, start.1);
            }
            tile.block(report, mi);
            let end = records.get(at + 1).map_or(data.gen_index_ptr, |next| next.index_base) as usize;
            let intra = mi.ref_frame[0] <= 0 || is_interintra_pred(mi.sb_type, mi.mode, mi.ref_frame);
            if intra && tile.at != end {
                report.difference("wavefront list", || {
                    format!(
                        "{}: the words of the block at row {} col {} end at {}, not at {end}",
                        tile.name(),
                        mi.mi_row,
                        mi.mi_col,
                        tile.at
                    )
                });
            }
        }
        let highest = [tile.planes[0].highest, tile.planes[1].highest];
        // (The chroma blocks outside the frame may be in a later step than all others.)
        if tile.counts.len() > map.len() || highest[0] != data.gen_intra_iter_y || highest[1] > data.gen_intra_iter_uv {
            report.difference("wavefront step", || {
                format!(
                    "{}: steps up to {highest:?}, the tile says {} and {}",
                    tile.name(),
                    data.gen_intra_iter_y,
                    data.gen_intra_iter_uv
                )
            });
            continue;
        }
        tile.counts.resize(map.len(), 0);
        for (list, (count, entry)) in tile.counts.iter().zip(map).enumerate().skip(IntraBlockOffset as usize) {
            if count != entry {
                report.difference("wavefront count", || {
                    format!("{}: list {list} has {entry} blocks, {count} were counted into it", tile.name())
                });
            }
        }
        *report.coverage.entry("intra transform blocks in the order of the specification").or_default() += tile.checked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::blocks::av1_mi_push_block;
    use crate::plain::{Buffer, FrameSize};
    use crate::sys::{AV1_COMMON, BLOCK_64X64, MACROBLOCKD, PARTITION_SPLIT, TileInfo};

    const D45_PRED: u8 = 3;
    const D203_PRED: u8 = 7;
    const PAETH_PRED: u8 = 12;

    /// A tile of 64x64 samples in blocks of 4x4, each of them predicted from the neighbour that comes last: the
    /// longest chain of blocks such a tile can have, 90 of its 256. Every one needs a step of its own.
    #[test]
    fn the_longest_chain_of_a_small_tile_has_a_step_for_every_block() {
        for loops in [false, true] {
            let size = FrameSize { mi_cols: 32, mi_rows: 16, tile_cols: 2, tile_rows: 1, has_chroma: true };
            let mut arena = Arena::new(size);
            arena.set_intra_push_loops(loops);
            let bounds = |index: usize| {
                let col_start = 16 * index as c_int;
                TileBounds { index, row_start: 0, row_end: 16, col_start, col_end: col_start + 16 }
            };
            let (cm, xd) = (Buffer::<AV1_COMMON>::new(1), Buffer::<MACROBLOCKD>::new(1));
            // SAFETY: zeroed C structs; the tiles are those of the frame, and only this thread works on them.
            unsafe {
                let ((data, records, _), _) = (arena.setup_tile(&bounds(0)), arena.setup_tile(&bounds(1)));
                let cm = &mut *cm.ptr();
                (cm.mi_cols, cm.mi_rows) = (size.mi_cols, size.mi_rows);
                (cm.seq_params.sb_size, cm.seq_params.mib_size_log2, cm.seq_params.mib_size) =
                    (BLOCK_64X64 as _, 4, 16);
                let xd = &mut *xd.ptr();
                xd.tile_data = data;
                xd.tile = TileInfo { mi_row_end: 16, mi_col_end: 16, ..xd.tile };
                for plane in &mut xd.plane[1..] {
                    (plane.subsampling_x, plane.subsampling_y) = (1, 1);
                }
                let mut steps = [[NO_STEP; 18]; 18];
                for at in 0..256 {
                    // The order of a square that is split down to 4x4.
                    let bits = |first: usize| (0..4).map(|n| (at >> (2 * n + first) & 1) << n).sum::<usize>();
                    let (row, col) = (bits(1), bits(0));
                    // (`steps` has a border: the units outside the tile, never decoded.)
                    let step = |rows: usize, cols: usize| steps[row + rows][col + cols];
                    let near = step(0, 0).max(step(0, 1)).max(step(1, 0));
                    let (above_right, below_left) = (step(0, 2), step(2, 0));
                    let mode = if above_right > near.max(below_left) {
                        D45_PRED
                    } else if below_left > near {
                        D203_PRED
                    } else {
                        PAETH_PRED
                    };
                    steps[row + 1][col + 1] = near.max(above_right).max(below_left) + 1;

                    let record = records.add(at);
                    (*record).mi_row = row as _;
                    (*record).mi_col = col as _;
                    (*record).mode = mode;
                    (*record).partition = PARTITION_SPLIT as _;
                    (*data).mi_count += 1;
                    xd.mi_record = record;
                    xd.mb_to_right_edge = (size.mi_cols - 1 - col as c_int) * 4 * 8;
                    xd.mb_to_bottom_edge = (size.mi_rows - 1 - row as c_int) * 4 * 8;
                    (xd.up_available, xd.left_available) = (c_int::from(row > 0), c_int::from(col > 0));
                    (xd.chroma_up_available, xd.chroma_left_available) = (c_int::from(row > 1), c_int::from(col > 1));
                    av1_mi_push_block(std::ptr::null_mut(), cm, xd);
                }
                let last = steps.iter().flatten().max().copied().unwrap();
                assert_eq!(last, 89, "the longest chain");
                assert_eq!((*data).gen_intra_iter_y, last, "loops: {loops}");
            }
            let mut report = Report::new(4);
            frame(&mut report, 0, &arena);
            assert!(report.equal(), "loops: {loops}: {:?} {:#?}", report.differences, report.details);
        }
    }
}
