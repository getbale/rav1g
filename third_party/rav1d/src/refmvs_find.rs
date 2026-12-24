//! The motion vector candidates of a block: [`Find`] (AV1 7.10.2, motion vector prediction processes).
//!
//! rav1g: in place of upstream's `rav1d_refmvs_find` in `refmvs.rs`, with the same candidates, weights and contexts. What a
//! search does depends on the blocks around: how large they are, whether they have the reference, whether two of them have
//! the same vector. Hardly any of that can be predicted, and upstream's search, a function for each of the steps with a
//! branch for each of the questions, had nine wrong predictions a block. Here it has two parts:
//!
//! - [`Walk`] visits the blocks around. The way depends on their sizes only. The vector of each goes to a [`List`] with its
//!   weight; one without the reference is written as well, and the next one takes its place.
//! - The list becomes the candidates: each vector once, with the sum of its weights, the heaviest first. With AVX2 they are
//!   the lanes of registers, where a vector is compared with all of them at once ([`candidates_in_lanes`];
//!   [`candidates_in_arrays`] is the same for every processor).

#[cfg(all(test, feature = "asm", target_arch = "x86_64"))]
mod tests;

use std::cmp;
use std::mem::MaybeUninit;
use std::slice;

use crate::align::{Align64, AlignedVec64};
use crate::cpu::CpuFlags;
use crate::disjoint_mut::DisjointMut;
use crate::env::{fix_mv_precision, get_gmv_2d};
use crate::include::dav1d::headers::{Rav1dFrameHeader, Rav1dWarpedMotionType};
use crate::intra_edge::EdgeFlags;
use crate::levels::{BlockSize, Mv};
use crate::refmvs::{mv_projection, RefMvsBlock, RefMvsFrame, RefMvsRefPair, RefmvsTile};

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

/// The sides of a block, as [`BlockSize::dimensions`] has the sizes along them.
const TOP: usize = 0;
const LEFT: usize = 1;

/// Enough for every list. The most there can be are 53: 8, 4 and 4 from the rows, as many from the columns, the blocks at
/// two corners and 19 records of the motion field.
const LIST_SIZE: usize = 64;

struct Entries {
    mv: [[MaybeUninit<Mv>; LIST_SIZE]; 2],
    weight: [MaybeUninit<i32>; LIST_SIZE],
}

/// Vectors with their weights in the order they are found in, the same one perhaps several times.
struct List<'a, const COMPOUND: bool> {
    entries: &'a mut Entries,
    len: usize,
}

impl<const COMPOUND: bool> List<'_, COMPOUND> {
    /// Writes an entry behind the others. Without `found` it does not count, and the next one takes its place.
    #[inline(always)]
    fn push(&mut self, found: bool, mv: [Mv; 2], weight: i32) {
        let at = self.len % LIST_SIZE;
        self.entries.mv[0][at].write(mv[0]);
        if COMPOUND {
            self.entries.mv[1][at].write(mv[1]);
        }
        self.entries.weight[at].write(weight);
        self.len += usize::from(found);
    }

    /// The first vectors or, with two references, the second ones.
    #[inline(always)]
    fn mv(&self, n: usize) -> &[Mv] {
        assert!(n == 0 || COMPOUND);
        // SAFETY: `push` writes an entry before it counts it.
        unsafe { written(&self.entries.mv[n][..self.len]) }
    }

    #[inline(always)]
    fn weight(&self) -> &[i32] {
        // SAFETY: as in `mv`.
        unsafe { written(&self.entries.weight[..self.len]) }
    }

    #[inline(always)]
    fn first(&self) -> Option<[Mv; 2]> {
        let first = *self.mv(0).first()?;
        Some([first, if COMPOUND { self.mv(1)[0] } else { Mv::ZERO }])
    }
}

/// # Safety
///
/// All of the values have been written.
#[inline(always)]
unsafe fn written<T>(values: &[MaybeUninit<T>]) -> &[T] {
    // SAFETY: the caller's promise; `MaybeUninit<T>` has the layout of `T`.
    unsafe { slice::from_raw_parts(values.as_ptr().cast(), values.len()) }
}

/// How far a vector may reach beyond the frame (AV1 7.10.2.14): the lowest `y` and `x` and the highest.
struct Limits([i32; 4]);

impl Limits {
    fn clamp(&self, mv: Mv) -> Mv {
        let [low_y, low_x, high_y, high_x] = self.0;
        Mv {
            y: cmp::min(cmp::max(mv.y.into(), low_y), high_y) as i16,
            x: cmp::min(cmp::max(mv.x.into(), low_x), high_x) as i16,
        }
    }
}

/// Where the blocks along a side are in [`RefMvsFrame::r`].
#[derive(Clone, Copy)]
struct Line<'a> {
    /// [`RefmvsTile::r`]: the rows are not in the order of their places.
    rows: &'a [usize; 37],
    row: usize,
    col: usize,
    side: usize,
}

impl Line<'_> {
    #[inline(always)]
    fn index(&self, pos: i32) -> usize {
        let pos = pos as usize;
        let (y, x) = if self.side == TOP { (0, pos) } else { (pos, 0) };
        self.rows[self.row + y] + self.col + x
    }
}

/// The blocks around a block and what they are compared with.
struct Walk<'a, const COMPOUND: bool> {
    blocks: &'a DisjointMut<AlignedVec64<RefMvsBlock>>,
    r#ref: RefMvsRefPair,
    /// The global motion vectors a block with `GLOBALMV` stands for, invalid without global motion beyond a translation.
    gmv: [Mv; 2],
    /// There is such a vector, or the search is one for intra block copy.
    special: bool,
    list: List<'a, COMPOUND>,
    /// What the blocks with the reference have on each side: [`FOUND`] and [`RefMvsBlock::mf`], whose second bit
    /// ([`NEW_MV`]) stands for a new vector.
    seen: [u8; 2],
}

const NEW_MV: u8 = 1 << 1;
const FOUND: u8 = 1 << 2;

impl<const COMPOUND: bool> Walk<'_, COMPOUND> {
    /// A block that is a candidate if it has the reference, or the pair of them (AV1 7.10.2.7 to 7.10.2.9).
    #[inline(always)]
    fn visit(&mut self, block: &RefMvsBlock, side: usize, weight: i32) {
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
        self.list.push(found, mv, weight);
        self.seen[side] |= if found { block.mf | FOUND } else { 0 };
    }

    /// Visits the blocks of a row above the block or of a column to the left of it (AV1 7.10.2.2, 7.10.2.3) and returns how
    /// many rows or columns that covers. `size`: the block's size along the side; `end`: where the scan ends; `step`: the
    /// shortest step; `depth`: how many rows or columns there are from this one on.
    #[inline(always)]
    fn scan(&mut self, line: Line, size: i32, end: i32, step: i32, depth: i32) -> i32 {
        let blocks = self.blocks;
        let side = line.side;
        let mut block = blocks.index(line.index(0));
        let mut dim = block.bs.dimensions();
        // A block along the whole side counts for as many rows or columns as it has in the scan.
        let whole = size > 1 && size <= i32::from(dim[side]);
        let across = cmp::max(2, cmp::min(2 * depth, i32::from(dim[side ^ 1])));
        let weight = if whole { across } else { 2 };
        let mut pos = 0;
        loop {
            let len = cmp::max(step, cmp::min(size, i32::from(dim[side])));
            self.visit(&block, side, len * weight);
            pos += len;
            if pos >= end {
                return weight >> 1;
            }
            block = blocks.index(line.index(pos));
            dim = block.bs.dimensions();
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

/// The records of the projected motion field (AV1 7.10.2.5, 7.10.2.6) for the end of a list. Returns how long it is then,
/// and whether the first record is far from the global motion vector `gmv`, the context of `zero_mv`.
///
/// dav1d 028ea64c: `save_tmvs` writes one record per 8x8 cell of a coded block, so the scan walks runs of identical records.
/// What a record adds is a function of the record and of values that are the same for the whole scan, and weights are only
/// summed: a run of n identical records is one entry with a weight of 2n. Two records with an invalid vector are the same
/// run whatever their reference is: they add nothing (`load_tmvs` marks a cell it projects nothing into by its vector alone,
/// and leaves the reference as it was), so the test looks at the reference only for a valid vector. The context is a matter
/// of the record at (0, 0) only, and the first run begins there.
#[inline(never)]
fn temporal<const COMPOUND: bool>(
    entries: &mut Entries,
    len: usize,
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    [by4, bx4]: [i32; 2],
    [bh4, bw4]: [i32; 2],
    gmv: Mv,
) -> (usize, bool) {
    let mut list = List::<COMPOUND> { entries, len };
    let mut push = |record_mv: Mv, record_ref: i8, weight: i32| {
        let project = |n: usize| {
            let distance = i32::from(rf.pocdiff[r#ref.r#ref[n] as usize - 1]);
            let mut mv = mv_projection(record_mv, distance, i32::from(record_ref));
            fix_mv_precision(frame_hdr, &mut mv);
            mv
        };
        let mv = [project(0), if COMPOUND { project(1) } else { Mv::ZERO }];
        list.push(true, mv, weight);
        mv[0]
    };

    let stride = rf.rp_stride as usize;
    let by8 = by4 >> 1;
    let bx8 = bx4 >> 1;
    let first = rt.rp_proj + (by8 as usize & 15) * stride + bx8 as usize;
    let step_h = if bw4 >= 16 { 2 } else { 1 };
    let step_v = if bh4 >= 16 { 2 } else { 1 };
    let w8 = cmp::min(cmp::min(bw4, rt.tile_col.end - bx4) + 1 >> 1, 8) as usize;
    let h8 = cmp::min(cmp::min(bh4, rt.tile_row.end - by4) + 1 >> 1, 8) as usize;
    let record = |at: usize| {
        let record = *rf.rp_proj.index(at);
        (record.mv.into_aligned(), record.r#ref)
    };

    let mut run = record(first);
    let mut run_len = 0;
    // Without a vector at (0, 0) the context is 1.
    let mut far = true;
    let mut is_first = true;
    let mut end_run = |(mv, r#ref): (Mv, i8), len: i32| {
        if !mv.is_invalid() {
            let mv = push(mv, r#ref, 2 * len);
            if is_first {
                let y = (i32::from(mv.y) - i32::from(gmv.y)).abs();
                let x = (i32::from(mv.x) - i32::from(gmv.x)).abs();
                far = x | y >= 16;
            }
        }
        is_first = false;
    };
    for y in (0..h8).step_by(step_v) {
        for x in (0..w8).step_by(step_h) {
            let next = record(first + y * stride + x);
            if next.0 != run.0 || (!next.0.is_invalid() && next.1 != run.1) {
                end_run(run, run_len);
                (run, run_len) = (next, 0);
            }
            run_len += 1;
        }
    }
    end_run(run, run_len);

    // The records around the block, as far as they are in its 64x64 block and in the tile.
    if cmp::min(bw4, bh4) >= 2 && cmp::max(bw4, bh4) < 16 {
        let bh8 = bh4 >> 1;
        let bw8 = bw4 >> 1;
        let below = first + bh8 as usize * stride;
        let has_bottom = by8 + bh8 < cmp::min(rt.tile_row.end >> 1, (by8 & !7) + 8);
        let has_right = bx8 + bw8 < cmp::min(rt.tile_col.end >> 1, (bx8 & !7) + 8);
        if has_bottom && bx8 - 1 >= cmp::max(rt.tile_col.start >> 1, bx8 & !7) {
            end_run(record(below - 1), 1);
        }
        if has_bottom && has_right {
            end_run(record(below + bw8 as usize), 1);
        }
        if has_right && by8 + bh8 - 1 < cmp::min(rt.tile_row.end >> 1, (by8 & !7) + 8) {
            end_run(record(below + bw8 as usize - stride), 1);
        }
    }
    (list.len, far)
}

/// [`MvStack::ctx`] but for `zero_mv` (AV1 7.10.2.14, and 8.3.2 for `compound_mode`), for one reference and for two: by the
/// number of sides where one of the nearest blocks has the reference (`CloseMatches`), the number of those where any block
/// has it (`TotalMatches`), and whether one of the nearest has a new vector (`numNew`).
static CONTEXTS: [[[[u8; 2]; 3]; 3]; 2] = {
    // `Compound_Mode_Ctx_Map`, whose second index is at most 4.
    const COMPOUND_MODE: [[u8; 5]; 3] = [[0, 1, 1, 1, 1], [1, 2, 3, 4, 4], [4, 4, 5, 6, 7]];
    let mut contexts = [[[[0; 2]; 3]; 3]; 2];
    let mut n = 0;
    while n < 18 {
        let (close, total, new) = (n / 6, n / 2 % 3, n % 2);
        let (new_mv, ref_mv) = match close {
            0 => (if total > 0 { 1 } else { 0 }, total),
            1 => (3 - new, 2 + total),
            _ => (5 - new, 5),
        };
        contexts[0][close][total][new] = (ref_mv << 4 | new_mv) as u8;
        let new_mv = if new_mv < 4 { new_mv } else { 4 };
        contexts[1][close][total][new] = COMPOUND_MODE[ref_mv >> 1][new_mv];
        n += 1;
    }
    contexts
};

#[inline(always)]
fn search<const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
    candidates: impl FnOnce(List<COMPOUND>, usize, Limits) -> MvStack,
) -> MvStack {
    let [bw4, bh4, ..] = bs.dimensions().map(i32::from);
    let has_top = by4 > rt.tile_row.start;
    let has_left = bx4 > rt.tile_col.start;
    let mut entries = Entries {
        mv: [[MaybeUninit::uninit(); LIST_SIZE]; 2],
        weight: [MaybeUninit::uninit(); LIST_SIZE],
    };
    let mut walk = Walk::<COMPOUND> {
        blocks: &rf.r,
        r#ref,
        gmv: [Mv::INVALID; 2],
        special: false,
        list: List {
            entries: &mut entries,
            len: 0,
        },
        seen: [0; 2],
    };

    // dav1d 5f67765: the global motion vector of a reference with the identity is zero, there is nothing to calculate.
    let mut gmv = [Mv::ZERO; 2];
    for n in 0..1 + usize::from(COMPOUND) {
        let r#ref = r#ref.r#ref[n];
        if r#ref == 0 {
            walk.special = true;
        } else if frame_hdr.gmv[r#ref as usize - 1].r#type != Rav1dWarpedMotionType::Identity {
            let beyond_translation;
            (gmv[n], beyond_translation) = global_mv(frame_hdr, r#ref, [by4, bx4], [bh4, bw4]);
            if beyond_translation {
                walk.gmv[n] = gmv[n];
                walk.special = true;
            }
        }
    }

    // How far the scans go along the sides, and how many rows and columns there are: at most three and none beyond the tile,
    // from the second one on they are 8x8 units, at odd positions.
    let size = [bw4, bh4];
    let end = [
        cmp::min(cmp::min(bw4, 16), rt.tile_col.end - bx4),
        cmp::min(cmp::min(bh4, 16), rt.tile_row.end - by4),
    ];
    let depth = [
        cmp::min(by4 - rt.tile_row.start + 1 >> 1, 2 + i32::from(bh4 > 1)),
        cmp::min(bx4 - rt.tile_col.start + 1 >> 1, 2 + i32::from(bw4 > 1)),
    ];
    let row = by4 & 31;
    let line = |side: usize, y: i32, x: i32| Line {
        rows: &rt.r,
        row: (y + 5) as usize,
        col: x as usize,
        side,
    };

    let mut covered = [0; 2];
    let mut nearest = 0;
    let mut nearest_seen = [0; 2];
    let mut far = frame_hdr.use_ref_frame_mvs != 0;
    for scan in 0..6 {
        let side = scan & 1;
        let n = 1 + (scan >> 1) as i32;
        if n > covered[side] && n <= depth[side] {
            let odd = i32::from(n > 1);
            let back = 2 * n - 1;
            let (up, left) = if side == TOP { (back, 0) } else { (0, back) };
            let line = line(side, row - up | odd, bx4 - left | odd);
            let step = if size[side] >= 16 { 4 } else { 1 + odd };
            let depth = 1 + depth[side] - n;
            covered[side] += walk.scan(line, size[side], end[side], step, depth);
        }
        if scan != 1 {
            continue;
        }

        // The block above to the right is the last of the nearest ones (AV1 7.10.2.4).
        if has_top
            && edge_flags.contains(EdgeFlags::I444_TOP_HAS_RIGHT)
            && cmp::max(bw4, bh4) <= 16
            && bx4 + bw4 < rt.tile_col.end
        {
            let at = line(TOP, row - 1, bx4 + bw4).index(0);
            walk.visit(&rf.r.index(at), TOP, 4);
        }
        nearest = walk.list.len;
        nearest_seen = walk.seen;
        if rf.use_ref_frame_mvs != 0 {
            let List {
                entries,
                len: before,
            } = walk.list;
            let (block, size) = ([by4, bx4], [bh4, bw4]);
            let len;
            (len, far) = temporal::<COMPOUND>(
                entries, before, rt, rf, frame_hdr, r#ref, block, size, gmv[0],
            );
            walk.list = List { entries, len };
        }
        if has_top && has_left {
            let at = line(TOP, row - 1, bx4 - 1).index(0);
            walk.visit(&rf.r.index(at), TOP, 4);
        }
    }

    let sides = |seen: [u8; 2]| usize::from(seen[0] >= FOUND) + usize::from(seen[1] >= FOUND);
    let close = sides(nearest_seen);
    let total = sides(walk.seen);
    let new = usize::from((nearest_seen[0] | nearest_seen[1]) & NEW_MV != 0);
    let mut ctx = i32::from(CONTEXTS[usize::from(COMPOUND)][close][total][new]);
    if !COMPOUND {
        ctx |= i32::from(far) << 3;
    }

    let limits = [
        -(by4 + bh4 + 4),
        -(bx4 + bw4 + 4),
        rf.ih4 - by4 + 4,
        rf.iw4 - bx4 + 4,
    ];
    let limits = limits.map(|limit| limit * 4 * 8);
    let len = walk.list.len;
    let mut stack = candidates(walk.list, nearest, Limits(limits));
    stack.ctx = ctx;
    if stack.len < 2 && r#ref.r#ref[0] > 0 {
        let first = List::<COMPOUND> {
            entries: &mut entries,
            len,
        }
        .first();
        let around = NearestBlocks {
            blocks: &rf.r,
            lines: [
                has_top.then(|| line(TOP, row - 1, bx4)),
                has_left.then(|| line(LEFT, row, bx4 - 1)),
            ],
            end: cmp::min(end[TOP], end[LEFT]),
        };
        let extend = if COMPOUND { extend_pair } else { extend_single };
        extend(
            &mut stack,
            first,
            &around,
            &rf.sign_bias,
            r#ref,
            gmv,
            &Limits(limits),
        );
    }
    stack
}

/// The blocks that are asked for the vectors of other references when there are less than two candidates (AV1 7.10.2.12).
struct NearestBlocks<'a> {
    blocks: &'a DisjointMut<AlignedVec64<RefMvsBlock>>,
    /// Those above and those to the left, if there are any.
    lines: [Option<Line<'a>>; 2],
    /// How far to go along both sides.
    end: i32,
}

impl NearestBlocks<'_> {
    /// Goes on as long as `visit` returns `true`.
    #[inline(always)]
    fn visit(&self, mut visit: impl FnMut(&RefMvsBlock) -> bool) {
        for line in self.lines.into_iter().flatten() {
            let mut pos = 0;
            while pos < self.end {
                let block = self.blocks.index(line.index(pos));
                if !visit(&block) {
                    return;
                }
                pos += i32::from(block.bs.dimensions()[line.side]);
            }
        }
    }
}

/// Fills up the candidates for a reference with the vectors that the nearest blocks have for others (AV1 7.10.2.12,
/// 7.10.2.13). `first`: the candidate there may be, as it was before it was limited.
#[inline(never)]
fn extend_single(
    stack: &mut MvStack,
    first: Option<[Mv; 2]>,
    around: &NearestBlocks,
    sign_bias: &[u8; 7],
    r#ref: RefMvsRefPair,
    gmv: [Mv; 2],
    limits: &Limits,
) {
    // A block can add two behind the first one.
    let mut mv = [Mv::ZERO; 3];
    let mut len = 0;
    if let Some([first, _]) = first {
        mv[0] = first;
        len = 1;
    }
    let sign = sign_bias[r#ref.r#ref[0] as usize - 1];
    around.visit(|block| {
        // Every vector of a block, also those with the reference: such a block may have been a candidate with the global
        // motion vector.
        for (r#ref, new) in block.r#ref.r#ref.into_iter().zip(block.mv.mv) {
            if r#ref <= 0 {
                break;
            }
            let same_sign = sign == sign_bias[r#ref as usize - 1];
            let new = if same_sign { new } else { -new };
            if !mv[..len].contains(&new) {
                mv[len] = new;
                stack.weight[len] = 2;
                len += 1;
            }
        }
        len < 2
    });
    stack.len = len;
    for (n, mv) in mv.into_iter().enumerate() {
        if n < len {
            stack.mv[0][n] = limits.clamp(mv);
        } else if n < 2 {
            stack.mv[0][n] = gmv[0];
        }
    }
}

/// Fills up the candidates for a pair of references to two, with the vectors that the nearest blocks have for either of them
/// and for others (AV1 7.10.2.12, 7.10.2.13). `first`: see [`extend_single`].
#[inline(never)]
fn extend_pair(
    stack: &mut MvStack,
    first: Option<[Mv; 2]>,
    around: &NearestBlocks,
    sign_bias: &[u8; 7],
    r#ref: RefMvsRefPair,
    gmv: [Mv; 2],
    limits: &Limits,
) {
    // For each of the two references up to two of its own vectors and two of others.
    let mut own = [[Mv::ZERO; 2]; 2];
    let mut own_len = [0; 2];
    let mut others = [[Mv::ZERO; 2]; 2];
    let mut others_len = [0; 2];
    let refs = r#ref.r#ref;
    let sign = refs.map(|r#ref| sign_bias[r#ref as usize - 1]);
    around.visit(|block| {
        for (r#ref, mv) in block.r#ref.r#ref.into_iter().zip(block.mv.mv) {
            if r#ref <= 0 {
                break;
            }
            let block_sign = sign_bias[r#ref as usize - 1];
            for n in 0..2 {
                if r#ref == refs[n] {
                    if own_len[n] < 2 {
                        own[n][own_len[n]] = mv;
                        own_len[n] += 1;
                    }
                } else if others_len[n] < 2 {
                    others[n][others_len[n]] = if block_sign == sign[n] { mv } else { -mv };
                    others_len[n] += 1;
                }
            }
        }
        true
    });

    // Two pairs: of the own ones first, then of the others, then of the global motion vectors.
    let mut pairs = [[Mv::ZERO; 2]; 2];
    for n in 0..2 {
        let own = own[n][..own_len[n]].iter();
        let all = own.chain(&others[n][..others_len[n]]).chain([&gmv[n]; 2]);
        for (pair, &mv) in pairs.iter_mut().zip(all) {
            pair[n] = mv;
        }
    }
    // They come behind the candidate there may be, without the first pair if that is the same.
    let pairs = &pairs[usize::from(first == Some(pairs[0]))..];
    for (n, pair) in (stack.len..2).zip(pairs) {
        for (mv, &new) in stack.mv.iter_mut().zip(pair) {
            mv[n] = limits.clamp(new);
        }
        stack.weight[n] = 2;
    }
    stack.len = 2;
}

/// The candidates of a list (AV1 7.10.2.7 to 7.10.2.9): every vector once with the sum of its weights, up to 8 of them.
/// Those of the first `nearest` entries are the candidates of the nearest blocks. They come by falling weight, and those of
/// the same weight stay in their order (7.10.2.11). The specification sorts the nearest ones and the others on their own;
/// that is the same, because the others never weigh as much as [`NEAREST`]: 298 is the most.
fn candidates_in_arrays<const COMPOUND: bool>(
    list: List<COMPOUND>,
    nearest: usize,
    limits: Limits,
) -> MvStack {
    let mut mv = [[Mv::ZERO; 8]; 2];
    let mut weight = [0; 8];
    let mut len = 0;
    for (n, &more) in list.weight().iter().enumerate() {
        let new = [
            list.mv(0)[n],
            if COMPOUND { list.mv(1)[n] } else { Mv::ZERO },
        ];
        let there = (0..len).find(|&place| [mv[0][place], mv[1][place]] == new);
        let place = there.unwrap_or(len);
        if place == 8 {
            continue;
        }
        if place == len {
            [mv[0][place], mv[1][place]] = new;
            weight[place] = if n < nearest { NEAREST } else { 0 };
            len += 1;
        }
        weight[place] += more;
    }
    for last in 1..len {
        let mut n = last;
        while n > 0 && weight[n] > weight[n - 1] {
            weight.swap(n, n - 1);
            mv[0].swap(n, n - 1);
            mv[1].swap(n, n - 1);
            n -= 1;
        }
    }
    MvStack {
        mv: mv.map(|mv| mv.map(|mv| limits.clamp(mv))),
        weight,
        len,
        ctx: 0,
    }
}

/// Eight of these values from the n-th on have -1 in the lane 8 - n, or in none for n = 0.
static ONE_LANE: Align64<[i32; 16]> = Align64([0, 0, 0, 0, 0, 0, 0, 0, -1, 0, 0, 0, 0, 0, 0, 0]);

/// [`candidates_in_arrays`] with the candidates in the lanes of registers.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
fn candidates_in_lanes<const COMPOUND: bool>(
    list: List<COMPOUND>,
    nearest: usize,
    limits: Limits,
) -> MvStack {
    use std::arch::x86_64::*;
    use std::mem;

    fn bits(mv: Mv) -> i32 {
        // SAFETY: both are four bytes without padding, and any value of them is an `i32`.
        unsafe { mem::transmute::<Mv, i32>(mv) }
    }

    let zero = _mm256_setzero_si256();
    let mut mv = [zero; 2];
    let mut weight = zero;
    // A bit for each lane without a candidate. The one behind them always counts as free: a vector that finds all lanes
    // taken goes nowhere.
    let mut free = !0;
    let mut free_after_nearest = free;
    let first_of = |lanes: u32| (lanes | 1 << 8).trailing_zeros() as usize;
    for (n, &more) in list.weight().iter().enumerate() {
        let mut new = [_mm256_set1_epi32(bits(list.mv(0)[n])), zero];
        let mut equal = _mm256_cmpeq_epi32(mv[0], new[0]);
        if COMPOUND {
            new[1] = _mm256_set1_epi32(bits(list.mv(1)[n]));
            equal = _mm256_and_si256(equal, _mm256_cmpeq_epi32(mv[1], new[1]));
        }
        let equal = _mm256_movemask_ps(_mm256_castsi256_ps(equal)) as u32;
        // The lane with the vector or, without one, the next free lane: both are the lowest bit that is set.
        let lane = first_of(equal | free);
        free &= !(1 << lane);
        if n < nearest {
            free_after_nearest = free;
        }
        // SAFETY: `lane` is at most 8, so these are 8 of the 16 values.
        let lane = unsafe { _mm256_loadu_si256(ONE_LANE.0.as_ptr().add(8 - lane).cast()) };
        mv[0] = _mm256_blendv_epi8(mv[0], new[0], lane);
        if COMPOUND {
            mv[1] = _mm256_blendv_epi8(mv[1], new[1], lane);
        }
        weight = _mm256_add_epi32(weight, _mm256_and_si256(_mm256_set1_epi32(more), lane));
    }
    let len = first_of(free);
    let bit = _mm256_setr_epi32(1, 2, 4, 8, 16, 32, 64, 128);
    let not_nearest = _mm256_and_si256(_mm256_set1_epi32(free_after_nearest as i32), bit);
    let not_nearest = _mm256_cmpeq_epi32(not_nearest, bit);
    let raise = _mm256_andnot_si256(not_nearest, _mm256_set1_epi32(NEAREST));
    weight = _mm256_add_epi32(weight, raise);

    // A sorting network over keys of the weight and the lane, so that no two are the same: first within each half, which is
    // enough for up to four candidates because the lanes without one have the lowest keys.
    let order = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
    let mut keys = _mm256_or_si256(_mm256_slli_epi32::<3>(weight), order);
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
    if len > 4 {
        let partner = _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7);
        exchange!(_mm256_permute2x128_si256::<1>(keys, keys), 0b1111_0000);
        exchange!(_mm256_permutevar8x32_epi32(keys, partner), 0b0011_0000);
        let partner = _mm256_setr_epi32(0, 2, 1, 4, 3, 6, 5, 7);
        exchange!(_mm256_permutevar8x32_epi32(keys, partner), 0b0101_0100);
    }
    // The lane each one comes from is 7 less the lowest three bits, the only ones the permutation looks at.
    let from = _mm256_xor_si256(keys, _mm256_set1_epi32(-1));

    let [low_y, low_x, high_y, high_x] = limits.0;
    let limits = _mm_setr_epi32(low_y, low_x, high_y, high_x);
    let limits = _mm_packs_epi32(limits, limits);
    let low = _mm256_broadcastd_epi32(limits);
    let high = _mm256_broadcastd_epi32(_mm_srli_si128::<4>(limits));
    for mv in &mut mv[..1 + usize::from(COMPOUND)] {
        *mv = _mm256_permutevar8x32_epi32(*mv, from);
        *mv = _mm256_min_epi16(_mm256_max_epi16(*mv, low), high);
    }
    MvStack {
        // SAFETY: the types have the same size, and any value of the bits is one of theirs.
        mv: unsafe { mem::transmute::<[__m256i; 2], [[Mv; 8]; 2]>(mv) },
        // SAFETY: the same.
        weight: unsafe { mem::transmute::<__m256i, [i32; 8]>(_mm256_srli_epi32::<3>(keys)) },
        len,
        ctx: 0,
    }
}

fn find_in_arrays<const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
) -> MvStack {
    let candidates = candidates_in_arrays::<COMPOUND>;
    search::<COMPOUND>(
        rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4, candidates,
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
fn find_in_lanes<const COMPOUND: bool>(
    rt: &RefmvsTile,
    rf: &RefMvsFrame,
    frame_hdr: &Rav1dFrameHeader,
    r#ref: RefMvsRefPair,
    bs: BlockSize,
    edge_flags: EdgeFlags,
    by4: i32,
    bx4: i32,
) -> MvStack {
    let candidates =
        |list: List<COMPOUND>, nearest, limits| candidates_in_lanes(list, nearest, limits);
    search::<COMPOUND>(
        rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4, candidates,
    )
}

/// Only for a processor with what the function is compiled for.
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
    pair: FindFn,
}

impl Find {
    pub const fn new(flags: CpuFlags) -> Self {
        #[cfg(target_arch = "x86_64")]
        if flags.contains(CpuFlags::AVX2) {
            return Self {
                single: find_in_lanes::<false>,
                pair: find_in_lanes::<true>,
            };
        }
        let _ = flags;
        Self {
            single: find_in_arrays::<false>,
            pair: find_in_arrays::<true>,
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
            self.pair
        } else {
            self.single
        };
        // SAFETY: `new` has taken the functions for this processor.
        unsafe { find(rt, rf, frame_hdr, r#ref, bs, edge_flags, by4, bx4) }
    }
}
