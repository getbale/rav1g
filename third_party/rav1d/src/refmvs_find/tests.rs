//! The versions of [`Find`] against each other, with random blocks, projected records and global motion around the block.
//! The streams of the conformance sets hold the one for this processor against the specification.

use std::array;

use zerocopy::FromZeroes;

use super::*;
use crate::refmvs::{RefMvsMvPair, RefMvsTemporalBlock, RefmvsTileRange};

/// xorshift64*: the same numbers on every machine.
struct Random(u64);

impl Random {
    fn below(&mut self, end: i32) -> i32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) % end as u64) as i32
    }

    /// From `low` to `high`, both of them included.
    fn between(&mut self, low: i32, high: i32) -> i32 {
        low + self.below(high - low + 1)
    }

    fn one_in(&mut self, times: i32) -> bool {
        self.below(times) == 0
    }

    fn one_of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len() as i32) as usize]
    }

    fn mv(&mut self) -> Mv {
        let longest = self.one_of(&[2, 40, 600, 16383]);
        Mv {
            y: self.between(-longest, longest) as i16,
            x: self.between(-longest, longest) as i16,
        }
    }
}

/// The kinds of blocks around: with few of them many blocks give the same candidate, with many the lanes fill up.
/// `refs`: the references they have most of the time.
fn blocks(random: &mut Random, refs: [i8; 2]) -> Vec<RefMvsBlock> {
    let mvs: Vec<Mv> = (0..random.between(1, 30)).map(|_| random.mv()).collect();
    (0..random.between(1, 40))
        .map(|_| {
            let mut r#ref = refs;
            if random.one_in(3) {
                r#ref = array::from_fn(|_| random.between(1, 7) as i8);
            }
            let mut mv = [random.one_of(&mvs), random.one_of(&mvs)];
            match random.below(8) {
                0 => (r#ref, mv) = ([0, -1], [Mv::INVALID; 2]),
                1 | 2 => r#ref[1] = -1,
                3 => (r#ref[1], mv[1]) = (0, Mv::ZERO),
                4 => r#ref.swap(0, 1),
                _ => {}
            }
            RefMvsBlock {
                mv: RefMvsMvPair { mv },
                r#ref: RefMvsRefPair { r#ref },
                bs: BlockSize::from_repr(random.below(22) as u8).unwrap(),
                mf: random.below(4) as u8,
            }
        })
        .collect()
}

fn global_motion(random: &mut Random, frame_hdr: &mut Rav1dFrameHeader) {
    use Rav1dWarpedMotionType::*;
    let types: &[Rav1dWarpedMotionType] = random.one_of(&[
        &[Identity] as &[_],
        &[Identity, Translation, RotZoom, Affine],
    ]);
    for gmv in &mut frame_hdr.gmv {
        gmv.r#type = random.one_of(types);
        let mut small = |bits: i32| random.between(-(1 << bits), 1 << bits);
        gmv.matrix = [
            small(18),
            small(18),
            (1 << 16) + small(12),
            small(12),
            small(12),
            (1 << 16) + small(12),
        ];
        if matches!(gmv.r#type, RotZoom) {
            gmv.matrix[4] = -gmv.matrix[3];
            gmv.matrix[5] = gmv.matrix[2];
        }
    }
    frame_hdr.hp = random.one_in(2);
    frame_hdr.force_integer_mv = !frame_hdr.hp && random.one_in(3);
}

/// A tile of a frame and what is around a block in it. `refs`: see [`blocks`].
fn surroundings(random: &mut Random, refs: [i8; 2]) -> (RefmvsTile, RefMvsFrame) {
    let [iw4, ih4] = [random.between(1, 48) * 2, random.between(1, 48) * 2];
    let tile = |random: &mut Random, end: i32| {
        let start = random.below((end + 15) / 16) * 16;
        RefmvsTileRange {
            start,
            end: cmp::min(end, start + random.one_of(&[16, 32, 96])),
        }
    };
    let rp_stride = (iw4 * 4 + 127 & !127) as usize >> 3;
    let mut rf = RefMvsFrame {
        iw4,
        ih4,
        iw8: iw4 >> 1,
        ih8: ih4 >> 1,
        rp_stride: rp_stride as u32,
        sign_bias: array::from_fn(|_| random.below(2) as u8),
        pocdiff: array::from_fn(|_| random.between(-31, 31) as i8),
        ..Default::default()
    };
    // The rows are not in the order of their places in the decoder either.
    let mut rows: [usize; 37] = array::from_fn(|row| row);
    for i in 0..37 {
        rows.swap(i, random.below(37) as usize);
    }
    let rt = RefmvsTile {
        r: rows.map(|row| row * 2 * rp_stride),
        rp_proj: 0,
        tile_col: tile(random, iw4),
        tile_row: tile(random, ih4),
    };

    let kinds = blocks(random, refs);
    rf.r.resize(37 * 2 * rp_stride, FromZeroes::new_zeroed());
    for block in &mut *rf.r.index_mut(..) {
        *block = random.one_of(&kinds);
    }

    let records: Vec<_> = (0..random.between(1, 12))
        .map(|_| {
            let mv = if random.one_in(4) {
                Mv::INVALID
            } else {
                random.mv()
            };
            RefMvsTemporalBlock {
                mv: mv.into_unaligned(),
                r#ref: random.between(1, 31) as i8,
            }
        })
        .collect();
    rf.rp_proj.resize(16 * rp_stride, Default::default());
    let mut record = records[0];
    for place in &mut *rf.rp_proj.index_mut(..) {
        if random.one_in(3) {
            record = random.one_of(&records);
        }
        *place = record;
    }
    (rt, rf)
}

/// A block size and a place in the tile, a multiple of the block's size as every place of a block is.
fn place(random: &mut Random, rt: &RefmvsTile) -> (BlockSize, i32, i32) {
    loop {
        let bs = BlockSize::from_repr(random.below(22) as u8).unwrap();
        let [bw4, bh4, ..] = bs.dimensions().map(i32::from);
        let by4 = random.between(rt.tile_row.start, rt.tile_row.end - 1) / bh4 * bh4;
        let bx4 = random.between(rt.tile_col.start, rt.tile_col.end - 1) / bw4 * bw4;
        if by4 >= rt.tile_row.start && bx4 >= rt.tile_col.start {
            return (bs, by4, bx4);
        }
    }
}

type Values = ([[[i16; 2]; 8]; 2], [i32; 8], usize, i32);

fn values(stack: MvStack) -> Values {
    let mv = stack.mv.map(|mv| mv.map(|mv| [mv.y, mv.x]));
    (mv, stack.weight, stack.len, stack.ctx)
}

#[test]
fn the_versions_find_the_same() {
    if !CpuFlags::run_time_detect().contains(CpuFlags::AVX2) {
        return;
    }
    let arrays = Find::new(CpuFlags::empty());
    let lanes = Find::new(CpuFlags::AVX2);
    let mut random = Random(0x1223);
    // How many searches had so many candidates: for intra block copy, one reference and two.
    let mut lens = [[0; 9]; 3];
    for frame in 0..2000 {
        let kind = random.one_of(&[0, 1, 1, 2, 2]);
        let refs = match kind {
            0 => [0, -1],
            _ => [random.between(1, 4) as i8, random.between(5, 7) as i8],
        };
        let (rt, mut rf) = surroundings(&mut random, refs);
        let mut frame_hdr = Rav1dFrameHeader::default();
        if kind > 0 {
            global_motion(&mut random, &mut frame_hdr);
            frame_hdr.use_ref_frame_mvs = random.below(2) as u8;
            rf.use_ref_frame_mvs = i32::from(frame_hdr.use_ref_frame_mvs) & random.below(4).min(1);
        }
        let r#ref = RefMvsRefPair {
            r#ref: [refs[0], if kind == 2 { refs[1] } else { -1 }],
        };
        for _ in 0..50 {
            let (bs, by4, bx4) = place(&mut random, &rt);
            let edge_flags = EdgeFlags::from_bits_truncate(random.below(64) as u8);
            let find = |version: &Find| {
                values(version.call(&rt, &rf, &frame_hdr, r#ref, bs, edge_flags, by4, bx4))
            };
            let wanted = find(&arrays);
            assert_eq!(
                find(&lanes),
                wanted,
                "frame {frame}, references {refs:?}, size {}, at {by4}, {bx4}",
                bs as u8
            );
            lens[kind][wanted.2] += 1;
        }
    }
    println!("searches by the number of candidates: {lens:?}");
    for (kind, least) in [(0, 0), (1, 0), (2, 2)] {
        for (len, &count) in lens[kind].iter().enumerate().skip(least) {
            assert!(
                count > 20,
                "kind {kind}: {count} searches with {len} candidates"
            );
        }
    }
}
