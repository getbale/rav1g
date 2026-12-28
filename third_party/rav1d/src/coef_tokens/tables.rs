//! What the loops of [`super`] look up: the positions of the scans, the kind of each position, from
//! which its contexts follow (AV1 8.3.2), and the steps of the probabilities (8.2.6).

use std::hint::black_box;

use crate::in_range::InRange;
use crate::levels::{TxClass, TxfmSize};
use crate::scan::DAV1D_SCANS;
use crate::tables::DAV1D_LO_CTX_OFFSETS;

/// Distance of two columns of a transform block in the arrays of a block, for the 2D scans: 32 rows
/// and two that take what a token adds outside the block.
pub const STRIDE_2D: usize = 34;
/// Distance of two lines of a block of the horizontal and vertical classes (at most 16 positions a
/// line).
pub const STRIDE_1D: usize = 20;
/// The first position. A token adds itself up to four lines (or two columns) before its own
/// position.
pub const FIRST: usize = 4 * STRIDE_1D;
/// The last position of all.
const LAST: usize = FIRST + 31 * STRIDE_2D + 31;
/// The positions of the arrays, with the neighbours of the last one.
pub const LEN: usize = 1216;

const _: () = assert!(FIRST >= 2 * STRIDE_2D);
const _: () = assert!(LAST + STRIDE_2D + 1 < LEN && LAST + 2 * STRIDE_1D < LEN);

/// A position in the arrays of a block.
pub type Pos = InRange<u16, { FIRST as u128 }, { LAST as u128 }>;

/// Log2 of the coded width and height in units of 4, by `TxfmSize` (at most 3: 64 is coded as 32).
pub const LOG2: [(usize, usize); 19] = [
    (0, 0),
    (1, 1),
    (2, 2),
    (3, 3),
    (3, 3),
    (0, 1),
    (1, 0),
    (1, 2),
    (2, 1),
    (2, 3),
    (3, 2),
    (3, 3),
    (3, 3),
    (0, 2),
    (2, 0),
    (1, 3),
    (3, 1),
    (2, 3),
    (3, 2),
];

/// The kinds of a position: the offset of the context of `coeff_base` and that of `coeff_br`.
#[rustfmt::skip]
const KINDS: [(u8, u8); 13] = [
    (0, 0), // the DC position of the 2D scans: context 0 whatever the tokens beside it are
    (1, 7), (6, 7), (6, 14), (21, 14), (16, 7), (16, 14), (11, 7), (11, 14),
    (0, 0), (0, 7), (5, 14), (10, 14),
];

/// The kind with these offsets, in bits 4-7 (2D kinds: indices 0..9).
const fn kind_of_2d(lo: u8, hi: u8) -> u8 {
    let mut i = 0;
    while i < 9 {
        if KINDS[i].0 == lo && KINDS[i].1 == hi {
            return (i as u8) << 4;
        }
        i += 1;
    }
    panic!()
}

/// The kind with these offsets, in bits 4-7 (1D kinds: indices 9..13).
const fn kind_of_1d(lo: u8, hi: u8) -> u8 {
    let mut i = 9;
    while i < KINDS.len() {
        if KINDS[i].0 == lo && KINDS[i].1 == hi {
            return (i as u8) << 4;
        }
        i += 1;
    }
    panic!()
}

const LO_CTX_2D: [InRange<u8, 0, 25>; 256] = {
    let mut table = [InRange::<u8, 0, 25>::const_new(0); 256];
    let mut i = 16;
    while i < 9 * 16 {
        let sum = (i as u8 & 15).div_ceil(2);
        table[i] = InRange::<u8, 0, 25>::const_new(KINDS[i / 16].0 + if sum < 4 { sum } else { 4 });
        i += 1;
    }
    table
};

const LO_CTX_1D: [InRange<u8, 0, 14>; 256] = {
    let mut table = [InRange::<u8, 0, 14>::const_new(0); 256];
    let mut i = 9 * 16;
    while i < KINDS.len() * 16 {
        let sum = (i as u8 & 15).div_ceil(2);
        table[i] = InRange::<u8, 0, 14>::const_new(KINDS[i / 16].0 + if sum < 4 { sum } else { 4 });
        i += 1;
    }
    table
};

const HI_CTX: [u8; 16] = {
    let mut table = [0; 16];
    let mut i = 0;
    while i < KINDS.len() {
        table[i] = KINDS[i].1;
        i += 1;
    }
    table
};

/// The kinds of the positions of a 2D scan, by the shape of the block (square, wide, tall).
pub static KINDS_2D: [[u8; 32 * STRIDE_2D]; 3] = {
    let mut table = [[0; 32 * STRIDE_2D]; 3];
    let mut shape = 0;
    while shape < 3 {
        let mut x = 0;
        while x < 32 {
            let mut y = 0;
            while y < 32 {
                let lo = DAV1D_LO_CTX_OFFSETS[shape][if y < 4 { y } else { 4 }]
                    [if x < 4 { x } else { 4 }];
                table[shape][x * STRIDE_2D + y] = if x == 0 && y == 0 {
                    kind_of_2d(0, 0)
                } else {
                    kind_of_2d(lo, if (x | y) > 1 { 14 } else { 7 })
                };
                y += 1;
            }
            x += 1;
        }
        shape += 1;
    }
    table
};

/// The kinds of the positions of the horizontal and vertical classes.
pub static KINDS_1D: [u8; 16 * STRIDE_1D] = {
    let mut table = [kind_of_1d(10, 14); 16 * STRIDE_1D];
    let mut x = 0;
    while x < 16 {
        table[x] = kind_of_1d(0, 7);
        table[STRIDE_1D + x] = kind_of_1d(5, 14);
        x += 1;
    }
    table[0] = kind_of_1d(0, 0);
    table
};

/// The transform sizes with a scan of their own.
const SCANS: [usize; 14] = [0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 13, 14, 15, 16];
/// Where the 2D scans begin in [`POSITIONS`].
const SCANS_AT: usize = (16 << 2) + (16 << 3) + (16 << 4);
const POSITIONS_LEN: usize = {
    let mut len = SCANS_AT;
    let mut i = 0;
    while i < SCANS.len() {
        let (lw, lh) = LOG2[SCANS[i]];
        len += 16 << (lw + lh);
        i += 1;
    }
    len
};

/// The positions of the scans one after the other: first those of the horizontal and vertical
/// classes with 4, 8 and 16 positions a line, then the 2D scans.
static POSITIONS: [Pos; POSITIONS_LEN] = {
    let mut table = [Pos::const_new(FIRST as u16); POSITIONS_LEN];
    let mut at = 0;
    let mut log = 2;
    while log < 5 {
        let mut i = 0;
        while i < 16 << log {
            let line = i >> log;
            table[at] = Pos::const_new((FIRST + line * STRIDE_1D + (i & ((1 << log) - 1))) as u16);
            at += 1;
            i += 1;
        }
        log += 1;
    }
    let mut i = 0;
    while i < SCANS.len() {
        let scan = DAV1D_SCANS[SCANS[i]];
        let height = 4 << LOG2[SCANS[i]].1;
        let mut index = 0;
        while index < scan.len() {
            let rc = scan[index].const_get() as usize;
            table[at] = Pos::const_new((FIRST + rc / height * STRIDE_2D + rc % height) as u16);
            at += 1;
            index += 1;
        }
        i += 1;
    }
    table
};

/// Where the scan of a transform size begins in [`POSITIONS`].
static SCAN_START: [u16; 19] = {
    let mut table = [0; 19];
    let mut tx = 0;
    while tx < 19 {
        let mut at = SCANS_AT as u16;
        let mut i = 0;
        while LOG2[SCANS[i]].0 != LOG2[tx].0 || LOG2[SCANS[i]].1 != LOG2[tx].1 {
            at += 16 << (LOG2[SCANS[i]].0 + LOG2[SCANS[i]].1);
            i += 1;
        }
        table[tx] = at;
        tx += 1;
    }
    table
};

/// The columns that the positions up to `eob` reach, by the transform size and the bits of `eob`.
static COLUMNS_2D: [[u8; 11]; 19] = {
    let mut table = [[0; 11]; 19];
    let mut tx = 0;
    while tx < 19 {
        let scan = DAV1D_SCANS[tx];
        let height = 4 << LOG2[tx].1;
        let mut columns = 1;
        let mut index = 0;
        let mut bits = 0;
        while bits < 11 {
            while index < scan.len() && index < 1 << bits {
                let x = scan[index].const_get() / height;
                if x as u8 + 1 > columns {
                    columns = x as u8 + 1;
                }
                index += 1;
            }
            table[tx][bits] = columns;
            bits += 1;
        }
        tx += 1;
    }
    table
};

/// The positions of a block in the order of its scan up to the last one, `eob`, and the lines
/// (columns) of the arrays that they reach.
#[inline(always)]
pub fn scan_of(tx: TxfmSize, class: TxClass, eob: u16) -> (&'static [Pos], usize) {
    let (lw, lh) = LOG2[tx as usize];
    let end = usize::from(eob) + 1;
    if class == TxClass::TwoD {
        let bits = 16 - eob.leading_zeros() as usize;
        let start = usize::from(SCAN_START[tx as usize]);
        (
            &POSITIONS[start..][..16 << (lw + lh)][..end],
            usize::from(COLUMNS_2D[tx as usize][bits]),
        )
    } else {
        // The horizontal classes go along the columns, the vertical ones along the rows.
        let log = if class == TxClass::H { lh } else { lw } + 2;
        let start = (16 << log) - (16 << 2);
        (
            &POSITIONS[..SCANS_AT][start..][..16 << log][..end],
            (usize::from(eob) >> log) + 1,
        )
    }
}

/// The CDF of a symbol with four values: 32768 times the probability that the symbol is above 0, 1
/// and 2, and the counter.
pub type Cdf4 = [u16; 4];

/// Four words of 16 bits in a register: a CDF and what it moves to.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
mod words {
    use std::arch::x86_64::{
        __m128i, _mm_loadl_epi64, _mm_loadu_si128, _mm_sra_epi16, _mm_storel_epi64, _mm_sub_epi16,
    };

    #[derive(Clone, Copy)]
    pub struct Words(__m128i);

    impl Words {
        #[inline(always)]
        pub fn new(words: &[u16; 4]) -> Self {
            // SAFETY: eight bytes are read, and they are there.
            Self(unsafe { _mm_loadl_epi64(words.as_ptr().cast()) })
        }
    }

    /// `x - ((x - target) >> rate)` for each of the words.
    #[inline(always)]
    pub fn adapt(words: &mut [u16; 4], target: Words, rate: &[u64; 2]) {
        // SAFETY: eight bytes are read and written, and sixteen bytes of the rate read.
        unsafe {
            let rate = _mm_loadu_si128(rate.as_ptr().cast());
            let x = _mm_loadl_epi64(words.as_ptr().cast());
            let step = _mm_sra_epi16(_mm_sub_epi16(x, target.0), rate);
            _mm_storel_epi64(words.as_mut_ptr().cast(), _mm_sub_epi16(x, step));
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod words {
    use std::arch::aarch64::{int16x4_t, vdup_n_s16, vld1_s16, vshl_s16, vst1_s16, vsub_s16};

    #[derive(Clone, Copy)]
    pub struct Words(int16x4_t);

    impl Words {
        #[inline(always)]
        pub fn new(words: &[u16; 4]) -> Self {
            // SAFETY: eight bytes are read, and they are there.
            Self(unsafe { vld1_s16(words.as_ptr().cast()) })
        }
    }

    /// `x - ((x - target) >> rate)` for each of the words.
    #[inline(always)]
    pub fn adapt(words: &mut [u16; 4], target: Words, rate: &[u64; 2]) {
        // SAFETY: eight bytes are read and written; negative shift in `vshl_s16` is arithmetic right shift.
        unsafe {
            let x = vld1_s16(words.as_ptr().cast());
            let shift = vdup_n_s16(-(rate[0] as i16));
            let step = vshl_s16(vsub_s16(x, target.0), shift);
            vst1_s16(words.as_mut_ptr().cast(), vsub_s16(x, step));
        }
    }
}

#[cfg(not(any(
    all(target_arch = "x86_64", target_feature = "sse2"),
    all(target_arch = "aarch64", target_feature = "neon"),
)))]
mod words {
    #[derive(Clone, Copy)]
    pub struct Words([u16; 4]);

    impl Words {
        pub fn new(words: &[u16; 4]) -> Self {
            Self(*words)
        }
    }

    /// `x - ((x - target) >> rate)` for each of the words.
    #[inline(always)]
    pub fn adapt(words: &mut [u16; 4], target: Words, rate: &[u64; 2]) {
        for (x, target) in words.iter_mut().zip(target.0) {
            *x = x.wrapping_sub((x.wrapping_sub(target) as i16 >> rate[0]) as u16);
        }
    }
}

use words::adapt;
pub use words::Words;

/// What the loops read for each token, in one place: one register has the address.
///
/// The probabilities of a symbol with four values follow it (AV1 8.2.6): each of the four words `x`
/// of its CDF becomes `x - ((x - target) >> rate)`, the last one, the counter, too. The counter
/// ends at 32; there is an entry for each value of its lower byte, so that no index is outside.
#[repr(C, align(64))]
pub struct Tables {
    /// By the counter: the rate. The next one is only the upper half of what a register is loaded
    /// with.
    rate: [u64; 257],
    /// By four times the counter and the symbol: the four targets.
    target: [Cdf4; 256 * 4],
    /// By the kind of a position (bits 4-7) and the sum of its neighbours' tokens (bits 0-3; at
    /// most 5 * 3): the context of `coeff_base` for 2D transforms (0..26).
    pub lo_ctx_2d: [InRange<u8, 0, 25>; 256],
    /// The same for 1D transforms (0..15).
    pub lo_ctx_1d: [InRange<u8, 0, 14>; 256],
    /// By the kind of a position: the offset of the context of `coeff_br`.
    pub hi_ctx: [u8; 16],
}

const fn tables(update: bool) -> Tables {
    // Without the update nothing changes: the words are below 1 << 15.
    let mut table = Tables {
        rate: [15; 257],
        target: [[0; 4]; 256 * 4],
        lo_ctx_2d: LO_CTX_2D,
        lo_ctx_1d: LO_CTX_1D,
        hi_ctx: HI_CTX,
    };
    if update {
        let mut count = 0;
        while count <= 32 {
            let rate = 5 + (count >> 4);
            table.rate[count] = rate as u64;
            let mut symbol = 0;
            while symbol < 4 {
                let target = &mut table.target[4 * count + symbol];
                let mut i = 0;
                while i < symbol {
                    // `x + ((32768 - x) >> rate)`, the shift rounding the other way round.
                    target[i] = 32769 - (1 << rate);
                    i += 1;
                }
                // The counter goes up by one and stops at 32.
                target[3] = 32;
                symbol += 1;
            }
            count += 1;
        }
    }
    table
}

static UPDATE: Tables = tables(true);
static KEEP: Tables = tables(false);

impl Tables {
    /// The tables for a tile whose CDFs follow the symbols, or not (`disable_cdf_update`). Opaque
    /// for the compiler: one address in a register, and not a choice for each table.
    #[inline(always)]
    pub fn of(update: bool) -> &'static Self {
        black_box(if update { &UPDATE } else { &KEEP })
    }

    /// The targets of symbol 0, which are the same for every counter.
    #[inline(always)]
    pub fn zero(&self) -> Words {
        Words::new(&self.target[0])
    }

    /// The probabilities after symbol 0, whose targets are `zero`.
    #[inline(always)]
    pub fn update_zero(&self, cdf: &mut Cdf4, zero: Words) {
        let count = usize::from(cdf[3] as u8);
        adapt(cdf, zero, self.rate[count..].first_chunk().unwrap());
    }

    /// The probabilities after `symbol`, which is below 4.
    #[inline(always)]
    pub fn update(&self, cdf: &mut Cdf4, symbol: usize) {
        let count = usize::from(cdf[3] as u8);
        let target = Words::new(&self.target[4 * count + symbol]);
        adapt(cdf, target, self.rate[count..].first_chunk().unwrap());
    }
}
