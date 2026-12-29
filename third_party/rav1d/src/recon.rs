#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{c_int, c_uint};
use std::sync::atomic::Ordering;
use std::cmp;

use assert_matches::debug_assert_matches;
use libc::intptr_t;
use to_method::To as _;

use crate::coef_tokens::{
    block_signs, block_tokens, read_golomb, AcQuantizer, TokenBaseCdf, TokenCdfs, TokenScratch,
};
use crate::env::get_uv_inter_txtp;
use crate::in_range::InRange;
use crate::include::common::bitdepth::{AsPrimitive, BitDepth, BitDepth8};
use crate::include::common::dump::{ac_dump, coef_dump, hex_dump, hex_dump_pic};
use crate::include::common::intops::{apply_sign64, clip, ulog2};
use crate::include::dav1d::dav1d::Rav1dInloopFilterType;
use crate::include::dav1d::headers::{
    Rav1dPixelLayout, Rav1dPixelLayoutSubSampled, Rav1dWarpedMotionParams, Rav1dWarpedMotionType,
};
use crate::include::dav1d::picture::{Rav1dPictureDataComponent, Rav1dPictureDataComponentOffset};
use crate::internal::{
    Bxy, Rav1dContext, Rav1dFrameData, Rav1dTaskContext, Rav1dTileStateContext, TileStateRef,
};
use crate::intra_edge::EdgeFlags;
use crate::levels::{
    Av1Block, Av1BlockInter, Av1BlockIntra, Av1BlockIntraInter, BlockSize, CompInterType, Filter2d,
    InterIntraPredMode, InterIntraType, IntraPredMode, MotionMode, Mv, TxClass, TxfmSize, TxfmType,
    CFL_PRED, DCT_DCT, DC_PRED, FILTER_PRED, GLOBALMV, GLOBALMV_GLOBALMV, IDTX, SMOOTH_PRED,
    WHT_WHT,
};
use crate::msac::{
    rav1d_msac_decode_bool_adapt, rav1d_msac_decode_bool_equi, rav1d_msac_decode_bools,
    rav1d_msac_decode_hi_tok, rav1d_msac_decode_symbol_adapt16, rav1d_msac_decode_symbol_adapt4,
    rav1d_msac_decode_symbol_adapt8, MsacContext,
};
use crate::picture::Rav1dThreadPicture;
use crate::pixels::Pixels as _;
use crate::parse::{ParseError, ParseTxb};
use crate::scan::DAV1D_SCANS;
use crate::strided::Strided as _;
use crate::tables::{
    TxfmInfo, DAV1D_FILTER_2D, DAV1D_FILTER_MODE_TO_Y_MODE, DAV1D_SKIP_CTX, DAV1D_TXFM_DIMENSIONS,
    DAV1D_TXTP_FROM_UVMODE, DAV1D_TX_TYPES_PER_SET, DAV1D_TX_TYPE_CLASS,
};
use crate::with_offset::WithOffset;

impl Bxy {
    pub fn debug_block_info(&self) -> bool {
        let Self { x, y } = *self;
        (0..4).contains(&y) && (8..12).contains(&x)
    }
}

// TODO: add feature and compile-time guard around this code
/// Determine if we should print debug information for the current block.
///
/// Takes a [`Rav1dFrameData`] and a [`Bxy`] as arguments to
/// determine the current block and frame offset.
///
/// This a macro rather than a function so that the compiler can see which
/// specific fields are used to avoid borrowck errors.
///
/// [`Bxy`]: crate::internal::Bxy
macro_rules! debug_block_info {
    ($f:expr, $tb:expr) => {{
        use crate::internal::Bxy;

        let tb: Bxy = $tb;
        false && $f.frame_hdr.as_ref().unwrap().frame_offset == 2 && tb.debug_block_info()
    }};
}
pub(crate) use debug_block_info;

const DEBUG_B_PIXELS: bool = false;

pub(crate) type CopyPalBlockFn = fn(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    bx4: usize,
    by4: usize,
    bw4: usize,
    bh4: usize,
) -> ();

pub(crate) type ReadPalPlaneFn = fn(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    ts_c: &mut Rav1dTileStateContext,
    pl: bool,
    sz_ctx: u8,
    bx4: usize,
    by4: usize,
) -> u8; // `pal_sz`

pub(crate) type ReadPalUVFn = fn(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    ts_c: &mut Rav1dTileStateContext,
    sz_ctx: u8,
    bx4: usize,
    by4: usize,
) -> u8; // `pal_sz[1]`

// rav1g: aligned 64-bit context helpers for `lcoef`, `ccoef`, and `txtp_map` rows.
// Every transform block offset `off` is aligned to its power-of-2 length `len` (`1..=16`, or `32`
// for `b.skip`), and `buf` is a superblock's context slice (8, 16, or 32 bytes), so any `len <= 8`
// slice lies inside a single 8-byte aligned word at `off & !7`.
#[inline(always)]
fn load_u64_aligned(buf: &[u8], off: usize) -> u64 {
    let base = off & !7;
    debug_assert!(base + 8 <= buf.len());
    // SAFETY: `buf.len()` is 8, 16, or 32 and `off < buf.len()`, so `base..base + 8` is within `buf`.
    unsafe { buf.as_ptr().add(base).cast::<u64>().read_unaligned() }
}

#[inline(always)]
fn fill_ctx(buf: &mut [u8], off: usize, len: usize, val: u8) {
    debug_assert!(len.is_power_of_two() && len <= 32);
    debug_assert_eq!(off & (len - 1), 0);
    debug_assert!(off + len <= buf.len());
    // SAFETY: `off + len <= buf.len()` and `off` is `len`-aligned; direct sized writes avoid RMW and bounds checks.
    unsafe {
        let p = buf.as_mut_ptr().add(off);
        match len {
            1 => p.write(val),
            2 => p.cast::<u16>().write_unaligned((val as u16) * 0x0101),
            4 => p.cast::<u32>().write_unaligned((val as u32) * 0x0101_0101),
            8 => p.cast::<u64>().write_unaligned((val as u64) * 0x0101_0101_0101_0101),
            16 => {
                let rep = (val as u64) * 0x0101_0101_0101_0101;
                let q = p.cast::<u64>();
                q.write_unaligned(rep);
                q.add(1).write_unaligned(rep);
            }
            _ => buf.fill(val),
        }
    }
}

#[inline(always)]
fn fill_ctx_clamped(buf: &mut [u8], off: usize, len: usize, limit: c_int, val: u8) {
    if (len as c_int) <= limit {
        fill_ctx(buf, off, len, val);
    } else if limit > 0 {
        buf[off..off + limit as usize].fill(val);
    }
}

#[inline(always)]
fn dc_sign_sum(buf: &[u8], off: usize, len: usize) -> i32 {
    debug_assert!(len.is_power_of_two() && len <= 16);
    debug_assert_eq!(off & (len - 1), 0);
    const MASK: u64 = 0xc0c0_c0c0_c0c0_c0c0;
    const MUL: u64 = 0x0101_0101_0101_0101;
    if len == 16 {
        let base = off & 16;
        let lo = (load_u64_aligned(buf, base) & MASK) >> 6;
        let hi = (load_u64_aligned(buf, base + 8) & MASK) >> 6;
        (((lo + hi).wrapping_mul(MUL)) >> 56) as i32 - 16
    } else {
        let word = load_u64_aligned(buf, off) >> ((off & 7) * 8);
        let len_mask = u64::MAX >> (64 - len * 8);
        let masked = ((word & len_mask) & MASK) >> 6;
        ((masked.wrapping_mul(MUL)) >> 56) as i32 - len as i32
    }
}

// rav1g: always inlined into `decode_coefs` (out of line with `#[inline]`, a call per transform block).
#[inline(always)]
fn get_skip_ctx(
    t_dim: &TxfmInfo,
    bs: BlockSize,
    a_buf: &[u8],
    a_off: usize,
    l_buf: &[u8],
    l_off: usize,
    chroma: bool,
    layout: Rav1dPixelLayout,
) -> usize {
    let b_dim = bs.dimensions();
    let txw = t_dim.w as usize;
    let txh = t_dim.h as usize;
    let skip_ctx = if chroma {
        let ss_ver = layout == Rav1dPixelLayout::I420;
        let ss_hor = layout != Rav1dPixelLayout::I444;
        let not_one_blk = b_dim[2] - (b_dim[2] != 0 && ss_hor) as u8 > t_dim.lw
            || b_dim[3] - (b_dim[3] != 0 && ss_ver) as u8 > t_dim.lh;

        #[inline(always)]
        fn cdir(buf: &[u8], off: usize, len: usize) -> u8 {
            debug_assert!(len.is_power_of_two() && len <= 8);
            debug_assert_eq!(off & (len - 1), 0);
            let word = load_u64_aligned(buf, off) >> ((off & 7) * 8);
            let len_mask = u64::MAX >> (64 - len * 8);
            (((word ^ 0x4040_4040_4040_4040) & len_mask) != 0) as u8
        }

        (7 + (not_one_blk as u8) * 3) + cdir(a_buf, a_off, txw) + cdir(l_buf, l_off, txh)
    } else if b_dim[2] == t_dim.lw && b_dim[3] == t_dim.lh {
        0
    } else {
        #[inline(always)]
        fn ldir(buf: &[u8], off: usize, len: usize) -> usize {
            debug_assert!(len.is_power_of_two() && len <= 16);
            debug_assert_eq!(off & (len - 1), 0);
            let mut v = if len == 16 {
                let base = off & 16;
                load_u64_aligned(buf, base) | load_u64_aligned(buf, base + 8)
            } else {
                let word = load_u64_aligned(buf, off) >> ((off & 7) * 8);
                let len_mask = u64::MAX >> (64 - len * 8);
                word & len_mask
            };
            v |= v >> 32;
            v |= v >> 16;
            v |= v >> 8;
            cmp::min((v as u8) & 0x3f, 4) as usize
        }

        DAV1D_SKIP_CTX[ldir(a_buf, a_off, txw)][ldir(l_buf, l_off, txh)]
    };
    debug_assert!(skip_ctx < 13);
    skip_ctx as usize
}

#[inline(always)]
fn get_dc_sign_ctx(
    t_dim: &TxfmInfo,
    a_buf: &[u8],
    a_off: usize,
    l_buf: &[u8],
    l_off: usize,
) -> c_uint {
    let s = dc_sign_sum(a_buf, a_off, t_dim.w as usize)
        + dc_sign_sum(l_buf, l_off, t_dim.h as usize);
    (s != 0) as c_uint + (s > 0) as c_uint
}

/// Parse the coefficients and write dequantized values into the sink's scan-ordered 32-bit buffer.
/// `pos` is in 4x4 units of its plane. Returns the last scan index or -1 for a block without
/// coefficients, and `Err` when the sink has no room.
#[inline(never)]
fn decode_coefs(
    c: &Rav1dContext,
    pos: (c_int, c_int),
    f: &Rav1dFrameData,
    ts: usize,
    ts_c: &mut Rav1dTileStateContext,
    dbg_block_info: bool,
    tokens: &mut TokenScratch,
    a_buf: &[u8],
    a_off: usize,
    l_buf: &[u8],
    l_off: usize,
    tx: TxfmSize,
    bs: BlockSize,
    b: &Av1Block,
    plane: usize,
    txtp: &mut TxfmType,
    res_ctx: &mut u8,
) -> Result<c_int, ()> {
    let ts_idx = ts;
    let dc_sign_ctx;
    let dc_sign;
    let mut dc_dq;
    let ts = &f.ts[ts];
    let chroma = plane != 0;
    let frame_hdr = &***f.frame_hdr.as_ref().unwrap();
    let lossless = frame_hdr.segmentation.lossless[b.seg_id.get()];
    let t_dim = &DAV1D_TXFM_DIMENSIONS[tx as usize];
    #[expect(clippy::overly_complex_bool_expr, reason = "used for debugging")]
    let dbg = dbg_block_info && plane != 0 && false;

    if dbg {
        println!("Start: r={}", ts_c.msac.rng);
    }

    // does this block have any non-zero coefficients
    let sctx = get_skip_ctx(t_dim, bs, a_buf, a_off, l_buf, l_off, chroma, f.cur.p.layout);
    let all_skip = rav1d_msac_decode_bool_adapt(
        &mut ts_c.msac,
        &mut ts_c.cdf.coef.skip[t_dim.ctx as usize][sctx],
    );
    if dbg {
        println!(
            "Post-non-zero[{}][{}][{}]: r={}",
            t_dim.ctx, sctx, all_skip, ts_c.msac.rng
        );
    }
    if all_skip {
        *res_ctx = 0x40;
        *txtp = if lossless { WHT_WHT } else { DCT_DCT };
        return Ok(-1);
    }

    // transform type (chroma: derived, luma: explicitly coded)
    use Av1BlockIntraInter::*;
    *txtp = match &b.ii {
        _ if lossless => {
            assert!(t_dim.max == TxfmSize::S4x4 as _);
            WHT_WHT
        }
        Intra(_) if t_dim.max >= TxfmSize::S32x32 as _ => DCT_DCT,
        Inter(_) if t_dim.max >= TxfmSize::S64x64 as _ => DCT_DCT,
        Intra(intra) if chroma => DAV1D_TXTP_FROM_UVMODE[intra.uv_mode as usize],
        // inferred from either the luma txtp (inter) or a LUT (intra)
        Inter(_) if chroma => get_uv_inter_txtp(t_dim, *txtp),
        // In libaom, lossless is checked by a literal qidx == 0, but not all
        // such blocks are actually lossless. The remainder gets an implicit
        // transform type (for luma)
        _ if frame_hdr.segmentation.qidx[b.seg_id.get()] == 0 => DCT_DCT,
        Intra(intra) => {
            let y_mode_nofilt = if intra.y_mode == FILTER_PRED {
                DAV1D_FILTER_MODE_TO_Y_MODE[intra.y_angle as usize]
            } else {
                intra.y_mode
            };
            let idx;
            let txtp = if frame_hdr.reduced_txtp_set != 0 || t_dim.min == TxfmSize::S16x16 as _ {
                idx = rav1d_msac_decode_symbol_adapt8(
                    &mut ts_c.msac,
                    &mut ts_c.cdf.m.txtp_intra2[t_dim.min as usize][y_mode_nofilt as usize],
                    4,
                );
                DAV1D_TX_TYPES_PER_SET[idx as usize + 0]
            } else {
                idx = rav1d_msac_decode_symbol_adapt8(
                    &mut ts_c.msac,
                    &mut ts_c.cdf.m.txtp_intra1[t_dim.min as usize][y_mode_nofilt as usize],
                    6,
                );
                DAV1D_TX_TYPES_PER_SET[idx as usize + 5]
            };
            if dbg {
                println!(
                    "Post-txtp-intra[{:?}->{}][{}][{}->{}]: r={}",
                    tx, t_dim.min, y_mode_nofilt, idx, txtp, ts_c.msac.rng,
                );
            }
            txtp
        }
        Inter(_) => {
            let idx;
            let txtp = if frame_hdr.reduced_txtp_set != 0 || t_dim.max == TxfmSize::S32x32 as _ {
                let bool_idx = rav1d_msac_decode_bool_adapt(
                    &mut ts_c.msac,
                    &mut ts_c.cdf.m.txtp_inter3[t_dim.min as usize],
                );
                idx = bool_idx as u8;
                if bool_idx {
                    DCT_DCT
                } else {
                    IDTX
                }
            } else if t_dim.min == TxfmSize::S16x16 as _ {
                idx = rav1d_msac_decode_symbol_adapt16(
                    &mut ts_c.msac,
                    &mut ts_c.cdf.m.txtp_inter2.0,
                    11,
                );
                DAV1D_TX_TYPES_PER_SET[idx as usize + 12]
            } else {
                idx = rav1d_msac_decode_symbol_adapt16(
                    &mut ts_c.msac,
                    &mut ts_c.cdf.m.txtp_inter1[t_dim.min as usize],
                    15,
                );
                DAV1D_TX_TYPES_PER_SET[idx as usize + 24]
            };
            if dbg {
                println!(
                    "Post-txtp-inter[{:?}->{}][{}->{}]: r={}",
                    tx, t_dim.min, idx, txtp, ts_c.msac.rng,
                );
            }
            txtp
        }
    };

    // find end-of-block (eob)
    let tx2dszctx =
        cmp::min(t_dim.lw, TxfmSize::S32x32 as u8) + cmp::min(t_dim.lh, TxfmSize::S32x32 as u8);
    let tx_class = DAV1D_TX_TYPE_CLASS[*txtp as usize];
    let chroma = chroma as usize;
    let is_1d = (tx_class != TxClass::TwoD) as usize;
    let eob_bin = match tx2dszctx {
        0 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_16[chroma][is_1d];
            rav1d_msac_decode_symbol_adapt8(&mut ts_c.msac, eob_bin_cdf, 4 + 0)
        }
        1 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_32[chroma][is_1d];
            rav1d_msac_decode_symbol_adapt8(&mut ts_c.msac, eob_bin_cdf, 4 + 1)
        }
        2 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_64[chroma][is_1d];
            rav1d_msac_decode_symbol_adapt8(&mut ts_c.msac, eob_bin_cdf, 4 + 2)
        }
        3 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_128[chroma][is_1d];
            rav1d_msac_decode_symbol_adapt8(&mut ts_c.msac, eob_bin_cdf, 4 + 3)
        }
        4 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_256[chroma][is_1d];
            rav1d_msac_decode_symbol_adapt16(&mut ts_c.msac, eob_bin_cdf, 4 + 4)
        }
        5 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_512[chroma];
            rav1d_msac_decode_symbol_adapt16(&mut ts_c.msac, eob_bin_cdf, 4 + 5)
        }
        6 => {
            let eob_bin_cdf = &mut ts_c.cdf.coef.eob_bin_1024[chroma];
            rav1d_msac_decode_symbol_adapt16(&mut ts_c.msac, eob_bin_cdf, 4 + 6)
        }
        // `tx2dszctx` is `cmp::min(_, 3) + cmp::min(_, 3)`, where `TX_32X32 as u8 == 3`,
        // and we cover `0..=6`.  `rustc` should eliminate this.
        _ => unreachable!(),
    };
    if dbg {
        println!(
            "Post-eob_bin_{}[{}][{}][{}]: r={}",
            16 << tx2dszctx,
            chroma,
            is_1d,
            eob_bin,
            ts_c.msac.rng,
        );
    }
    let tx_ctx = (t_dim.ctx as usize) * 2 + chroma;
    debug_assert!(chroma == 0 || (t_dim.max as usize) < TxfmSize::S64x64 as usize);
    debug_assert!(tx_class == TxClass::TwoD || (t_dim.max as usize) < TxfmSize::S32x32 as usize);
    let eob = if eob_bin > 1 {
        let eob_hi_bit_cdf =
            &mut ts_c.cdf.coef.eob_hi_bit[tx_ctx][(eob_bin - 2) as usize];
        let eob_hi_bit = rav1d_msac_decode_bool_adapt(&mut ts_c.msac, eob_hi_bit_cdf) as u16;
        if dbg {
            println!(
                "Post-eob_hi_bit[{}][{}][{}][{}]: r={}",
                t_dim.ctx, chroma, eob_bin, eob_hi_bit, ts_c.msac.rng,
            );
        }
        let eob = ((eob_hi_bit | 2) << (eob_bin - 2))
            | rav1d_msac_decode_bools(&mut ts_c.msac, eob_bin - 2) as u16;
        if dbg {
            println!("Post-eob[{}]: r={}", eob, ts_c.msac.rng);
        }
        eob
    } else {
        eob_bin as u16
    };

    // rav1g: the transform block goes to the sink, which says where its coefficients go.
    let dst = c.sink.txb(
        f.sink_frame,
        ts.sink_tile.load(Ordering::Relaxed),
        &ParseTxb {
            plane: plane as u8,
            tx,
            txtp: *txtp,
            eob,
            x4: pos.0,
            y4: pos.1,
        },
    );
    if dst.is_null() {
        // rav1g: the reason, for the sink, at the block's luma position.
        let (ss_hor, ss_ver) = if plane != 0 {
            (
                (f.cur.p.layout != Rav1dPixelLayout::I444) as c_int,
                (f.cur.p.layout == Rav1dPixelLayout::I420) as c_int,
            )
        } else {
            (0, 0)
        };
        f.parse_failure.record(
            ParseError::SinkNoRoom,
            Some((ts_idx, pos.0 << ss_hor, pos.1 << ss_ver)),
        );
        return Err(());
    }
    // The others are written by `block_signs`.
    let put_dc = |value: c_int| {
        // SAFETY: the sink's buffer has room for the coefficients up to `eob` (`ParseSink::txb`).
        unsafe { dst.write(value) };
    };

    // base tokens
    let cursor;
    let mut dc_tok;
    if eob != 0 {
        // rav1g: the tokens up to `eob`, the DC one too (`coef_tokens.rs`).
        let coef = &mut ts_c.cdf.coef;
        let base = if tx_class == TxClass::TwoD {
            TokenBaseCdf::TwoD(&mut coef.base_tok_2d[tx_ctx])
        } else {
            TokenBaseCdf::OneD(&mut coef.base_tok_1d[tx_ctx])
        };
        let cdfs = TokenCdfs {
            eob_base: &mut coef.eob_base_tok[tx_ctx],
            base,
            br: &mut coef.br_tok[cmp::min(t_dim.ctx, 3) as usize][chroma],
        };
        (cursor, dc_tok) = block_tokens(&mut ts_c.msac, cdfs, tokens, tx, tx_class, eob);
    } else {
        let eob_cdf = &mut ts_c.cdf.coef.eob_base_tok[tx_ctx];
        let hi_cdf = &mut ts_c.cdf.coef.br_tok[cmp::min(t_dim.ctx, 3) as usize][chroma];

        // dc-only
        let tok_br = rav1d_msac_decode_symbol_adapt4(&mut ts_c.msac, &mut eob_cdf[0], 2) as c_uint;
        dc_tok = 1 + tok_br;
        if dbg {
            println!(
                "Post-dc_lo_tok[{}][{}][{}][{}]: r={}",
                t_dim.ctx, chroma, 0, dc_tok, ts_c.msac.rng,
            );
        }
        if tok_br == 2 {
            dc_tok = rav1d_msac_decode_hi_tok(&mut ts_c.msac, &mut hi_cdf[0]) as c_uint;
            if dbg {
                println!(
                    "Post-dc_hi_tok[{}][{}][0][{}]: r={}",
                    cmp::min(t_dim.ctx, 3),
                    chroma,
                    dc_tok,
                    ts_c.msac.rng,
                );
            }
        }
        cursor = 0;
    }

    // residual and sign
    let dq = match ts.dq.get() {
        TileStateRef::Frame => &f.dq,
        TileStateRef::Local => &ts.dqmem,
    };
    let dq_tbl = &dq[b.seg_id.get()][plane];
    let qm_tbl = if *txtp < IDTX {
        f.qm[tx as usize][plane]
    } else {
        None
    };
    let dq_shift = cmp::max(0, t_dim.ctx as c_int - 2);
    let mut cul_level: c_uint;
    let dc_sign_level: c_uint;

    if dc_tok == 0 {
        cul_level = 0;
        dc_sign_level = 1 << 6;
    } else {
        dc_sign_ctx = get_dc_sign_ctx(t_dim, a_buf, a_off, l_buf, l_off) as c_int;
        let dc_sign_cdf = &mut ts_c.cdf.m.dc_sign[chroma][dc_sign_ctx as usize];
        dc_sign = rav1d_msac_decode_bool_adapt(&mut ts_c.msac, dc_sign_cdf) as c_int;
        if dbg {
            println!(
                "Post-dc_sign[{}][{}][{}]: r={}",
                chroma, dc_sign_ctx, dc_sign, ts_c.msac.rng,
            );
        }

        dc_dq = dq_tbl[0].get() as c_int;
        dc_sign_level = (dc_sign - 1 & 2 << 6) as c_uint;

        if let Some(qm_tbl) = qm_tbl {
            dc_dq = dc_dq * qm_tbl[0] as c_int + 16 >> 5;
        }
        if dc_tok == 15 {
            dc_tok = (read_golomb(&mut ts_c.msac)).wrapping_add(15);
            if dbg {
                println!(
                    "Post-dc_residual[{}->{}]: r={}",
                    dc_tok.wrapping_sub(15),
                    dc_tok,
                    ts_c.msac.rng,
                );
            }

            dc_tok &= 0xfffff;
            dc_dq = (((dc_dq as c_uint).wrapping_mul(dc_tok as c_uint) & 0xffffff) >> dq_shift)
                as c_int;
        } else {
            dc_dq = ((dc_dq as c_uint).wrapping_mul(dc_tok as c_uint) >> dq_shift) as c_int;
            debug_assert!(
                qm_tbl.is_some()
                    || dc_dq <= (!(!127u32 << f.cur.p.bpc)) as i32
            ); // rav1g: as in dav1d (see `coef_tokens.rs`).
        }
        cul_level = dc_tok;
        put_dc(dc_dq.wrapping_sub(dc_sign) ^ dc_sign.wrapping_neg());
    }
    if cursor != 0 {
        let quantizer = AcQuantizer {
            dq: dq_tbl[1].get().into(),
            shift: dq_shift as u8,
            matrix: qm_tbl,
        };
        // SAFETY: the sink's buffer has room for the coefficients up to `eob` (`ParseSink::txb`).
        cul_level = cul_level.wrapping_add(unsafe {
            block_signs(&mut ts_c.msac, tokens, cursor, tx, &quantizer, dst)
        });
    }

    // context
    *res_ctx = (cmp::min(cul_level, 63) | dc_sign_level) as u8;

    Ok(eob as i32)
}

#[inline(always)]
fn fill_txtp_map(txtp_map: &mut [TxfmType; 32 * 32], bx4: usize, by4: usize, txw: usize, txh: usize, txtp: TxfmType) {
    let mut row = by4;
    let end = by4 + txh;
    while row < end {
        let row_slice: &mut [u8; 32] = (&mut txtp_map[row * 32..(row + 1) * 32]).try_into().unwrap();
        fill_ctx(row_slice, bx4, txw, txtp);
        row += 1;
    }
}

fn read_coef_tree(
    c: &Rav1dContext,
    f: &Rav1dFrameData,
    ts: usize,
    tokens: &mut TokenScratch,
    a_lcoef: &mut [u8],
    a_base: usize,
    l_lcoef: &mut [u8],
    txtp_map: &mut [TxfmType; 32 * 32],
    ts_c: &mut Rav1dTileStateContext,
    bs: BlockSize,
    b: &Av1Block,
    ytx: TxfmSize,
    depth: usize,
    tx_split: [u16; 2],
    bx: c_int,
    by: c_int,
    x_off: c_int,
    y_off: c_int,
    has_chroma: bool,
) -> Result<(), ()> {
    let t_dim = &DAV1D_TXFM_DIMENSIONS[ytx as usize];
    let txw = t_dim.w;
    let txh = t_dim.h;

    // `y_off` can be larger than 3 since lossless blocks
    // use `TX_4X4` but can't be splitted.
    // Avoids an undefined left shift.
    if depth < 2 && tx_split[depth] != 0 && tx_split[depth] & 1 << y_off * 4 + x_off != 0 {
        let sub = t_dim.sub;
        let sub_t_dim = &DAV1D_TXFM_DIMENSIONS[sub as usize];
        let txsw = sub_t_dim.w as c_int;
        let txsh = sub_t_dim.h as c_int;

        read_coef_tree(
            c, f, ts, tokens, a_lcoef, a_base, l_lcoef, txtp_map, ts_c, bs, b, sub, depth + 1,
            tx_split, bx, by, x_off * 2, y_off * 2, has_chroma,
        )?;
        if txw >= txh && bx + txsw < f.bw {
            read_coef_tree(
                c, f, ts, tokens, a_lcoef, a_base, l_lcoef, txtp_map, ts_c, bs, b, sub, depth + 1,
                tx_split, bx + txsw, by, x_off * 2 + 1, y_off * 2, has_chroma,
            )?;
        }
        if txh >= txw && by + txsh < f.bh {
            read_coef_tree(
                c, f, ts, tokens, a_lcoef, a_base, l_lcoef, txtp_map, ts_c, bs, b, sub, depth + 1,
                tx_split, bx, by + txsh, x_off * 2, y_off * 2 + 1, has_chroma,
            )?;
            if txw >= txh && bx + txsw < f.bw {
                read_coef_tree(
                    c, f, ts, tokens, a_lcoef, a_base, l_lcoef, txtp_map, ts_c, bs, b, sub,
                    depth + 1, tx_split, bx + txsw, by + txsh, x_off * 2 + 1, y_off * 2 + 1,
                    has_chroma,
                )?;
            }
        }
    } else {
        let bx4 = bx as usize & 31;
        let by4 = by as usize & 31;
        let a_off = bx4 - a_base;
        let mut txtp = DCT_DCT;
        let mut cf_ctx = 0;

        // rav1g: the parse of upstream's first pass; the coefficients go to the sink.
        let eob = decode_coefs(
            c,
            (bx, by),
            f,
            ts,
            ts_c,
            debug_block_info!(f, Bxy { x: bx, y: by }),
            tokens,
            a_lcoef,
            a_off,
            l_lcoef,
            by4,
            ytx,
            bs,
            b,
            0,
            &mut txtp,
            &mut cf_ctx,
        )?;
        if debug_block_info!(f, Bxy { x: bx, y: by }) {
            println!(
                "Post-y-cf-blk[tx={:?},txtp={},eob={}]: r={}",
                ytx, txtp, eob, ts_c.msac.rng,
            );
        }
        fill_ctx_clamped(l_lcoef, by4, txh as usize, f.bh - by, cf_ctx);
        fill_ctx_clamped(a_lcoef, a_off, txw as usize, f.bw - bx, cf_ctx);
        if has_chroma {
            fill_txtp_map(txtp_map, bx4, by4, txw as usize, txh as usize, txtp);
        }
    };
    Ok(())
}

pub(crate) fn rav1d_read_coef_blocks(
    c: &Rav1dContext,
    f: &Rav1dFrameData,
    t: &mut Rav1dTaskContext,
    ts_c: &mut Rav1dTileStateContext,
    bs: BlockSize,
    b: &Av1Block,
) -> Result<(), ()> {
    let ss_ver = (f.cur.p.layout == Rav1dPixelLayout::I420) as u8;
    let ss_hor = (f.cur.p.layout != Rav1dPixelLayout::I444) as u8;
    let bx_base = t.b.x;
    let by_base = t.b.y;
    let bx4 = bx_base as usize & 31;
    let by4 = by_base as usize & 31;
    let cbx4 = bx4 >> ss_hor;
    let cby4 = by4 >> ss_ver;
    let b_dim = bs.dimensions();
    let bw4 = b_dim[0];
    let bh4 = b_dim[1];
    let cbw4 = bw4 + ss_hor >> ss_hor;
    let cbh4 = bh4 + ss_ver >> ss_ver;
    let has_chroma = f.cur.p.layout != Rav1dPixelLayout::I400
        && (bw4 > ss_hor || bx_base & 1 != 0)
        && (bh4 > ss_ver || by_base & 1 != 0);

    // Borrow only this superblock's disjoint range of `f.a[t.a]` (16 luma / 8 or 16 chroma units
    // for 64x64 superblocks, where two adjacent tile columns share one 128x128 `BlockContext`).
    let sb_l_len = if f.seq_hdr.as_ref().unwrap().sb128 != 0 { 32 } else { 16 };
    let sb_l_base = bx4 & !(sb_l_len - 1);
    let sb_c_len = sb_l_len >> ss_hor;
    let sb_c_base = cbx4 & !(sb_c_len - 1);

    let mut a_lcoef_guard = f.a[t.a].lcoef.index_mut(sb_l_base..sb_l_base + sb_l_len);
    let a_lcoef: &mut [u8] = &mut *a_lcoef_guard;
    let l_lcoef: &mut [u8] = &mut t.l.lcoef.get_mut().0;

    if b.skip != 0 {
        fill_ctx(l_lcoef, by4, bh4 as usize, 0x40);
        fill_ctx(a_lcoef, bx4 - sb_l_base, bw4 as usize, 0x40);
        if has_chroma {
            for pl in 0..2 {
                let mut a_ccoef_guard = f.a[t.a].ccoef[pl].index_mut(sb_c_base..sb_c_base + sb_c_len);
                let a_ccoef: &mut [u8] = &mut *a_ccoef_guard;
                let l_ccoef: &mut [u8] = &mut t.l.ccoef[pl].get_mut().0;
                fill_ctx(l_ccoef, cby4, cbh4 as usize, 0x40);
                fill_ctx(a_ccoef, cbx4 - sb_c_base, cbw4 as usize, 0x40);
            }
        }
        return Ok(());
    }

    let w4 = cmp::min(bw4 as c_int, f.bw - bx_base) as u8;
    let h4 = cmp::min(bh4 as c_int, f.bh - by_base) as u8;
    let cw4 = w4 + ss_hor >> ss_hor;
    let ch4 = h4 + ss_ver >> ss_ver;
    assert!(b.skip == 0);
    let uv_t_dim = &DAV1D_TXFM_DIMENSIONS[b.uvtx as usize];
    let t_dim = &DAV1D_TXFM_DIMENSIONS[match &b.ii {
        Av1BlockIntraInter::Intra(intra) => intra.tx,
        Av1BlockIntraInter::Inter(inter) => inter.max_ytx,
    } as usize];
    let is_inter = matches!(b.ii, Av1BlockIntraInter::Inter(_));
    let ts = t.ts;

    let mut init_y = 0u8;
    while init_y < h4 {
        let sub_h4 = cmp::min(h4, 16 + init_y);
        let mut init_x = 0u8;
        while init_x < w4 {
            let sub_w4 = cmp::min(w4, init_x + 16);
            match &b.ii {
                Av1BlockIntraInter::Inter(inter) => {
                    let tx_split = [inter.tx_split0 as u16, inter.tx_split1];
                    let no_split = tx_split[0] == 0;
                    let mut y_off = (init_y != 0) as c_int;
                    let mut y = init_y;
                    while y < sub_h4 {
                        let mut x_off = (init_x != 0) as c_int;
                        let mut x = init_x;
                        let by = by_base + y as c_int;
                        while x < sub_w4 {
                            let bx = bx_base + x as c_int;
                            if no_split {
                                let mut txtp = DCT_DCT;
                                let mut cf_ctx = 0;
                                let a_off = (bx4 + x as usize) - sb_l_base;
                                let l_off = by4 + y as usize;
                                let eob = decode_coefs(
                                    c,
                                    (bx, by),
                                    f,
                                    ts,
                                    ts_c,
                                    debug_block_info!(f, Bxy { x: bx, y: by }),
                                    &mut t.tokens,
                                    a_lcoef,
                                    a_off,
                                    l_lcoef,
                                    l_off,
                                    inter.max_ytx,
                                    bs,
                                    b,
                                    0,
                                    &mut txtp,
                                    &mut cf_ctx,
                                )?;
                                if debug_block_info!(f, Bxy { x: bx, y: by }) {
                                    println!(
                                        "Post-y-cf-blk[tx={:?},txtp={},eob={}]: r={}",
                                        inter.max_ytx, txtp, eob, ts_c.msac.rng,
                                    );
                                }
                                fill_ctx_clamped(l_lcoef, l_off, t_dim.h as usize, f.bh - by, cf_ctx);
                                fill_ctx_clamped(a_lcoef, a_off, t_dim.w as usize, f.bw - bx, cf_ctx);
                                if has_chroma {
                                    fill_txtp_map(
                                        &mut t.scratch.txtp_map,
                                        bx4 + x as usize,
                                        l_off,
                                        t_dim.w as usize,
                                        t_dim.h as usize,
                                        txtp,
                                    );
                                }
                            } else {
                                read_coef_tree(
                                    c,
                                    f,
                                    ts,
                                    &mut t.tokens,
                                    a_lcoef,
                                    sb_l_base,
                                    l_lcoef,
                                    &mut t.scratch.txtp_map,
                                    ts_c,
                                    bs,
                                    b,
                                    inter.max_ytx,
                                    0,
                                    tx_split,
                                    bx,
                                    by,
                                    x_off,
                                    y_off,
                                    has_chroma,
                                )?;
                            }
                            x += t_dim.w;
                            x_off += 1;
                        }
                        y += t_dim.h;
                        y_off += 1;
                    }
                }
                Av1BlockIntraInter::Intra(intra) => {
                    let mut y = init_y;
                    while y < sub_h4 {
                        let mut x = init_x;
                        let by = by_base + y as c_int;
                        let l_off = by4 + y as usize;
                        while x < sub_w4 {
                            let bx = bx_base + x as c_int;
                            let a_off = (bx4 + x as usize) - sb_l_base;
                            let mut cf_ctx = 0x40;
                            let mut txtp = DCT_DCT;
                            let eob = decode_coefs(
                                c,
                                (bx, by),
                                f,
                                ts,
                                ts_c,
                                debug_block_info!(f, Bxy { x: bx, y: by }),
                                &mut t.tokens,
                                a_lcoef,
                                a_off,
                                l_lcoef,
                                l_off,
                                intra.tx,
                                bs,
                                b,
                                0,
                                &mut txtp,
                                &mut cf_ctx,
                            )?;
                            if debug_block_info!(f, Bxy { x: bx, y: by }) {
                                println!(
                                    "Post-y-cf-blk[tx={:?},txtp={},eob={}]: r={}",
                                    intra.tx, txtp, eob, ts_c.msac.rng,
                                );
                            }
                            fill_ctx_clamped(l_lcoef, l_off, t_dim.h as usize, f.bh - by, cf_ctx);
                            fill_ctx_clamped(a_lcoef, a_off, t_dim.w as usize, f.bw - bx, cf_ctx);
                            x += t_dim.w;
                        }
                        y += t_dim.h;
                    }
                }
            }

            if has_chroma {
                let sub_ch4 = cmp::min(ch4, init_y + 16 >> ss_ver);
                let sub_cw4 = cmp::min(cw4, init_x + 16 >> ss_hor);
                let mut pl = 0;
                while pl < 2 {
                    let mut a_ccoef_guard = f.a[t.a].ccoef[pl].index_mut(sb_c_base..sb_c_base + sb_c_len);
                    let a_ccoef: &mut [u8] = &mut *a_ccoef_guard;
                    let l_ccoef: &mut [u8] = &mut t.l.ccoef[pl].get_mut().0;
                    let mut y = init_y >> ss_ver;
                    while y < sub_ch4 {
                        let mut x = init_x >> ss_hor;
                        let by = by_base + ((y as c_int) << ss_ver);
                        let l_off = cby4 + y as usize;
                        while x < sub_cw4 {
                            let bx = bx_base + ((x as c_int) << ss_hor);
                            let a_off = (cbx4 + x as usize) - sb_c_base;
                            let mut cf_ctx = 0x40;
                            let mut txtp = if is_inter {
                                t.scratch.txtp_map
                                    [(by4 + ((y as usize) << ss_ver)) * 32
                                        + bx4
                                        + ((x as usize) << ss_hor)]
                            } else {
                                DCT_DCT
                            };
                            let eob = decode_coefs(
                                c,
                                (bx >> ss_hor, by >> ss_ver),
                                f,
                                ts,
                                ts_c,
                                debug_block_info!(f, Bxy { x: bx, y: by }),
                                &mut t.tokens,
                                a_ccoef,
                                a_off,
                                l_ccoef,
                                l_off,
                                b.uvtx,
                                bs,
                                b,
                                1 + pl,
                                &mut txtp,
                                &mut cf_ctx,
                            )?;
                            if debug_block_info!(f, Bxy { x: bx, y: by }) {
                                println!(
                                    "Post-uv-cf-blk[pl={},tx={:?},txtp={},eob={}]: r={}",
                                    pl, b.uvtx, txtp, eob, ts_c.msac.rng,
                                );
                            }
                            fill_ctx_clamped(
                                l_ccoef,
                                l_off,
                                uv_t_dim.h as usize,
                                (f.bh - by + ss_ver as c_int) >> ss_ver,
                                cf_ctx,
                            );
                            fill_ctx_clamped(
                                a_ccoef,
                                a_off,
                                uv_t_dim.w as usize,
                                (f.bw - bx + ss_hor as c_int) >> ss_hor,
                                cf_ctx,
                            );
                            x += uv_t_dim.w;
                        }
                        y += uv_t_dim.h;
                    }
                    pl += 1;
                }
            }
            init_x += 16;
        }
        init_y += 16;
    }
    Ok(())
}

pub(crate) fn rav1d_copy_pal_block_y<BD: BitDepth>(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    bx4: usize,
    by4: usize,
    bw4: usize,
    bh4: usize,
) {
    // rav1g: the colours are the task's; `f.frame_thread.pal` of upstream is not here.
    let _ = f;
    let pal = &t.scratch.pal_colors.buf::<BD>()[0];
    let al_pal = t.al_pal.select_mut::<BD>();
    for al_pal in &mut al_pal[0][bx4..][..bw4] {
        al_pal[0] = *pal;
    }
    for al_pal in &mut al_pal[1][by4..][..bh4] {
        al_pal[0] = *pal;
    }
}

pub(crate) fn rav1d_copy_pal_block_uv<BD: BitDepth>(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    bx4: usize,
    by4: usize,
    bw4: usize,
    bh4: usize,
) {
    let _ = f;
    let pal = t.scratch.pal_colors.buf::<BD>();
    // see aomedia bug 2183 for why we use luma coordinates here
    let al_pal = t.al_pal.select_mut::<BD>();
    for pl in 1..3 {
        for x in 0..bw4 {
            al_pal[0][bx4 + x][pl] = pal[pl];
        }
        for y in 0..bh4 {
            al_pal[1][by4 + y][pl] = pal[pl];
        }
    }
}

/// Return `pal_sz`.
pub(crate) fn rav1d_read_pal_plane<BD: BitDepth>(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    ts_c: &mut Rav1dTileStateContext,
    pl: bool,
    sz_ctx: u8,
    bx4: usize,
    by4: usize,
) -> u8 {
    let pli = pl as usize;
    let not_pl = !pl as u16;

    let pal_sz_u8 = rav1d_msac_decode_symbol_adapt8(
        &mut ts_c.msac,
        &mut ts_c.cdf.m.pal_sz[pli][sz_ctx as usize],
        6,
    ) + 2;
    let pal_sz = pal_sz_u8 as usize;
    let mut cache = [0.as_::<BD::Pixel>(); 16];
    let mut used_cache = [0.as_::<BD::Pixel>(); 8];
    let mut l_cache = if pl {
        t.pal_sz_uv[1][by4]
    } else {
        *t.l.pal_sz.index(by4)
    };
    let mut n_cache = 0;
    // don't reuse above palette outside SB64 boundaries
    let mut a_cache = if by4 & 15 != 0 {
        if pl {
            t.pal_sz_uv[0][bx4]
        } else {
            *f.a[t.a].pal_sz.index(bx4)
        }
    } else {
        0
    };
    let [a, l] = t.al_pal.select_mut::<BD>();
    let mut l = &l[by4][pli][..];
    let mut a = &a[bx4][pli][..];

    // fill/sort cache
    // TODO: This logic could be replaced with `itertools`' `.merge` and `.dedup`, which would elide bounds checks.
    while l_cache != 0 && a_cache != 0 {
        if l[0] < a[0] {
            if n_cache == 0 || cache[n_cache - 1] != l[0] {
                cache[n_cache] = l[0];
                n_cache += 1;
            }
            l = &l[1..];
            l_cache -= 1;
        } else {
            if a[0] == l[0] {
                l = &l[1..];
                l_cache -= 1;
            }
            if n_cache == 0 || cache[n_cache - 1] != a[0] {
                cache[n_cache] = a[0];
                n_cache += 1;
            }
            a = &a[1..];
            a_cache -= 1;
        }
    }
    if l_cache != 0 {
        loop {
            if n_cache == 0 || cache[n_cache - 1] != l[0] {
                cache[n_cache] = l[0];
                n_cache += 1;
            }
            l = &l[1..];
            l_cache -= 1;
            if !(l_cache > 0) {
                break;
            }
        }
    } else if a_cache != 0 {
        loop {
            if n_cache == 0 || cache[n_cache - 1] != a[0] {
                cache[n_cache] = a[0];
                n_cache += 1;
            }
            a = &a[1..];
            a_cache -= 1;
            if !(a_cache > 0) {
                break;
            }
        }
    }
    let cache = &cache[..n_cache];

    // find reused cache entries
    // TODO: Bounds checks could be elided with more complex iterators.
    let mut i = 0;
    for cache in cache {
        if !(i < pal_sz) {
            break;
        }
        if rav1d_msac_decode_bool_equi(&mut ts_c.msac) {
            used_cache[i] = *cache;
            i += 1;
        }
    }
    let used_cache = &used_cache[..i];

    // parse new entries
    let pal = &mut t.scratch.pal_colors.buf_mut::<BD>()[pli];
    let pal = &mut pal[..pal_sz];
    if i < pal.len() {
        let mut prev = rav1d_msac_decode_bools(&mut ts_c.msac, f.cur.p.bpc) as u16;
        pal[i] = prev.as_::<BD::Pixel>();
        i += 1;

        if i < pal.len() {
            let mut bits = f.cur.p.bpc + rav1d_msac_decode_bools(&mut ts_c.msac, 2) as u8 - 3;
            let max = (1 << f.cur.p.bpc) - 1;

            loop {
                let delta = rav1d_msac_decode_bools(&mut ts_c.msac, bits) as u16;
                prev = cmp::min(prev + delta + not_pl, max);
                pal[i] = prev.as_::<BD::Pixel>();
                i += 1;
                if prev + not_pl >= max {
                    pal[i..].fill(max.as_::<BD::Pixel>());
                    break;
                } else {
                    bits = cmp::min(bits, 1 + ulog2((max - prev - not_pl) as u32) as u8);
                    if !(i < pal.len()) {
                        break;
                    }
                }
            }
        }

        // merge cache+new entries
        let mut n = 0;
        let mut m = used_cache.len();
        for i in 0..pal.len() {
            if n < used_cache.len() && (m >= pal.len() || used_cache[n] <= pal[m]) {
                pal[i] = used_cache[n];
                n += 1;
            } else {
                pal[i] = pal[m];
                m += 1;
            }
        }
    } else {
        pal[..used_cache.len()].copy_from_slice(&used_cache);
    }

    if debug_block_info!(f, t.b) {
        print!(
            "Post-pal[pl={},sz={},cache_size={},used_cache={}]: r={}, cache=",
            pli,
            pal_sz,
            cache.len(),
            used_cache.len(),
            ts_c.msac.rng
        );
        for (n, cache) in cache.iter().enumerate() {
            print!(
                "{}{:02x}",
                if n != 0 { ' ' } else { '[' },
                (*cache).as_::<c_int>()
            );
        }
        print!("{}, pal=", if cache.len() != 0 { "]" } else { "[]" });
        for (n, pal) in pal.iter().enumerate() {
            print!(
                "{}{:02x}",
                if n != 0 { ' ' } else { '[' },
                (*pal).as_::<c_int>()
            );
        }
        println!("]");
    }

    pal_sz_u8
}

/// Return `pal_sz[1]`.
pub(crate) fn rav1d_read_pal_uv<BD: BitDepth>(
    t: &mut Rav1dTaskContext,
    f: &Rav1dFrameData,
    ts_c: &mut Rav1dTileStateContext,
    sz_ctx: u8,
    bx4: usize,
    by4: usize,
) -> u8 {
    let pal_sz = rav1d_read_pal_plane::<BD>(t, f, ts_c, true, sz_ctx, bx4, by4);

    // V pal coding
    let pal = &mut t.scratch.pal_colors.buf_mut::<BD>()[2];
    let pal = &mut pal[..pal_sz as usize];
    if rav1d_msac_decode_bool_equi(&mut ts_c.msac) {
        let bits = f.cur.p.bpc + rav1d_msac_decode_bools(&mut ts_c.msac, 2) as u8 - 4;
        let mut prev = rav1d_msac_decode_bools(&mut ts_c.msac, f.cur.p.bpc) as u16;
        pal[0] = prev.as_::<BD::Pixel>();
        let max = (1 << f.cur.p.bpc) - 1;
        for pal in &mut pal[1..] {
            let mut delta = rav1d_msac_decode_bools(&mut ts_c.msac, bits) as i16;
            if delta != 0 && rav1d_msac_decode_bool_equi(&mut ts_c.msac) {
                delta = -delta;
            }
            prev = (prev as i16 + delta) as u16 & max;
            *pal = prev.as_::<BD::Pixel>();
        }
    } else {
        pal.fill_with(|| rav1d_msac_decode_bools(&mut ts_c.msac, f.cur.p.bpc).as_::<BD::Pixel>());
    }
    if debug_block_info!(f, t.b) {
        print!("Post-pal[pl=2]: r={} ", ts_c.msac.rng);
        for (n, pal) in pal.iter().enumerate() {
            print!(
                "{}{:02x}",
                if n != 0 { ' ' } else { '[' },
                (*pal).as_::<c_int>()
            );
        }
        println!("]");
    }

    pal_sz
}
