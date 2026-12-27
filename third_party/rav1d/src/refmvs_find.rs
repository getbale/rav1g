//! The motion vector candidates of a block: [`Find`] (AV1 7.10.2, motion vector prediction processes).
//!
//! rav1g: in place of upstream's `rav1d_refmvs_find` in `refmvs.rs`, with the same candidates, weights and contexts. What a
//! search does depends on the blocks around: how large they are, whether they have the reference, whether two of them have
//! the same vector. Hardly any of that can be predicted, and upstream's search, a function for each of the steps with a
//! branch for each of the questions, had some ten wrong predictions a block. Here
//!
//! - the blocks that are visited still depend on their sizes, but what a visited block contributes does not take a branch:
//!   one without the reference goes the same way as the others and changes nothing ([`Candidates::add`]);
//! - the candidates are the lanes of three registers with AVX2 ([`avx2::Lanes`]), where a vector is compared with all of them
//!   at once, and sorting, clamping and the weight of the nearest ones are a few instructions for all of them;
//! - the rows above and the columns to the left go through one loop, with one scan of a row and one of a column.

#[cfg(all(test, feature = "asm", target_arch = "x86_64"))]
mod tests;

use std::cmp;

use crate::align::AlignedVec64;
use crate::cpu::CpuFlags;
use crate::disjoint_mut::DisjointMut;
use crate::env::{fix_mv_precision, get_gmv_2d};
use crate::include::dav1d::headers::{Rav1dFrameHeader, Rav1dWarpedMotionType};
use crate::intra_edge::EdgeFlags;
use crate::levels::{BlockSize, Mv};
use crate::refmvs::{
    mv_projection, RefMvsBlock, RefMvsFrame, RefMvsRefPair, RefMvsTemporalBlock, RefmvsTile,
};

/// The candidates of a block by falling weight, at most 8, and the contexts that go with them.
#[derive(Clone, Copy)]
#[repr(C, align(32))]
pub struct MvStack {
    /// The first vectors and the second ones, which are zero for a single reference.
    pub mv: [[Mv; 8]; 2],
    pub weight: [i32; 8],
    pub len: usize,
    /// For one reference the contexts of `new_mv` (3 bits), `zero_mv` (1) and `ref_mv` (from bit 4 on), for two the one of
    /// `compound_mode`.
    pub ctx: i32,
}

/// The weight the candidates of the nearest blocks have more than others (`REF_CAT_LEVEL`).
const NEAREST: i32 = 640;

/// The candidates while they are looked for.
trait Candidates: Sized {
    fn new() -> Self;

    fn len(&self) -> usize;

    /// With `found`, the candidate with these vectors gets the weight. If there is none it is a new one, as long as there are
    /// less than 8.
    fn add(&mut self, found: bool, mv: [Mv; 2], weight: i32);

    /// A candidate with this vector for the single reference, or with the opposite one, if there is none: with the weight 2.
    fn add_new(&mut self, mv: Mv, opposite: bool);

    /// All there are up to now are of the nearest blocks.
    fn raise(&mut self);

    /// By falling weight; those of the same weight stay in the order they were found in (AV1 7.10.2.11).
    fn sort(&mut self);

    /// Limits `y` and `x` of the vectors.
    fn clamp(&mut self, low: Mv, high: Mv);

    /// The vectors and the weights.
    fn store(self) -> ([[Mv; 8]; 2], [i32; 8]);
}

/// The candidates in arrays.
struct Arrays {
    mv: [[Mv; 8]; 2],
    weight: [i32; 8],
    len: usize,
}

impl Arrays {
    fn position(&self, mv: [Mv; 2]) -> Option<usize> {
        (0..self.len).find(|&n| self.mv[0][n] == mv[0] && self.mv[1][n] == mv[1])
    }

    fn push(&mut self, mv: [Mv; 2], weight: i32) {
        if self.len < 8 {
            self.mv[0][self.len] = mv[0];
            self.mv[1][self.len] = mv[1];
            self.weight[self.len] = weight;
            self.len += 1;
        }
    }
}

impl Candidates for Arrays {
    fn new() -> Self {
        Self {
            mv: [[Mv::ZERO; 8]; 2],
            weight: [0; 8],
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn add(&mut self, found: bool, mv: [Mv; 2], weight: i32) {
        if !found {
            return;
        }
        match self.position(mv) {
            Some(n) => self.weight[n] += weight,
            None => self.push(mv, weight),
        }
    }

    fn add_new(&mut self, mv: Mv, opposite: bool) {
        let mv = [if opposite { -mv } else { mv }, Mv::ZERO];
        if self.position(mv).is_none() {
            self.push(mv, 2);
        }
    }

    fn raise(&mut self) {
        for weight in &mut self.weight[..self.len] {
            *weight += NEAREST;
        }
    }

    fn sort(&mut self) {
        for i in 1..self.len {
            let mut n = i;
            while n > 0 && self.weight[n] > self.weight[n - 1] {
                self.mv[0].swap(n, n - 1);
                self.mv[1].swap(n, n - 1);
                self.weight.swap(n, n - 1);
                n -= 1;
            }
        }
    }

    fn clamp(&mut self, low: Mv, high: Mv) {
        for mv in self.mv.iter_mut().flat_map(|mv| &mut mv[..self.len]) {
            *mv = clamp_mv(*mv, low, high);
        }
    }

    fn store(self) -> ([[Mv; 8]; 2], [i32; 8]) {
        (self.mv, self.weight)
    }
}

#[inline(always)]
fn clamp_mv(mv: Mv, low: Mv, high: Mv) -> Mv {
    Mv {
        y: cmp::min(cmp::max(mv.y, low.y), high.y),
        x: cmp::min(cmp::max(mv.x, low.x), high.x),
    }
}

/// The sides of a block that are scanned: where [`BlockSize::dimensions`] has a block's size along the side.
const TOP: usize = 0;
const LEFT: usize = 1;

/// What the blocks around are compared with, and the candidates found so far.
struct Search<S, const COMPOUND: bool> {
    found: S,
    r#ref: RefMvsRefPair,
    /// The global motion vectors a block with `GLOBALMV` stands for, invalid without global motion beyond a translation.
    gmv: [Mv; 2],
    /// There is such a vector, or the search is one for intra block copy.
    special: bool,
}

/// The matches of a scan: whether there is one, and in the lowest bit whether one of them has a new vector.
#[derive(Clone, Copy, Default)]
struct Matches {
    any: bool,
    newmv: u8,
}

impl<S: Candidates, const COMPOUND: bool> Search<S, COMPOUND> {
    /// A block beside the current one: a candidate if it has the reference, or the pair of them (AV1 7.10.2.7).
    #[inline(always)]
    fn block(&mut self, block: &RefMvsBlock, weight: i32, matches: &mut Matches) {
        let (mut found, mut mv) = if COMPOUND {
            (block.r#ref == self.r#ref, block.mv.mv)
        } else {
            let first = block.r#ref.r#ref[0] == self.r#ref.r#ref[0];
            let second = block.r#ref.r#ref[1] == self.r#ref.r#ref[0];
            (first | second, [block.mv.mv[usize::from(!first)], Mv::ZERO])
        };
        if self.special {
            if block.mf & 1 != 0 {
                for (mv, gmv) in mv.iter_mut().zip(self.gmv) {
                    if !gmv.is_invalid() {
                        *mv = gmv;
                    }
                }
            }
            // Among the blocks with reference 0, which intra block copy has, those that are intra blocks have no vector.
            found &= !mv[0].is_invalid();
        }
        self.found.add(found, mv, weight);
        matches.any |= found;
        matches.newmv |= block.mf >> 1 & u8::from(found);
    }

    /// Scans a row above the block or a column to the left of it (AV1 7.10.2.2, 7.10.2.3) and returns how many rows or
    /// columns that covers. `at`: the index of the block at a position along the side; `size`: the block's size there;
    /// `end`: where the scan ends; `step`: the shortest step; `depth`: how many rows or columns there are from this one on.
    #[inline(always)]
    fn scan<const SIDE: usize>(
        &mut self,
        blocks: &DisjointMut<AlignedVec64<RefMvsBlock>>,
        at: impl Fn(usize) -> usize,
        size: i32,
        end: i32,
        step: i32,
        depth: i32,
        matches: &mut Matches,
    ) -> i32 {
        let mut block = blocks.index(at(0));
        let mut dim = block.bs.dimensions();
        // A block along the whole side counts for as many rows or columns as it has in the scan.
        let whole = size > 1 && size <= i32::from(dim[SIDE]);
        let across = cmp::max(2, cmp::min(2 * depth, i32::from(dim[1 - SIDE])));
        let weight = if whole { across } else { 2 };
        let mut pos = 0;
        loop {
            let len = cmp::max(step, cmp::min(size, i32::from(dim[SIDE])));
            self.block(&block, len * weight, matches);
            pos += len;
            if pos >= end {
                return weight >> 1;
            }
            block = blocks.index(at(pos as usize));
            dim = block.bs.dimensions();
        }
    }

    /// A record of the projected motion field (AV1 7.10.2.6). Returns the first vector.
    #[inline(always)]
    fn temporal_record(
        &mut self,
        rf: &RefMvsFrame,
        frame_hdr: &Rav1dFrameHeader,
        record: RefMvsTemporalBlock,
        weight: i32,
    ) -> Option<Mv> {
        let record_mv = record.mv.into_aligned();
        if record_mv.is_invalid() {
            return None;
        }
        let project = |n: usize| {
            let distance = i32::from(rf.pocdiff[self.r#ref.r#ref[n] as usize - 1]);
            let mut mv = mv_projection(record_mv, distance, i32::from(record.r#ref));
            fix_mv_precision(frame_hdr, &mut mv);
            mv
        };
        let mv = [project(0), if COMPOUND { project(1) } else { Mv::ZERO }];
        self.found.add(true, mv, weight);
        Some(mv[0])
    }

    /// The candidates of the projected motion field (AV1 7.10.2.5). Returns whether the first one is far from the global
    /// motion vector `gmv`, the context of `zero_mv`.
    ///
    /// dav1d 028ea64c: `save_tmvs` writes one record per 8x8 cell of a coded block, so the scan walks runs of identical
    /// records. `temporal_record` is a function of the record and of values that are the same for the whole scan; on a
    /// repeat its only effect is a weight of 2 more on the candidate the first call of the run gave its weight to: a repeat
    /// finds that one again (a repeat adds none, so the candidates do not shift), and full lanes are left alone n times as
    /// once. A run of n identical records is exactly one call with a weight of 2n. Two records with an invalid vector are
    /// the same run whatever their reference is: `temporal_record` returns before it reads it (`load_tmvs` marks a cell it
    /// projects nothing into by its vector alone, and leaves the reference as it was), so the test looks at the reference
    /// only for a valid vector. The context is a matter of the record at (0, 0) only, and the first run begins there. The
    /// weights are only summed and the order of the distinct records is kept, so the candidates, their number and every
    /// context are the same.
    #[inline(always)]
    fn temporal(
        &mut self,
        rt: &RefmvsTile,
        rf: &RefMvsFrame,
        frame_hdr: &Rav1dFrameHeader,
        [by4, bx4]: [i32; 2],
        [bh4, bw4]: [i32; 2],
        [h4, w4]: [i32; 2],
        gmv: Mv,
    ) -> bool {
        let stride = rf.rp_stride as usize;
        let by8 = by4 >> 1;
        let bx8 = bx4 >> 1;
        let first = rt.rp_proj + (by8 as usize & 15) * stride + bx8 as usize;
        let step_h = if bw4 >= 16 { 2 } else { 1 };
        let step_v = if bh4 >= 16 { 2 } else { 1 };
        let w8 = cmp::min(w4 + 1 >> 1, 8) as usize;
        let h8 = cmp::min(h4 + 1 >> 1, 8) as usize;

        // Without a vector at (0, 0) the context is 1.
        let mut far = true;
        let mut run = *rf.rp_proj.index(first);
        let mut run_len = 0;
        let mut first_run = true;
        // The records around the block (AV1 7.10.2.5: `tplSamplePos`), each a run of its own.
        let mut around = [None; 3];
        if cmp::min(bw4, bh4) >= 2 && cmp::max(bw4, bh4) < 16 {
            let bh8 = bh4 >> 1;
            let bw8 = bw4 >> 1;
            let below = first + bh8 as usize * stride;
            let has_bottom = by8 + bh8 < cmp::min(rt.tile_row.end >> 1, (by8 & !7) + 8);
            let has_right = bx8 + bw8 < cmp::min(rt.tile_col.end >> 1, (bx8 & !7) + 8);
            if has_bottom && bx8 - 1 >= cmp::max(rt.tile_col.start >> 1, bx8 & !7) {
                around[0] = Some(below - 1);
            }
            if has_bottom && has_right {
                around[1] = Some(below + bw8 as usize);
            }
            if has_right && by8 + bh8 - 1 < cmp::min(rt.tile_row.end >> 1, (by8 & !7) + 8) {
                around[2] = Some(below + bw8 as usize - stride);
            }
        }
        let mut around = around.into_iter().flatten();
        let mut y = 0;
        let mut x = 0;
        let mut row_off = first;
        let row_step = step_v * stride;
        loop {
            // The next record that differs, or the end of the block and the ones around it.
            let mut next = None;
            let run_mv = run.mv.into_aligned();
            while y < h8 {
                let record = *rf.rp_proj.index(row_off + x);
                let mv = record.mv.into_aligned();
                if mv != run_mv || (!mv.is_invalid() && record.r#ref != run.r#ref) {
                    next = Some(record);
                    break;
                }
                run_len += 1;
                x += step_h;
                if x >= w8 {
                    x = 0;
                    y += step_v;
                    row_off += row_step;
                }
            }
            let next = match next {
                Some(record) => Some((record, 0)),
                None => around.next().map(|at| (*rf.rp_proj.index(at), 1)),
            };
            let mv = self.temporal_record(rf, frame_hdr, run, 2 * run_len);
            if let (true, Some(mv)) = (first_run, mv) {
                let y = (i32::from(mv.y) - i32::from(gmv.y)).abs();
                let x = (i32::from(mv.x) - i32::from(gmv.x)).abs();
                far = x | y >= 16;
            }
            first_run = false;
            match next {
                Some((record, len)) => (run, run_len) = (record, len),
                None => return far,
            }
        }
    }
}

/// The global motion vector of a reference that has global motion, and whether it is more than a translation.
#[inline(never)]
fn global_mv(
    frame_hdr: &Rav1dFrameHeader,
    r#ref: i8,
    [by4, bx4]: [i32; 2],
    [bh4, bw4]: [i32; 2],
) -> (Mv, bool) {
    let params = &frame_hdr.gmv[r#ref as usize - 1];
    (
        get_gmv_2d(params, bx4, by4, bw4, bh4, frame_hdr),
        params.r#type > Rav1dWarpedMotionType::Translation,
    )
}

#[inline(always)]
fn search<S: Candidates, const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
) -> MvStack {
    let b_dim = bs.dimensions();
    let bw4 = i32::from(b_dim[0]);
    let bh4 = i32::from(b_dim[1]);
    let w4 = cmp::min(cmp::min(bw4, 16), rt.tile_col.end - bx4);
    let h4 = cmp::min(cmp::min(bh4, 16), rt.tile_row.end - by4);

    let mut search = Search::<S, COMPOUND> {
        found: S::new(),
        r#ref,
        gmv: [Mv::INVALID; 2],
        special: false,
    };
    // dav1d 5f67765: the global motion vector of a reference with the identity is zero, there is nothing to calculate.
    let mut tgmv = [Mv::ZERO; 2];
    for n in 0..1 + usize::from(COMPOUND) {
        let r#ref = r#ref.r#ref[n];
        if r#ref == 0 {
            search.special = true;
        } else if frame_hdr.gmv[r#ref as usize - 1].r#type != Rav1dWarpedMotionType::Identity {
            let beyond_translation;
            (tgmv[n], beyond_translation) = global_mv(frame_hdr, r#ref, [by4, bx4], [bh4, bw4]);
            if beyond_translation {
                search.gmv[n] = tgmv[n];
                search.special = true;
            }
        }
    }

    // The rows above and the columns to the left, at most three of each; from the second one on they are 8x8 units, at odd
    // positions.
    let has_top = by4 > rt.tile_row.start;
    let has_left = bx4 > rt.tile_col.start;
    let max_rows = if has_top {
        cmp::min(by4 - rt.tile_row.start + 1 >> 1, 2 + i32::from(bh4 > 1))
    } else {
        0
    };
    let max_cols = if has_left {
        cmp::min(bx4 - rt.tile_col.start + 1 >> 1, 2 + i32::from(bw4 > 1))
    } else {
        0
    };
    let row = by4 & 31;
    let above = if has_top {
        rt.r[(row + 4) as usize] + bx4 as usize
    } else {
        0
    };
    let mut n_rows = 0;
    let mut n_cols = 0;
    let mut top = Matches::default();
    let mut left = Matches::default();
    let mut nearest_matches = 0;
    let mut have_newmv = 0;
    let mut globalmv_ctx = i32::from(frame_hdr.use_ref_frame_mvs);
    for n in 1..=3 {
        let odd = i32::from(n > 1);
        if n > n_rows && n <= max_rows {
            let first = rt.r[((row - 2 * n + 1 | odd) + 5) as usize] + (bx4 | odd) as usize;
            let step = if bw4 >= 16 { 4 } else { 1 + odd };
            let depth = 1 + max_rows - n;
            n_rows += search.scan::<TOP>(&rf.r, |x| first + x, bw4, w4, step, depth, &mut top);
        }
        if n > n_cols && n <= max_cols {
            let rows = &rt.r[((row | odd) + 5) as usize..];
            let col = (bx4 - 2 * n + 1 | odd) as usize;
            let step = if bh4 >= 16 { 4 } else { 1 + odd };
            let depth = 1 + max_cols - n;
            n_cols +=
                search.scan::<LEFT>(&rf.r, |y| rows[y] + col, bh4, h4, step, depth, &mut left);
        }
        if n > 1 {
            continue;
        }

        // The block above to the right is the last of the nearest ones (AV1 7.10.2.4).
        if has_top
            && edge_flags.contains(EdgeFlags::I444_TOP_HAS_RIGHT)
            && cmp::max(bw4, bh4) <= 16
            && bw4 + bx4 < rt.tile_col.end
        {
            search.block(&rf.r.index(above + bw4 as usize), 4, &mut top);
        }
        nearest_matches = i32::from(top.any) + i32::from(left.any);
        have_newmv = i32::from(top.newmv | left.newmv);
        search.found.raise();

        if rf.use_ref_frame_mvs != 0 {
            let far = search.temporal(rt, rf, frame_hdr, [by4, bx4], [bh4, bw4], [h4, w4], tgmv[0]);
            globalmv_ctx = i32::from(far);
        }

        if has_top && has_left {
            search.block(&rf.r.index(above - 1), 4, &mut top);
        }
    }
    let mut found = search.found;

    // The contexts (AV1 7.10.2.14).
    let matches = i32::from(top.any) + i32::from(left.any);
    let (refmv_ctx, newmv_ctx) = match nearest_matches {
        0 => (cmp::min(2, matches), i32::from(matches > 0)),
        1 => (cmp::min(matches * 3, 4), 3 - have_newmv),
        _ => (5, 5 - have_newmv),
    };
    let ctx = if COMPOUND {
        match refmv_ctx >> 1 {
            0 => cmp::min(newmv_ctx, 1),
            1 => 1 + cmp::min(newmv_ctx, 3),
            _ => cmp::min(cmp::max(3 + newmv_ctx, 4), 7),
        }
    } else {
        refmv_ctx << 4 | globalmv_ctx << 3 | newmv_ctx
    };

    // The vectors reach at most so far beyond the frame (AV1 7.10.2.14).
    let limit = |value: i32| cmp::min(cmp::max(value * 4 * 8, i16::MIN.into()), i16::MAX.into());
    let low = Mv {
        y: limit(-(by4 + bh4 + 4)) as i16,
        x: limit(-(bx4 + bw4 + 4)) as i16,
    };
    let high = Mv {
        y: limit(rf.ih4 - by4 + 4) as i16,
        x: limit(rf.iw4 - bx4 + 4) as i16,
    };

    let len = found.len();
    if len >= 2 {
        found.sort();
        found.clamp(low, high);
        let (mv, weight) = found.store();
        return MvStack {
            mv,
            weight,
            len,
            ctx,
        };
    }

    // Less than two: other references of the nearest blocks (AV1 7.10.2.12).
    let sz4 = cmp::min(w4, h4);
    let rows = &rt.r[(row + 5) as usize..];
    if COMPOUND {
        let (mv, weight) = found.store();
        let mut stack = MvStack {
            mv,
            weight,
            len,
            ctx,
        };
        extend_compound(
            rf,
            &mut stack,
            r#ref,
            has_top.then_some(above),
            has_left.then_some((rows, bx4 as usize - 1)),
            sz4,
            tgmv,
        );
        for mv in stack.mv.iter_mut().flat_map(|mv| &mut mv[..2]) {
            *mv = clamp_mv(*mv, low, high);
        }
        return stack;
    }
    if r#ref.r#ref[0] > 0 {
        let sign = rf.sign_bias[r#ref.r#ref[0] as usize - 1];
        // Every vector of a block, also those with the reference: such a block may have been a candidate with the global
        // motion vector.
        let mut add = |block: &RefMvsBlock| {
            for (r#ref, mv) in block.r#ref.r#ref.into_iter().zip(block.mv.mv) {
                if r#ref <= 0 {
                    break;
                }
                found.add_new(mv, sign != rf.sign_bias[r#ref as usize - 1]);
            }
            found.len() < 2
        };
        let mut more = true;
        if has_top {
            let mut x = 0;
            while x < sz4 && more {
                let block = rf.r.index(above + x as usize);
                more = add(&block);
                x += i32::from(block.bs.dimensions()[0]);
            }
        }
        if has_left {
            let mut y = 0;
            while y < sz4 && more {
                let block = rf.r.index(rows[y as usize] + bx4 as usize - 1);
                more = add(&block);
                y += i32::from(block.bs.dimensions()[1]);
            }
        }
    }
    let len = found.len();
    found.clamp(low, high);
    let (mut mv, weight) = found.store();
    for mv in mv[0].iter_mut().take(2).skip(len) {
        *mv = tgmv[0];
    }
    MvStack {
        mv,
        weight,
        len,
        ctx,
    }
}

fn add_compound_extended_candidate(
    same: &mut [[Mv; 2]; 2],
    diff: &mut [[Mv; 2]; 2],
    same_count: &mut [usize; 2],
    diff_count: &mut [usize; 2],
    cand_b: &RefMvsBlock,
    sign: [u8; 2],
    r#ref: RefMvsRefPair,
    sign_bias: &[u8; 7],
) {
    for n in 0..2 {
        let cand_ref = cand_b.r#ref.r#ref[n];

        if cand_ref <= 0 {
            break;
        }

        let cand_sign = sign_bias[cand_ref as usize - 1];
        let cand_mv = cand_b.mv.mv[n];
        for side in 0..2 {
            if cand_ref == r#ref.r#ref[side] {
                if same_count[side] < 2 {
                    same[side][same_count[side]] = cand_mv;
                    same_count[side] += 1;
                }
            } else if diff_count[side] < 2 {
                diff[side][diff_count[side]] = if sign[side] != cand_sign {
                    -cand_mv
                } else {
                    cand_mv
                };
                diff_count[side] += 1;
            }
        }
    }
}

/// Fills the stack up to two candidates for a pair of references, from the vectors the nearest blocks have for either of
/// the two or for others (AV1 7.10.2.12, 7.10.2.13). `top`: the index of the block above, `left`: the rows of the blocks to
/// the left and their column; `sz4`: how far to look along a side.
#[inline(never)]
fn extend_compound(
    rf: &RefMvsFrame,
    stack: &mut MvStack,
    r#ref: RefMvsRefPair,
    top: Option<usize>,
    left: Option<(&[usize], usize)>,
    sz4: i32,
    tgmv: [Mv; 2],
) {
    let sign = r#ref.r#ref.map(|r#ref| rf.sign_bias[r#ref as usize - 1]);
    let mut same = [[Mv::ZERO; 2]; 2];
    let mut diff = [[Mv::ZERO; 2]; 2];
    let mut same_count = [0; 2];
    let mut diff_count = [0; 2];
    let mut add = |block: &RefMvsBlock| {
        add_compound_extended_candidate(
            &mut same,
            &mut diff,
            &mut same_count,
            &mut diff_count,
            block,
            sign,
            r#ref,
            &rf.sign_bias,
        );
    };
    if let Some(first) = top {
        let mut x = 0;
        while x < sz4 {
            let block = rf.r.index(first + x as usize);
            add(&block);
            x += i32::from(block.bs.dimensions()[0]);
        }
    }
    if let Some((rows, col)) = left {
        let mut y = 0;
        while y < sz4 {
            let block = rf.r.index(rows[y as usize] + col);
            add(&block);
            y += i32::from(block.bs.dimensions()[1]);
        }
    }

    // For each of the references: its own vectors first, then those of others, then the global one.
    for side in 0..2 {
        let own = same_count[side];
        let others = diff[side].into_iter().take(diff_count[side]);
        let rest = others.chain([tgmv[side]; 2]);
        for (mv, other) in same[side].iter_mut().skip(own).zip(rest) {
            *mv = other;
        }
    }

    // The two pairs follow the candidate there may be, without the first one when it is the same.
    let pairs = [0, 1].map(|n| [same[0][n], same[1][n]]);
    let there = stack.len == 1 && pairs[0] == [stack.mv[0][0], stack.mv[1][0]];
    for (n, pair) in (stack.len..2).zip(&pairs[usize::from(there)..]) {
        stack.mv[0][n] = pair[0];
        stack.mv[1][n] = pair[1];
        stack.weight[n] = 2;
    }
    stack.len = 2;
}

/// The candidates in the lanes of registers.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;
    use std::mem;

    use super::{Candidates, NEAREST};
    use crate::levels::Mv;

    /// A candidate is a lane of three registers. To be used in functions that are compiled for AVX2 and BMI1.
    pub struct Lanes<const COMPOUND: bool> {
        mv: [__m256i; 2],
        weight: __m256i,
        /// The bit of the lane behind the last candidate.
        next: u32,
    }

    #[inline(always)]
    fn bits(mv: Mv) -> i32 {
        // SAFETY: both are four bytes without padding, and any value of them is an `i32`.
        unsafe { mem::transmute::<Mv, i32>(mv) }
    }

    /// The lanes with their bit in `lanes`, all of their bits set.
    ///
    /// # Safety
    ///
    /// The processor has AVX2.
    #[inline(always)]
    unsafe fn mask(lanes: u32) -> __m256i {
        // SAFETY: the caller's promise.
        unsafe {
            let bit = _mm256_setr_epi32(1, 2, 4, 8, 16, 32, 64, 128);
            _mm256_cmpeq_epi32(_mm256_and_si256(_mm256_set1_epi32(lanes as i32), bit), bit)
        }
    }

    impl<const COMPOUND: bool> Lanes<COMPOUND> {
        /// The bit of the first lane with these vectors, of the next free lane without one, or 0 when all are taken.
        ///
        /// # Safety
        ///
        /// The processor has AVX2 and BMI1.
        #[inline(always)]
        unsafe fn lane(&self, mv: [__m256i; 2]) -> u32 {
            // SAFETY: the caller's promise.
            unsafe {
                let mut equal = _mm256_cmpeq_epi32(self.mv[0], mv[0]);
                if COMPOUND {
                    equal = _mm256_and_si256(equal, _mm256_cmpeq_epi32(self.mv[1], mv[1]));
                }
                let equal = _mm256_movemask_ps(_mm256_castsi256_ps(equal)) as u32;
                _blsi_u32(equal | self.next) & 0xff
            }
        }

        /// Writes the vectors to the lanes of `lane` and adds the weight there.
        ///
        /// # Safety
        ///
        /// The processor has AVX2.
        #[inline(always)]
        unsafe fn set(&mut self, lane: u32, mv: [__m256i; 2], weight: i32) {
            self.next += lane & self.next;
            // SAFETY: the caller's promise.
            unsafe {
                let lane = mask(lane);
                self.mv[0] = _mm256_blendv_epi8(self.mv[0], mv[0], lane);
                if COMPOUND {
                    self.mv[1] = _mm256_blendv_epi8(self.mv[1], mv[1], lane);
                }
                let weight = _mm256_and_si256(_mm256_set1_epi32(weight), lane);
                self.weight = _mm256_add_epi32(self.weight, weight);
            }
        }
    }

    impl<const COMPOUND: bool> Candidates for Lanes<COMPOUND> {
        #[inline(always)]
        fn new() -> Self {
            // SAFETY: only a function for processors with AVX2 has a type with these registers (`find_in_lanes`).
            let zero = unsafe { _mm256_setzero_si256() };
            Self {
                mv: [zero; 2],
                weight: zero,
                next: 1,
            }
        }

        #[inline(always)]
        fn len(&self) -> usize {
            self.next.trailing_zeros() as usize
        }

        #[inline(always)]
        fn add(&mut self, found: bool, mv: [Mv; 2], weight: i32) {
            // SAFETY: as in `new`.
            unsafe {
                let mv = [
                    _mm256_set1_epi32(bits(mv[0])),
                    _mm256_set1_epi32(bits(mv[1])),
                ];
                let lane = self.lane(mv) & 0u32.wrapping_sub(u32::from(found));
                self.set(lane, mv, weight);
            }
        }

        #[inline(always)]
        fn add_new(&mut self, mv: Mv, opposite: bool) {
            // SAFETY: as in `new`.
            unsafe {
                let opposite = _mm256_set1_epi32(-i32::from(opposite));
                let mv = _mm256_set1_epi32(bits(mv));
                let mv = _mm256_sub_epi16(_mm256_xor_si256(mv, opposite), opposite);
                let mv = [mv, _mm256_setzero_si256()];
                let lane = self.lane(mv) & self.next;
                self.set(lane, mv, 2);
            }
        }

        #[inline(always)]
        fn raise(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                let nearest = _mm256_and_si256(mask(self.next - 1), _mm256_set1_epi32(NEAREST));
                self.weight = _mm256_add_epi32(self.weight, nearest);
            }
        }

        /// A sorting network over keys of the weight and the lane, so that no two are the same: first within each half,
        /// which is enough for up to four candidates because those lanes that are not in use have the lowest keys.
        #[inline(always)]
        fn sort(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                let order = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
                let mut keys = _mm256_or_si256(_mm256_slli_epi32::<3>(self.weight), order);
                macro_rules! exchange {
                    // Each lane with its partner: the larger key to the first of the two.
                    ($partner:expr, $second:literal) => {{
                        let partner = $partner;
                        let large = _mm256_max_epi32(keys, partner);
                        let small = _mm256_min_epi32(keys, partner);
                        keys = _mm256_blend_epi32::<$second>(large, small);
                    }};
                }
                exchange!(_mm256_shuffle_epi32::<0b10_11_00_01>(keys), 0b1010_1010);
                exchange!(_mm256_shuffle_epi32::<0b01_00_11_10>(keys), 0b1100_1100);
                exchange!(_mm256_shuffle_epi32::<0b11_01_10_00>(keys), 0b0100_0100);
                if self.next > 1 << 4 {
                    let lanes = |a, b, c, d, e, f, g, h| _mm256_setr_epi32(a, b, c, d, e, f, g, h);
                    exchange!(_mm256_permute2x128_si256::<1>(keys, keys), 0b1111_0000);
                    let partner = lanes(0, 1, 4, 5, 2, 3, 6, 7);
                    exchange!(_mm256_permutevar8x32_epi32(keys, partner), 0b0011_0000);
                    let partner = lanes(0, 2, 1, 4, 3, 6, 5, 7);
                    exchange!(_mm256_permutevar8x32_epi32(keys, partner), 0b0101_0100);
                }
                // The lane each one comes from is 7 less the lowest three bits, the only ones the permutation looks at.
                let from = _mm256_xor_si256(keys, _mm256_set1_epi32(-1));
                self.mv[0] = _mm256_permutevar8x32_epi32(self.mv[0], from);
                if COMPOUND {
                    self.mv[1] = _mm256_permutevar8x32_epi32(self.mv[1], from);
                }
                self.weight = _mm256_srli_epi32::<3>(keys);
            }
        }

        #[inline(always)]
        fn clamp(&mut self, low: Mv, high: Mv) {
            // SAFETY: as in `new`.
            unsafe {
                let low = _mm256_set1_epi32(bits(low));
                let high = _mm256_set1_epi32(bits(high));
                self.mv[0] = _mm256_min_epi16(_mm256_max_epi16(self.mv[0], low), high);
                if COMPOUND {
                    self.mv[1] = _mm256_min_epi16(_mm256_max_epi16(self.mv[1], low), high);
                }
            }
        }

        #[inline(always)]
        fn store(self) -> ([[Mv; 8]; 2], [i32; 8]) {
            // SAFETY: the types have the same size, and any value of the bits is one of theirs.
            unsafe {
                (
                    mem::transmute::<[__m256i; 2], [[Mv; 8]; 2]>(self.mv),
                    mem::transmute::<__m256i, [i32; 8]>(self.weight),
                )
            }
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use std::arch::aarch64::*;
    use std::mem;

    use super::{Candidates, NEAREST};
    use crate::levels::Mv;

    /// Eight candidates in pairs of 128-bit NEON registers.
    pub struct Lanes<const COMPOUND: bool> {
        mv: [[int32x4_t; 2]; 2],
        weight: [int32x4_t; 2],
        /// The bit of the lane behind the last candidate.
        next: u32,
    }

    #[inline(always)]
    fn bits(mv: Mv) -> i32 {
        // SAFETY: both are four bytes without padding, and any value of them is an `i32`.
        unsafe { mem::transmute::<Mv, i32>(mv) }
    }

    #[inline(always)]
    unsafe fn u32x4(v: [u32; 4]) -> uint32x4_t {
        unsafe { vld1q_u32(v.as_ptr()) }
    }

    #[inline(always)]
    unsafe fn s32x4(v: [i32; 4]) -> int32x4_t {
        unsafe { vld1q_s32(v.as_ptr()) }
    }

    #[inline(always)]
    unsafe fn u8x16(v: [u8; 16]) -> uint8x16_t {
        unsafe { vld1q_u8(v.as_ptr()) }
    }

    /// The lanes with their bit in `lanes`, all of their bits set.
    #[inline(always)]
    unsafe fn mask(lanes: u32) -> [uint32x4_t; 2] {
        unsafe {
            let v = vdupq_n_u32(lanes);
            [
                vtstq_u32(v, u32x4([1, 2, 4, 8])),
                vtstq_u32(v, u32x4([16, 32, 64, 128])),
            ]
        }
    }

    /// Permute 8 x 32-bit lanes across two NEON registers by lane indices `from` (each 0..7).
    #[inline(always)]
    unsafe fn permute8(v: [int32x4_t; 2], idx0: uint8x16_t, idx1: uint8x16_t) -> [int32x4_t; 2] {
        unsafe {
            let tbl = uint8x16x2_t(vreinterpretq_u8_s32(v[0]), vreinterpretq_u8_s32(v[1]));
            [
                vreinterpretq_s32_u8(vqtbl2q_u8(tbl, idx0)),
                vreinterpretq_s32_u8(vqtbl2q_u8(tbl, idx1)),
            ]
        }
    }

    impl<const COMPOUND: bool> Lanes<COMPOUND> {
        /// The bit of the first lane with these vectors, of the next free lane without one, or 0 when all are taken.
        #[inline(always)]
        unsafe fn lane(&self, mv: [int32x4_t; 2]) -> u32 {
            unsafe {
                let mut eq0 = vceqq_s32(self.mv[0][0], mv[0]);
                let mut eq1 = vceqq_s32(self.mv[0][1], mv[0]);
                if COMPOUND {
                    eq0 = vandq_u32(eq0, vceqq_s32(self.mv[1][0], mv[1]));
                    eq1 = vandq_u32(eq1, vceqq_s32(self.mv[1][1], mv[1]));
                }
                let bits0 = vandq_u32(eq0, u32x4([1, 2, 4, 8]));
                let bits1 = vandq_u32(eq1, u32x4([16, 32, 64, 128]));
                let equal = vaddvq_u32(vorrq_u32(bits0, bits1));
                let m = equal | self.next;
                (m & m.wrapping_neg()) & 0xff
            }
        }

        #[inline(always)]
        unsafe fn set(&mut self, lane: u32, mv: [int32x4_t; 2], weight: i32) {
            self.next += lane & self.next;
            unsafe {
                let [m0, m1] = mask(lane);
                self.mv[0][0] = vbslq_s32(m0, mv[0], self.mv[0][0]);
                self.mv[0][1] = vbslq_s32(m1, mv[0], self.mv[0][1]);
                if COMPOUND {
                    self.mv[1][0] = vbslq_s32(m0, mv[1], self.mv[1][0]);
                    self.mv[1][1] = vbslq_s32(m1, mv[1], self.mv[1][1]);
                }
                let w = vdupq_n_s32(weight);
                self.weight[0] = vaddq_s32(self.weight[0], vandq_s32(w, vreinterpretq_s32_u32(m0)));
                self.weight[1] = vaddq_s32(self.weight[1], vandq_s32(w, vreinterpretq_s32_u32(m1)));
            }
        }
    }

    impl<const COMPOUND: bool> Candidates for Lanes<COMPOUND> {
        #[inline(always)]
        fn new() -> Self {
            let zero = unsafe { vdupq_n_s32(0) };
            Self {
                mv: [[zero; 2]; 2],
                weight: [zero; 2],
                next: 1,
            }
        }

        #[inline(always)]
        fn len(&self) -> usize {
            self.next.trailing_zeros() as usize
        }

        #[inline(always)]
        fn add(&mut self, found: bool, mv: [Mv; 2], weight: i32) {
            unsafe {
                let mv = [vdupq_n_s32(bits(mv[0])), vdupq_n_s32(bits(mv[1]))];
                let lane = self.lane(mv) & 0u32.wrapping_sub(u32::from(found));
                self.set(lane, mv, weight);
            }
        }

        #[inline(always)]
        fn add_new(&mut self, mv: Mv, opposite: bool) {
            unsafe {
                let opp = vdupq_n_s16(-i16::from(opposite));
                let v = vreinterpretq_s16_s32(vdupq_n_s32(bits(mv)));
                let v = vreinterpretq_s32_s16(vsubq_s16(veorq_s16(v, opp), opp));
                let mv = [v, vdupq_n_s32(0)];
                let lane = self.lane(mv) & self.next;
                self.set(lane, mv, 2);
            }
        }

        #[inline(always)]
        fn raise(&mut self) {
            unsafe {
                let [m0, m1] = mask(self.next - 1);
                let n = vdupq_n_s32(NEAREST);
                self.weight[0] = vaddq_s32(self.weight[0], vandq_s32(n, vreinterpretq_s32_u32(m0)));
                self.weight[1] = vaddq_s32(self.weight[1], vandq_s32(n, vreinterpretq_s32_u32(m1)));
            }
        }

        #[inline(always)]
        fn sort(&mut self) {
            unsafe {
                let mut k0 = vorrq_s32(vshlq_n_s32::<3>(self.weight[0]), s32x4([7, 6, 5, 4]));
                let mut k1 = vorrq_s32(vshlq_n_s32::<3>(self.weight[1]), s32x4([3, 2, 1, 0]));

                let m_odd = u32x4([0, !0, 0, !0]);
                let m_hi = u32x4([0, 0, !0, !0]);
                let m_mid = u32x4([0, 0, !0, 0]);
                let shuf_mid = u8x16([0, 1, 2, 3, 8, 9, 10, 11, 4, 5, 6, 7, 12, 13, 14, 15]);

                // Sort within each 4-lane half: (0,1)(2,3), (0,2)(1,3), (1,2).
                let p0 = vrev64q_s32(k0);
                let p1 = vrev64q_s32(k1);
                k0 = vbslq_s32(m_odd, vminq_s32(k0, p0), vmaxq_s32(k0, p0));
                k1 = vbslq_s32(m_odd, vminq_s32(k1, p1), vmaxq_s32(k1, p1));

                let p0 = vextq_s32::<2>(k0, k0);
                let p1 = vextq_s32::<2>(k1, k1);
                k0 = vbslq_s32(m_hi, vminq_s32(k0, p0), vmaxq_s32(k0, p0));
                k1 = vbslq_s32(m_hi, vminq_s32(k1, p1), vmaxq_s32(k1, p1));

                let p0 = vreinterpretq_s32_u8(vqtbl1q_u8(vreinterpretq_u8_s32(k0), shuf_mid));
                let p1 = vreinterpretq_s32_u8(vqtbl1q_u8(vreinterpretq_u8_s32(k1), shuf_mid));
                k0 = vbslq_s32(m_mid, vminq_s32(k0, p0), vmaxq_s32(k0, p0));
                k1 = vbslq_s32(m_mid, vminq_s32(k1, p1), vmaxq_s32(k1, p1));

                if self.next > 1 << 4 {
                    // Merge the two sorted 4-lane halves (exact mirror of avx2::Lanes::sort).
                    // Step 4: (0,4)(1,5)(2,6)(3,7)
                    let hi = vmaxq_s32(k0, k1);
                    let lo = vminq_s32(k0, k1);
                    k0 = hi;
                    k1 = lo;

                    // Step 5: (2,4)(3,5)
                    let k0_hi = vget_high_s32(k0);
                    let k1_lo = vget_low_s32(k1);
                    k0 = vcombine_s32(vget_low_s32(k0), vmax_s32(k0_hi, k1_lo));
                    k1 = vcombine_s32(vmin_s32(k0_hi, k1_lo), vget_high_s32(k1));

                    // Step 6: (1,2)(3,4)(5,6)
                    let tbl = uint8x16x2_t(vreinterpretq_u8_s32(k0), vreinterpretq_u8_s32(k1));
                    let p0 = vreinterpretq_s32_u8(vqtbl2q_u8(
                        tbl,
                        u8x16([0, 1, 2, 3, 8, 9, 10, 11, 4, 5, 6, 7, 16, 17, 18, 19]),
                    ));
                    let p1 = vreinterpretq_s32_u8(vqtbl2q_u8(
                        tbl,
                        u8x16([12, 13, 14, 15, 24, 25, 26, 27, 20, 21, 22, 23, 28, 29, 30, 31]),
                    ));
                    k0 = vbslq_s32(m_mid, vminq_s32(k0, p0), vmaxq_s32(k0, p0));
                    k1 = vbslq_s32(
                        u32x4([!0, 0, !0, 0]),
                        vminq_s32(k1, p1),
                        vmaxq_s32(k1, p1),
                    );
                }

                // Build vqtbl2q_u8 byte indices from `from = (!k) & 7`.
                let byte_ofs = u8x16([0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3, 0, 1, 2, 3]);
                let seven = vdupq_n_u32(7);
                let f0 = vshlq_n_u32::<2>(vandq_u32(vmvnq_u32(vreinterpretq_u32_s32(k0)), seven));
                let f1 = vshlq_n_u32::<2>(vandq_u32(vmvnq_u32(vreinterpretq_u32_s32(k1)), seven));
                let mul = vdupq_n_u32(0x0101_0101);
                let idx0 = vaddq_u8(vreinterpretq_u8_u32(vmulq_u32(f0, mul)), byte_ofs);
                let idx1 = vaddq_u8(vreinterpretq_u8_u32(vmulq_u32(f1, mul)), byte_ofs);

                self.mv[0] = permute8(self.mv[0], idx0, idx1);
                if COMPOUND {
                    self.mv[1] = permute8(self.mv[1], idx0, idx1);
                }
                self.weight = [
                    vreinterpretq_s32_u32(vshrq_n_u32::<3>(vreinterpretq_u32_s32(k0))),
                    vreinterpretq_s32_u32(vshrq_n_u32::<3>(vreinterpretq_u32_s32(k1))),
                ];
            }
        }

        #[inline(always)]
        fn clamp(&mut self, low: Mv, high: Mv) {
            unsafe {
                let low = vreinterpretq_s16_s32(vdupq_n_s32(bits(low)));
                let high = vreinterpretq_s16_s32(vdupq_n_s32(bits(high)));
                for half in &mut self.mv[0] {
                    *half = vreinterpretq_s32_s16(vminq_s16(
                        vmaxq_s16(vreinterpretq_s16_s32(*half), low),
                        high,
                    ));
                }
                if COMPOUND {
                    for half in &mut self.mv[1] {
                        *half = vreinterpretq_s32_s16(vminq_s16(
                            vmaxq_s16(vreinterpretq_s16_s32(*half), low),
                            high,
                        ));
                    }
                }
            }
        }

        #[inline(always)]
        fn store(self) -> ([[Mv; 8]; 2], [i32; 8]) {
            unsafe {
                (
                    mem::transmute::<[[int32x4_t; 2]; 2], [[Mv; 8]; 2]>(self.mv),
                    mem::transmute::<[int32x4_t; 2], [i32; 8]>(self.weight),
                )
            }
        }
    }
}

/// # Safety
///
/// None; it has the type of the versions for some processors only.
unsafe fn find_in_arrays<const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
) -> MvStack {
    search::<Arrays, COMPOUND>(rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4)
}

/// # Safety
///
/// The processor has what the function is compiled for ([`CpuFlags::AVX2`]).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn find_in_lanes<const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
) -> MvStack {
    search::<avx2::Lanes<COMPOUND>, COMPOUND>(rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4)
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
unsafe fn find_in_neon_lanes<const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
) -> MvStack {
    search::<neon::Lanes<COMPOUND>, COMPOUND>(rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4)
}

type FindFn = unsafe fn(
    &RefmvsTile,
    &RefMvsFrame,
    &Rav1dFrameHeader,
    RefMvsRefPair,
    BlockSize,
    EdgeFlags,
    i32,
    i32,
) -> MvStack;

/// The search for the candidates of a block, for this processor.
#[derive(Clone, Copy)]
pub struct Find {
    single: FindFn,
    compound: FindFn,
}

impl Find {
    pub const fn new(flags: CpuFlags) -> Self {
        #[cfg(target_arch = "x86_64")]
        if flags.contains(CpuFlags::AVX2) {
            return Self {
                single: find_in_lanes::<false>,
                compound: find_in_lanes::<true>,
            };
        }
        #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
        if flags.contains(CpuFlags::NEON) {
            return Self {
                single: find_in_neon_lanes::<false>,
                compound: find_in_neon_lanes::<true>,
            };
        }
        let _ = flags;
        Self {
            single: find_in_arrays::<false>,
            compound: find_in_arrays::<true>,
        }
    }

    /// The candidates of the block at (`bx4`, `by4`) for the references `ref`: a reference and -1, or two of them. They are
    /// numbered from 1 on; 0 and -1 stand for intra block copy.
    #[inline(always)]
    pub(crate) fn call(
        &self,
        rt: &RefmvsTile,
        rf: &RefMvsFrame,
        frame_hdr: &Rav1dFrameHeader,
        r#ref: RefMvsRefPair,
        bs: BlockSize,
        edge_flags: EdgeFlags,
        by4: i32,
        bx4: i32,
    ) -> MvStack {
        let find = if r#ref.r#ref[1] > 0 {
            self.compound
        } else {
            self.single
        };
        // SAFETY: `new` has taken the versions this processor can run.
        unsafe { find(rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4) }
    }
}
