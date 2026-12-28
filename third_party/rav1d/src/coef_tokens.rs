//! rav1g: the coefficient tokens of a transform block, their signs and the coefficients (AV1
//! 5.11.39, 8.3.2, 7.12.3), the innermost loops of the parse.
//!
//! Three things make the loop of the tokens short:
//!
//! - The state of the symbol decoder stays in registers ([`MsacWindow`]) instead of going through
//!   memory for a call of an assembly function at each token.
//! - The context of a position is ready when the loop comes to it: a token that is not zero adds
//!   itself to the five positions that have it as a neighbour. Three of four tokens are zero and
//!   add nothing.
//! - Whether a token is zero is a branch, and so is whether it is 3 or more; the choice between 1
//!   and 2 is not. The state after a zero needs one product, and the next token does not wait for
//!   the comparison.
//!
//! The loops are compiled twice, for every x86-64 processor and for those with AVX2, BMI1, BMI2 and
//! LZCNT ([`MsacContext::avx2`]).

use std::hint::select_unpredictable;

use crate::levels::{TxClass, TxfmSize};
use crate::msac::{
    rav1d_msac_decode_bool_equi, rav1d_msac_decode_hi_tok, rav1d_msac_decode_symbol_adapt4,
    MsacContext, MsacWindow,
};
use crate::scan::DAV1D_SCANS;

mod tables;
#[cfg(test)]
mod tests;

use tables::{
    scan_of, Cdf4, Pos, Tables, FIRST, KINDS_1D, KINDS_2D, LEN, LOG2, STRIDE_1D, STRIDE_2D,
};

/// A token that is not zero.
#[derive(Clone, Copy)]
#[repr(C)]
struct Token {
    /// Its place in the scan.
    index: u16,
    /// 1 to 15; 15 has a remainder.
    level: u16,
}

/// The memory of the loops.
#[repr(C, align(64))]
pub struct TokenScratch {
    /// By position: its kind (bits 4-7) and the sum of its neighbours' tokens, each at most 3 (bits
    /// 0-3).
    context: [u8; LEN],
    /// By position: the token, at most 15.
    level: [u8; LEN],
    /// The tokens that are not zero, from the last position of the scan to the first.
    tokens: [Token; 1024],
}

impl TokenScratch {
    pub const fn new() -> Self {
        Self {
            context: [0; LEN],
            level: [0; LEN],
            tokens: [Token { index: 0, level: 0 }; 1024],
        }
    }

    /// The arrays for a block whose positions up to `eob` reach over `lines`.
    #[inline(always)]
    fn prepare<const ONE_D: bool>(&mut self, lines: usize, shape: usize) {
        let (kinds, stride, below) = if ONE_D {
            (&KINDS_1D[..], STRIDE_1D, 2)
        } else {
            (&KINDS_2D[shape][..], STRIDE_2D, 1)
        };
        let len = lines * stride;
        self.context[FIRST..FIRST + len].copy_from_slice(&kinds[..len]);
        self.level[FIRST..FIRST + len + below * stride].fill(0);
    }

    /// A token that is not zero, at most 3, for the contexts of the positions that have it as a
    /// neighbour.
    #[inline(always)]
    fn add<const ONE_D: bool>(&mut self, position: usize, token: u8) {
        let back = if ONE_D {
            [1, STRIDE_1D, 2 * STRIDE_1D, 3 * STRIDE_1D, 4 * STRIDE_1D]
        } else {
            [1, 2, STRIDE_2D, STRIDE_2D + 1, 2 * STRIDE_2D]
        };
        for back in back {
            let sum = &mut self.context[position - back];
            *sum = sum.wrapping_add(token);
        }
    }

    /// The context of `coeff_br`: three neighbours with their tokens up to 15.
    #[inline(always)]
    fn high_context<const ONE_D: bool>(&self, position: usize, offset: u8) -> usize {
        let ahead = if ONE_D {
            [1, STRIDE_1D, 2 * STRIDE_1D]
        } else {
            [1, STRIDE_2D, STRIDE_2D + 1]
        };
        let sum: u32 = ahead
            .iter()
            .map(|ahead| u32::from(self.level[position + ahead]))
            .sum();
        (u32::from(offset) + sum.div_ceil(2).min(6)) as usize
    }
}

/// The `coeff_base` CDFs of a transform block: 2D (26 contexts) or 1D (15 contexts).
pub enum TokenBaseCdf<'a> {
    TwoD(&'a mut [Cdf4; 26]),
    OneD(&'a mut [Cdf4; 15]),
}

/// The CDFs of a transform block's tokens.
pub struct TokenCdfs<'a> {
    pub eob_base: &'a mut [Cdf4; 4],
    pub base: TokenBaseCdf<'a>,
    pub br: &'a mut [Cdf4; 21],
}

/// The bound between a symbol of a CDF with four values and the next one (AV1 8.2.6), where `dif`
/// has its upper 16 bits: `range` is the upper byte of `rng`, `floor` 4 for each symbol behind.
#[inline(always)]
fn bound(range: u32, probability: u16, floor: u32) -> usize {
    ((((range * u32::from(probability >> 6)) >> 1) + floor) as usize) << MsacWindow::SHIFT
}

/// `coeff_br` up to four times: the token from 3 to 15.
#[inline(always)]
fn high_token(
    msac: &mut MsacContext,
    mut w: MsacWindow,
    tables: &Tables,
    cdf: &mut Cdf4,
) -> (MsacWindow, u32) {
    let mut token = 3;
    loop {
        let range = w.range();
        let v2 = bound(range, cdf[2], 4);
        if w.dif < v2 {
            tables.update(cdf, 3);
            w = w.renorm(msac, w.dif, v2);
            token += 3;
            if token == 15 {
                return (w, token);
            }
            continue;
        }
        let v0 = bound(range, cdf[0], 12);
        let v1 = bound(range, cdf[1], 8);
        let (b0, b1) = (w.dif < v0, w.dif < v1);
        let upper = select_unpredictable(b1, v1, select_unpredictable(b0, v0, w.rng));
        let lower = select_unpredictable(b1, v2, select_unpredictable(b0, v1, v0));
        let symbol = usize::from(b0) + usize::from(b1);
        tables.update(cdf, symbol);
        w = w.renorm(msac, w.dif - lower, upper - lower);
        return (w, token + symbol as u32);
    }
}

/// The tokens at the positions of `scan`, from the last to the first. Returns the number of entries
/// of [`TokenScratch::tokens`], one of which is there before.
#[inline(always)]
fn tokens<const ONE_D: bool, const BASE_N: usize>(
    msac: &mut MsacContext,
    base: &mut [Cdf4; BASE_N],
    br: &mut [Cdf4; 21],
    scratch: &mut TokenScratch,
    tables: &Tables,
    mut scan: &[Pos],
) -> usize {
    let zero = tables.zero();
    let mut w = msac.window();
    let mut count = 1;
    // The length of what is left is the index: an iterator with its own pointer would take a
    // register more.
    while let Some((position, rest)) = scan.split_last() {
        scan = rest;
        let index = rest.len();
        let position = usize::from(position.get());
        let context = scratch.context[position];
        let lo_idx = if ONE_D {
            usize::from(tables.lo_ctx_1d[usize::from(context)].get())
        } else {
            usize::from(tables.lo_ctx_2d[usize::from(context)].get())
        };
        let cdf = &mut base[lo_idx];
        let range = w.range();
        let v0 = bound(range, cdf[0], 12);
        let (dif, not_zero) = w.dif.overflowing_sub(v0);
        if !not_zero {
            tables.update_zero(cdf, zero);
            w = w.renorm(msac, dif, w.rng - v0);
            continue;
        }
        let v2 = bound(range, cdf[2], 4);
        let level;
        if w.dif < v2 {
            tables.update(cdf, 3);
            w = w.renorm(msac, w.dif, v2);
            scratch.add::<ONE_D>(position, 3);
            let offset = tables.hi_ctx[usize::from(context >> 4)];
            let ctx = scratch.high_context::<ONE_D>(position, offset);
            (w, level) = high_token(msac, w, tables, &mut br[ctx]);
        } else {
            let v1 = bound(range, cdf[1], 8);
            let two = w.dif < v1;
            let upper = select_unpredictable(two, v1, v0);
            let lower = select_unpredictable(two, v2, v1);
            let symbol = 1 + usize::from(two);
            tables.update(cdf, symbol);
            w = w.renorm(msac, w.dif - lower, upper - lower);
            scratch.add::<ONE_D>(position, symbol as u8);
            level = symbol as u32;
        }
        scratch.level[position] = level as u8;
        scratch.tokens[count & 1023] = Token {
            index: index as u16,
            level: level as u16,
        };
        count += 1;
    }
    msac.set_window(w);
    count
}

#[inline(always)]
fn class_tokens<const ONE_D: bool, const BASE_N: usize>(
    msac: &mut MsacContext,
    eob_base: &mut [Cdf4; 4],
    base: &mut [Cdf4; BASE_N],
    br: &mut [Cdf4; 21],
    scratch: &mut TokenScratch,
    tx: TxfmSize,
    class: TxClass,
    eob: u16,
) -> (usize, u32) {
    let (scan, lines) = scan_of(tx, class, eob);
    let (last, scan) = scan.split_last().unwrap();
    let tables = Tables::of(msac.allow_update_cdf());
    let shape = if (tx as usize) < 5 {
        0
    } else {
        1 + (tx as usize & 1)
    };
    scratch.prepare::<ONE_D>(lines, shape);

    // The last token has a CDF of its own: it is not zero.
    let position = usize::from(last.get());
    let size = LOG2[tx as usize].0 + LOG2[tx as usize].1;
    let ctx = 1 + usize::from(scan.len() > 2 << size) + usize::from(scan.len() > 4 << size);
    let symbol = rav1d_msac_decode_symbol_adapt4(msac, &mut eob_base[ctx], 2);
    let mut level = symbol + 1;
    if symbol == 2 {
        let ctx = tables.hi_ctx[usize::from(scratch.context[position] >> 4)];
        level = rav1d_msac_decode_hi_tok(msac, &mut br[usize::from(ctx)]);
    }
    scratch.level[position] = level;
    scratch.add::<ONE_D>(position, symbol + 1);
    scratch.tokens[0] = Token {
        index: eob,
        level: level.into(),
    };

    let count = tokens::<ONE_D, BASE_N>(msac, base, br, scratch, tables, scan);
    let dc = scratch.level[FIRST];
    (count - usize::from(dc != 0), dc.into())
}

#[inline(always)]
fn any_tokens(
    msac: &mut MsacContext,
    cdfs: TokenCdfs,
    scratch: &mut TokenScratch,
    tx: TxfmSize,
    class: TxClass,
    eob: u16,
) -> (usize, u32) {
    match cdfs.base {
        TokenBaseCdf::TwoD(base) => {
            class_tokens::<false, 26>(msac, cdfs.eob_base, base, cdfs.br, scratch, tx, class, eob)
        }
        TokenBaseCdf::OneD(base) => {
            class_tokens::<true, 15>(msac, cdfs.eob_base, base, cdfs.br, scratch, tx, class, eob)
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
fn tokens_avx2(
    msac: &mut MsacContext,
    cdfs: TokenCdfs,
    scratch: &mut TokenScratch,
    tx: TxfmSize,
    class: TxClass,
    eob: u16,
) -> (usize, u32) {
    any_tokens(msac, cdfs, scratch, tx, class, eob)
}

/// The tokens of a block up to `eob` (above 0): those that are not zero to `scratch`. Returns the
/// number of AC tokens there and the DC token.
pub fn block_tokens(
    msac: &mut MsacContext,
    cdfs: TokenCdfs,
    scratch: &mut TokenScratch,
    tx: TxfmSize,
    class: TxClass,
    eob: u16,
) -> (usize, u32) {
    #[cfg(target_arch = "x86_64")]
    if msac.avx2() {
        // SAFETY: the processor has what the function is compiled for (`MsacContext::avx2`).
        return unsafe { tokens_avx2(msac, cdfs, scratch, tx, class, eob) };
    }
    any_tokens(msac, cdfs, scratch, tx, class, eob)
}

/// The remainder of a token of 15 (`golomb_length_bit`, `golomb_data_bit`), at most 32 bits.
#[cold]
#[inline(never)]
pub fn read_golomb(msac: &mut MsacContext) -> u32 {
    let mut len = 0;
    let mut val = 1;

    while !rav1d_msac_decode_bool_equi(msac) && len < 32 {
        len += 1;
    }
    for _ in 0..len {
        val = (val << 1) + rav1d_msac_decode_bool_equi(msac) as u32;
    }

    // A damaged stream can have 32 zeros behind 32 zeros.
    val.wrapping_sub(1)
}

/// The quantizer of the AC coefficients of a block.
pub struct AcQuantizer<'a> {
    pub dq: u32,
    pub shift: u8,
    /// The quantizer matrix, by the position that the scan has. Only blocks with a 2D scan have
    /// one.
    pub matrix: Option<&'a [u8]>,
}

/// The signs of `count` AC tokens with their remainders, in the order of the scan, and the
/// coefficients (AV1 7.12.3), each at its index in the scan in `dst`. `dq` is the quantizer at an
/// index. Returns the sum of the tokens.
///
/// # Safety
///
/// `dst` has room for the coefficients up to the first of the tokens.
#[inline(always)]
unsafe fn signs(
    msac: &mut MsacContext,
    scratch: &TokenScratch,
    count: usize,
    shift: u8,
    dst: *mut i32,
    dq: impl Fn(u16) -> u32,
) -> u32 {
    let mut w = msac.window();
    let mut sum = 0u32;
    for &Token { index, level } in scratch.tokens[..count].iter().rev() {
        let half = w.half();
        let (above, negative) = w.dif.overflowing_sub(half);
        let rng = select_unpredictable(negative, half, w.rng - half);
        w = w.renorm(msac, select_unpredictable(negative, w.dif, above), rng);
        let mut level = u32::from(level);
        let mut value = dq(index).wrapping_mul(level);
        // 24 bits are the limit of 7.12.3. A token times the largest quantizer of 12 bits, with the
        // largest weight of a matrix, too, is below it; a level with a remainder may not be.
        debug_assert!(value <= 0xffffff);
        if level == 15 {
            msac.set_window(w);
            level = read_golomb(msac).wrapping_add(15) & 0xfffff;
            value = dq(index).wrapping_mul(level) & 0xffffff;
            w = msac.window();
        }
        sum = sum.wrapping_add(level);
        let value = (value >> shift) as i32;
        let sign = -i32::from(negative);
        // SAFETY: the caller's promise.
        unsafe { dst.add(usize::from(index)).write((value ^ sign) - sign) };
    }
    msac.set_window(w);
    sum
}

/// # Safety
///
/// As [`signs`].
#[inline(always)]
unsafe fn any_signs(
    msac: &mut MsacContext,
    scratch: &TokenScratch,
    count: usize,
    tx: TxfmSize,
    quantizer: &AcQuantizer,
    dst: *mut i32,
) -> u32 {
    let &AcQuantizer { dq, shift, matrix } = quantizer;
    if let Some(matrix) = matrix {
        let scan = DAV1D_SCANS[tx as usize];
        let dq = |index| {
            let weight = matrix[usize::from(scan[usize::from(index)].get())];
            dq.wrapping_mul(weight.into()).wrapping_add(16) >> 5
        };
        // SAFETY: the caller's promise.
        unsafe { signs(msac, scratch, count, shift, dst, dq) }
    } else {
        // SAFETY: the caller's promise.
        unsafe { signs(msac, scratch, count, shift, dst, |_| dq) }
    }
}

/// # Safety
///
/// As [`signs`].
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
unsafe fn signs_avx2(
    msac: &mut MsacContext,
    scratch: &TokenScratch,
    count: usize,
    tx: TxfmSize,
    quantizer: &AcQuantizer,
    dst: *mut i32,
) -> u32 {
    // SAFETY: the caller's promise.
    unsafe { any_signs(msac, scratch, count, tx, quantizer, dst) }
}

/// The signs and the coefficients of the `count` AC tokens that [`block_tokens`] has left in
/// `scratch`. Returns the sum of the tokens.
///
/// # Safety
///
/// `dst` has room for the coefficients up to `eob`.
pub unsafe fn block_signs(
    msac: &mut MsacContext,
    scratch: &TokenScratch,
    count: usize,
    tx: TxfmSize,
    quantizer: &AcQuantizer,
    dst: *mut i32,
) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if msac.avx2() {
        // SAFETY: the caller's promise, and the processor has what the function is compiled for
        // (`MsacContext::avx2`).
        return unsafe { signs_avx2(msac, scratch, count, tx, quantizer, dst) };
    }
    // SAFETY: the caller's promise.
    unsafe { any_signs(msac, scratch, count, tx, quantizer, dst) }
}
