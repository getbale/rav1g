//! The motion vector candidates of a block: `rav1d_refmvs_find` (AV1 7.10.2, motion vector prediction processes).
//!
//! rav1g: upstream has this function in `refmvs.rs`, with a call of its scans for each row and column, functions of a dozen
//! arguments and every comparison twice, for one reference and for two. This is the same search with one scan of a row and
//! one of a column in a loop over the three distances, and with one kind of candidate: two vectors, the second one zero
//! when a single reference is asked for.

use std::cmp;

use crate::align::AlignedVec64;
use crate::disjoint_mut::DisjointMut;
use crate::env::{fix_mv_precision, get_gmv_2d};
use crate::include::dav1d::headers::{Rav1dFrameHeader, Rav1dWarpedMotionType};
use crate::intra_edge::EdgeFlags;
use crate::levels::{BlockSize, Mv};
use crate::refmvs::{
    mv_projection, RefMvsBlock, RefMvsCandidate, RefMvsFrame, RefMvsMvPair, RefMvsRefPair,
    RefMvsTemporalBlock, RefmvsTile,
};

/// The sides of a block that are scanned: the index of a block's size along the side in `BlockSize::dimensions`.
const TOP: usize = 0;
const LEFT: usize = 1;

/// The candidates found so far and what the blocks around are compared with.
struct Search<'a> {
    stack: &'a mut [RefMvsCandidate; 8],
    cnt: usize,
    /// The two ways the references of a block can match: which bits of the pair count and what they have to be. For a
    /// single reference it is the first or the second one of the block, for two the pair as it is.
    mask: [u16; 2],
    want: [u16; 2],
    compound: bool,
    /// The global motion vectors a block with `GLOBALMV` stands for; invalid without global motion beyond a translation.
    gmv: [Mv; 2],
    /// The sides with a match, a bit each.
    sides: u8,
    /// 1 when a match among the nearest blocks has a new vector.
    newmv: u8,
    /// 1 while the nearest blocks are scanned.
    nearest: u8,
}

/// The two references as one value to compare.
#[inline(always)]
fn pair([a, b]: [i8; 2]) -> u16 {
    u16::from_ne_bytes([a as u8, b as u8])
}

impl Search<'_> {
    /// Gives the weight to the candidate with these vectors, a new one if there is none and less than 8 are found.
    #[inline(always)]
    fn add(&mut self, mv: RefMvsMvPair, weight: i32) {
        for cand in self.stack.iter_mut().take(self.cnt) {
            if cand.mv == mv {
                cand.weight += weight;
                return;
            }
        }
        if let Some(cand) = self.stack.get_mut(self.cnt) {
            *cand = RefMvsCandidate { mv, weight };
            self.cnt += 1;
        }
    }

    /// A block beside the current one: a candidate if it has the references (AV1 7.10.2.7, add reference motion vector).
    #[inline(always)]
    fn block(&mut self, block: &RefMvsBlock, weight: i32, side: usize) {
        let refs = pair(block.r#ref.r#ref);
        if (refs ^ self.want[0]) & self.mask[0] == 0 {
            self.matching_block(block, 0, weight, side);
        } else if (refs ^ self.want[1]) & self.mask[1] == 0 {
            self.matching_block(block, 1, weight, side);
        }
    }

    /// `n`: which vector of the block belongs to the single reference that is asked for.
    #[inline(never)]
    fn matching_block(&mut self, block: &RefMvsBlock, n: usize, weight: i32, side: usize) {
        let mut mv = if self.compound {
            block.mv
        } else {
            RefMvsMvPair {
                mv: [block.mv.mv[n], Mv::ZERO],
            }
        };
        if block.mf & 1 != 0 {
            for (mv, gmv) in mv.mv.iter_mut().zip(self.gmv) {
                if !gmv.is_invalid() {
                    *mv = gmv;
                }
            }
        }
        // An intra block. Only the search for intra block copy gets here with one: it asks for reference 0.
        if mv.mv[0].is_invalid() {
            return;
        }
        self.sides |= 1 << side;
        self.newmv |= block.mf >> 1 & self.nearest;
        self.add(mv, weight);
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
    ) -> i32 {
        let mut block = blocks.index(at(0));
        let mut dim = block.bs.dimensions();
        // A block along the whole side counts for as many rows or columns as it has in the scan.
        let mut weight = 2;
        if size > 1 && size <= dim[SIDE] as i32 {
            weight = cmp::max(2, cmp::min(2 * depth, dim[1 - SIDE] as i32));
        }
        let mut pos = 0;
        loop {
            let len = cmp::max(step, cmp::min(size, dim[SIDE] as i32));
            self.block(&block, len * weight, SIDE);
            pos += len;
            if pos >= end {
                return weight >> 1;
            }
            block = blocks.index(at(pos as usize));
            dim = block.bs.dimensions();
        }
    }

    /// A record of the projected motion field (AV1 7.10.2.6, temporal sample process). Returns the first vector.
    fn temporal_record(
        &mut self,
        rf: &RefMvsFrame,
        frame_hdr: &Rav1dFrameHeader,
        r#ref: RefMvsRefPair,
        record: RefMvsTemporalBlock,
        weight: i32,
    ) -> Option<Mv> {
        let record_mv = record.mv.into_aligned();
        if record_mv.is_invalid() {
            return None;
        }
        let project = |r#ref: i8| {
            let distance = rf.pocdiff[r#ref as usize - 1] as i32;
            let mut mv = mv_projection(record_mv, distance, record.r#ref as i32);
            fix_mv_precision(frame_hdr, &mut mv);
            mv
        };
        let [ref0, ref1] = r#ref.r#ref;
        let mv = [
            project(ref0),
            if self.compound {
                project(ref1)
            } else {
                Mv::ZERO
            },
        ];
        self.add(RefMvsMvPair { mv }, weight);
        Some(mv[0])
    }

    /// The candidates of the projected motion field (AV1 7.10.2.5, temporal scan process). Returns whether the first one is
    /// far from the global motion vector `gmv`, a context of the block's mode.
    ///
    /// dav1d 028ea64c: `save_tmvs` writes one record per 8x8 cell of a coded block, so the scan walks runs of identical
    /// records. `temporal_record` is a function of the record and of values that are the same for the whole scan; on a
    /// repeat its only effect is a weight of 2 more on the candidate the first call of the run gave its weight to: a repeat
    /// finds that one first again (it compares from entry 0, and a repeat adds none, so the stack does not shift), and a
    /// full stack is left alone n times as once. A run of n identical records is exactly one call with a weight of 2n. Two
    /// records with an invalid vector are the same run whatever their reference is: `temporal_record` returns before it
    /// reads it (`load_tmvs` marks a cell it projects nothing into by its vector alone, and leaves the reference as it was),
    /// so the test looks at the reference only for a valid vector. The context is a matter of the record at (0, 0) only, and
    /// the first run begins there. The weights are only summed and the order of the distinct records is kept, so the stack,
    /// its count and every context are the same.
    #[inline(never)]
    fn temporal(
        &mut self,
        rt: &RefmvsTile,
        rf: &RefMvsFrame,
        frame_hdr: &Rav1dFrameHeader,
        r#ref: RefMvsRefPair,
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

        let mut run = *rf.rp_proj.index(first);
        let mut run_len = 1;
        let mut first_run = true;
        // Without a vector at (0, 0) the context is 1 (`use_ref_frame_mvs`).
        let mut far = true;
        let mut end_run = |search: &mut Self, run: RefMvsTemporalBlock, len: i32| {
            let mv = search.temporal_record(rf, frame_hdr, r#ref, run, 2 * len);
            if let (true, Some(mv)) = (first_run, mv) {
                let x = (mv.x as i32 - gmv.x as i32).abs();
                let y = (mv.y as i32 - gmv.y as i32).abs();
                far = x | y >= 16;
            }
            first_run = false;
        };
        for y in (0..h8).step_by(step_v) {
            let row = first + y * stride;
            for x in (if y == 0 { step_h } else { 0 }..w8).step_by(step_h) {
                let record = *rf.rp_proj.index(row + x);
                let mv = record.mv.into_aligned();
                if mv == run.mv.into_aligned() && (mv.is_invalid() || record.r#ref == run.r#ref) {
                    run_len += 1;
                    continue;
                }
                end_run(self, run, run_len);
                run = record;
                run_len = 1;
            }
        }
        end_run(self, run, run_len);

        if cmp::min(bw4, bh4) >= 2 && cmp::max(bw4, bh4) < 16 {
            let bh8 = bh4 >> 1;
            let bw8 = bw4 >> 1;
            let below = first + bh8 as usize * stride;
            let has_bottom = by8 + bh8 < cmp::min(rt.tile_row.end >> 1, (by8 & !7) + 8);
            if has_bottom && bx8 - 1 >= cmp::max(rt.tile_col.start >> 1, bx8 & !7) {
                let record = *rf.rp_proj.index(below - 1);
                self.temporal_record(rf, frame_hdr, r#ref, record, 2);
            }
            if bx8 + bw8 < cmp::min(rt.tile_col.end >> 1, (bx8 & !7) + 8) {
                if has_bottom {
                    let record = *rf.rp_proj.index(below + bw8 as usize);
                    self.temporal_record(rf, frame_hdr, r#ref, record, 2);
                }
                if by8 + bh8 - 1 < cmp::min(rt.tile_row.end >> 1, (by8 & !7) + 8) {
                    let record = *rf.rp_proj.index(below + bw8 as usize - stride);
                    self.temporal_record(rf, frame_hdr, r#ref, record, 2);
                }
            }
        }
        far
    }

    /// How many of the two sides have a match.
    #[inline(always)]
    fn matches(&self) -> i32 {
        (self.sides & 1) as i32 + (self.sides >> 1) as i32
    }
}

/// Sorts by falling weight, those of the same weight in the order they have (AV1 7.10.2.11, sorting process).
/// dav1d df3e7b9: an insertion sort in place, for at most 8 candidates.
#[inline(always)]
fn sort_by_weight(cands: &mut [RefMvsCandidate]) {
    for i in 1..cands.len() {
        if cands[i].weight <= cands[i - 1].weight {
            continue;
        }
        let cand = cands[i];
        let mut to = i;
        while to > 0 && cand.weight > cands[to - 1].weight {
            cands[to] = cands[to - 1];
            to -= 1;
        }
        cands[to] = cand;
    }
}

fn add_compound_extended_candidate(
    same: &mut [RefMvsCandidate],
    same_count: &mut [usize; 4],
    cand_b: RefMvsBlock,
    sign0: u8,
    sign1: u8,
    r#ref: RefMvsRefPair,
    sign_bias: &[u8; 7],
) {
    let (same, diff) = same.split_at_mut(2);
    let (same_count, diff_count) = same_count.split_at_mut(2);

    for n in 0..2 {
        let cand_ref = cand_b.r#ref.r#ref[n];

        if cand_ref <= 0 {
            break;
        }

        let sign_bias = sign_bias[cand_ref as usize - 1];
        let mut cand_mv = cand_b.mv.mv[n];
        if cand_ref == r#ref.r#ref[0] {
            if same_count[0] < 2 {
                same[same_count[0]].mv.mv[0] = cand_mv;
                same_count[0] += 1;
            }
            if diff_count[1] < 2 {
                if (sign1 ^ sign_bias) != 0 {
                    cand_mv = -cand_mv;
                }
                diff[diff_count[1]].mv.mv[1] = cand_mv;
                diff_count[1] += 1;
            }
        } else if cand_ref == r#ref.r#ref[1] {
            if same_count[1] < 2 {
                same[same_count[1]].mv.mv[1] = cand_mv;
                same_count[1] += 1;
            }
            if diff_count[0] < 2 {
                if (sign0 ^ sign_bias) != 0 {
                    cand_mv = -cand_mv;
                }
                diff[diff_count[0]].mv.mv[0] = cand_mv;
                diff_count[0] += 1;
            }
        } else {
            let i_cand_mv = -cand_mv;

            if diff_count[0] < 2 {
                diff[diff_count[0]].mv.mv[0] = if (sign0 ^ sign_bias) != 0 {
                    i_cand_mv
                } else {
                    cand_mv
                };
                diff_count[0] += 1;
            }

            if diff_count[1] < 2 {
                diff[diff_count[1]].mv.mv[1] = if (sign1 ^ sign_bias) != 0 {
                    i_cand_mv
                } else {
                    cand_mv
                };
                diff_count[1] += 1;
            }
        }
    }
}

fn add_single_extended_candidate(
    mvstack: &mut [RefMvsCandidate; 8],
    cnt: &mut usize,
    cand_b: RefMvsBlock,
    sign: u8,
    sign_bias: &[u8; 7],
) {
    for n in 0..2 {
        let cand_ref = cand_b.r#ref.r#ref[n];

        if cand_ref <= 0 {
            // we need to continue even if cand_ref == ref.ref[0], since
            // the candidate could have been added as a globalmv variant,
            // which changes the value
            // FIXME if scan_{row,col}() returned a mask for the nearest
            // edge, we could skip the appropriate ones here
            break;
        }

        let mut cand_mv = cand_b.mv.mv[n];
        if (sign ^ sign_bias[cand_ref as usize - 1]) != 0 {
            cand_mv = -cand_mv;
        }

        let last = *cnt;
        let mut broke_early = false;
        for cand in &mut mvstack[..last] {
            if cand_mv == cand.mv.mv[0] {
                broke_early = true;
                break;
            }
        }
        if !broke_early {
            mvstack[last].mv.mv[0] = cand_mv;
            mvstack[last].weight = 2; // "minimal"
            *cnt = last + 1;
        }
    }
}

/// Fills the stack up to two candidates for a pair of references, from the vectors the nearest blocks have for either of
/// the two or for others (AV1 7.10.2.12, 7.10.2.13). `top`: the index of the block above, `left`: the rows of the blocks to
/// the left and their column; `sz4`: how far to look along a side.
fn extend_compound(
    rf: &RefMvsFrame,
    mvstack: &mut [RefMvsCandidate; 8],
    cnt: usize,
    r#ref: RefMvsRefPair,
    top: Option<usize>,
    left: Option<(&[usize], usize)>,
    sz4: i32,
    tgmv: &[Mv; 2],
) {
    let sign0 = rf.sign_bias[r#ref.r#ref[0] as usize - 1];
    let sign1 = rf.sign_bias[r#ref.r#ref[1] as usize - 1];
    let same = &mut mvstack[cnt..];
    let mut same_count = [0; 4];
    let mut add = |block: RefMvsBlock| {
        add_compound_extended_candidate(
            same,
            &mut same_count,
            block,
            sign0,
            sign1,
            r#ref,
            &rf.sign_bias,
        );
    };
    if let Some(first) = top {
        let mut x = 0;
        while x < sz4 {
            let block = *rf.r.index(first + x as usize);
            add(block);
            x += block.bs.dimensions()[0] as i32;
        }
    }
    if let Some((rows, col)) = left {
        let mut y = 0;
        while y < sz4 {
            let block = *rf.r.index(rows[y as usize] + col);
            add(block);
            y += block.bs.dimensions()[1] as i32;
        }
    }

    // Below, `same` will only be accessed by `m`, which is `< 2`,
    // so this `same.split_at_mut(2).0` won't be accessed out of bounds.
    let (same, diff) = same.split_at_mut(2);
    let diff = &diff[..]; // not &mut
    let diff_count = &same_count[2..];

    // merge together
    for n in 0..2 {
        let mut m = same_count[n];

        if m >= 2 {
            continue;
        }

        let l = diff_count[n];
        if l != 0 {
            same[m].mv.mv[n] = diff[0].mv.mv[n];
            m += 1;
            if m == 2 {
                continue;
            }
            if l == 2 {
                same[1].mv.mv[n] = diff[1].mv.mv[n];
                continue;
            }
        }
        for cand in &mut same[m..2] {
            cand.mv.mv[n] = tgmv[n];
        }
    }

    // if the first extended was the same as the non-extended one,
    // then replace it with the second extended one
    if cnt == 1 && mvstack[0].mv == mvstack[1].mv {
        mvstack[1].mv = mvstack[2].mv;
    }
    for cand in &mut mvstack[cnt..2] {
        cand.weight = 2;
    }
}

/// Clamps the vectors to the frame and a border around it (AV1 7.10.2.14, context and clamping process).
#[inline(always)]
fn clamp_mvs(
    rf: &RefMvsFrame,
    cands: &mut [RefMvsCandidate],
    [by4, bx4]: [i32; 2],
    [bh4, bw4]: [i32; 2],
) {
    let low = |pos: i32, size: i32| cmp::max(-(pos + size + 4) * 4 * 8, i16::MIN as i32) as i16;
    let high = |pos: i32, end: i32| cmp::min((end - pos + 4) * 4 * 8, i16::MAX as i32) as i16;
    let (top, left) = (low(by4, bh4), low(bx4, bw4));
    let (bottom, right) = (high(by4, rf.ih4), high(bx4, rf.iw4));
    for cand in cands {
        for mv in &mut cand.mv.mv {
            mv.y = cmp::min(cmp::max(mv.y, top), bottom);
            mv.x = cmp::min(cmp::max(mv.x, left), right);
        }
    }
}

pub(crate) fn rav1d_refmvs_find(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    mvstack: &mut [RefMvsCandidate; 8],
    cnt: &mut usize,
    ctx: &mut i32,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
    frame_hdr: &Rav1dFrameHeader,
) {
    let b_dim = bs.dimensions();
    let bw4 = b_dim[0] as i32;
    let bh4 = b_dim[1] as i32;
    let w4 = cmp::min(cmp::min(bw4, 16), rt.tile_col.end - bx4);
    let h4 = cmp::min(cmp::min(bh4, 16), rt.tile_row.end - by4);
    let [ref0, ref1] = r#ref.r#ref;
    assert!(ref0 >= 0 && ref0 <= 8 && ref1 >= -1 && ref1 <= 8);
    let compound = ref1 > 0;

    // dav1d 5f67765: the global motion vector of a reference with the identity is zero, there is nothing to calculate.
    let mut tgmv = [Mv::ZERO; 2];
    let mut gmv = [Mv::INVALID; 2];
    for n in 0..2 {
        if r#ref.r#ref[n] <= 0 {
            continue;
        }
        let params = &frame_hdr.gmv[r#ref.r#ref[n] as usize - 1];
        if params.r#type != Rav1dWarpedMotionType::Identity {
            tgmv[n] = get_gmv_2d(params, bx4, by4, bw4, bh4, frame_hdr);
            if params.r#type > Rav1dWarpedMotionType::Translation {
                gmv[n] = tgmv[n];
            }
        }
    }

    let mut search = Search {
        stack: mvstack,
        cnt: 0,
        mask: if compound {
            [!0; 2]
        } else {
            [pair([!0, 0]), pair([0, !0])]
        },
        want: if compound {
            [pair([ref0, ref1]); 2]
        } else {
            [pair([ref0, 0]), pair([0, ref0])]
        },
        compound,
        gmv,
        sides: 0,
        newmv: 0,
        nearest: 1,
    };

    // The rows above and the columns to the left, at most three of each; from the second one on they are 8x8 units, at odd
    // positions.
    let has_top = by4 > rt.tile_row.start;
    let has_left = bx4 > rt.tile_col.start;
    let max_rows = if has_top {
        cmp::min(by4 - rt.tile_row.start + 1 >> 1, 2 + (bh4 > 1) as i32)
    } else {
        0
    };
    let max_cols = if has_left {
        cmp::min(bx4 - rt.tile_col.start + 1 >> 1, 2 + (bw4 > 1) as i32)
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
    let mut nearest_match = 0;
    let mut nearest_cnt = 0;
    let mut globalmv_ctx = frame_hdr.use_ref_frame_mvs as i32;
    for n in 1..=3 {
        let odd = (n > 1) as i32;
        if n > n_rows && n <= max_rows {
            let first = rt.r[((row - 2 * n + 1 | odd) + 5) as usize] + (bx4 | odd) as usize;
            let step = if bw4 >= 16 { 4 } else { 1 + odd };
            n_rows += search.scan::<TOP>(&rf.r, |x| first + x, bw4, w4, step, 1 + max_rows - n);
        }
        if n > n_cols && n <= max_cols {
            let rows = &rt.r[((row | odd) + 5) as usize..];
            let col = (bx4 - 2 * n + 1 | odd) as usize;
            let step = if bh4 >= 16 { 4 } else { 1 + odd };
            n_cols +=
                search.scan::<LEFT>(&rf.r, |y| rows[y] + col, bh4, h4, step, 1 + max_cols - n);
        }
        if n > 1 {
            continue;
        }

        // The block above to the right ends the nearest ones (AV1 7.10.2.4, scan point process).
        if has_top
            && edge_flags.contains(EdgeFlags::I444_TOP_HAS_RIGHT)
            && cmp::max(bw4, bh4) <= 16
            && bw4 + bx4 < rt.tile_col.end
        {
            search.block(&rf.r.index(above + bw4 as usize), 4, TOP);
        }
        nearest_match = search.matches();
        nearest_cnt = search.cnt;
        search.nearest = 0;
        for cand in search.stack.iter_mut().take(nearest_cnt) {
            cand.weight += 640;
        }

        if rf.use_ref_frame_mvs != 0 {
            globalmv_ctx = search.temporal(
                rt,
                rf,
                frame_hdr,
                r#ref,
                [by4, bx4],
                [bh4, bw4],
                [h4, w4],
                tgmv[0],
            ) as i32;
        }

        if has_top && has_left {
            search.block(&rf.r.index(above - 1), 4, TOP);
        }
    }

    // The contexts.
    let ref_match_count = search.matches();
    let have_newmv = search.newmv as i32;
    let (refmv_ctx, newmv_ctx) = match nearest_match {
        0 => (cmp::min(2, ref_match_count), (ref_match_count > 0) as i32),
        1 => (cmp::min(ref_match_count * 3, 4), 3 - have_newmv),
        _ => (5, 5 - have_newmv),
    };

    let mut n_mvs = search.cnt;
    assert!(nearest_cnt <= n_mvs && n_mvs <= 8);
    sort_by_weight(&mut mvstack[..nearest_cnt]);
    sort_by_weight(&mut mvstack[nearest_cnt..n_mvs]);

    // Other references of the nearest blocks when there are less than two candidates (AV1 7.10.2.12, extra search process).
    let sz4 = cmp::min(w4, h4);
    let left = &rt.r[(row + 5) as usize..];
    if compound {
        if n_mvs < 2 {
            extend_compound(
                rf,
                &mut *mvstack,
                n_mvs,
                r#ref,
                has_top.then_some(above),
                has_left.then_some((left, bx4 as usize - 1)),
                sz4,
                &tgmv,
            );
            n_mvs = 2;
        }
        clamp_mvs(rf, &mut mvstack[..n_mvs], [by4, bx4], [bh4, bw4]);
        *ctx = match refmv_ctx >> 1 {
            0 => cmp::min(newmv_ctx, 1),
            1 => 1 + cmp::min(newmv_ctx, 3),
            _ => cmp::min(cmp::max(3 + newmv_ctx, 4), 7),
        };
    } else {
        if n_mvs < 2 && ref0 > 0 {
            let sign = rf.sign_bias[ref0 as usize - 1];
            if has_top {
                let mut x = 0;
                while x < sz4 && n_mvs < 2 {
                    let block = *rf.r.index(above + x as usize);
                    add_single_extended_candidate(mvstack, &mut n_mvs, block, sign, &rf.sign_bias);
                    x += block.bs.dimensions()[0] as i32;
                }
            }
            if has_left {
                let mut y = 0;
                while y < sz4 && n_mvs < 2 {
                    let block = *rf.r.index(left[y as usize] + bx4 as usize - 1);
                    add_single_extended_candidate(mvstack, &mut n_mvs, block, sign, &rf.sign_bias);
                    y += block.bs.dimensions()[1] as i32;
                }
            }
        }
        clamp_mvs(rf, &mut mvstack[..n_mvs], [by4, bx4], [bh4, bw4]);
        for cand in mvstack.iter_mut().take(2).skip(n_mvs) {
            cand.mv.mv[0] = tgmv[0];
        }
        *ctx = refmv_ctx << 4 | globalmv_ctx << 3 | newmv_ctx;
    }
    *cnt = n_mvs;
}
