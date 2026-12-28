//! The loops of [`super`] against the text of the specification (AV1 5.11.39, 8.3.2, 7.12.3), with
//! random data and random CDFs: every transform size and class, every length of a block, and the
//! end of the data.

use super::*;
use crate::c_arc::CArc;
use crate::c_box::CRef;
use crate::cpu::CpuFlags;
use crate::msac::Rav1dMsacDSPContext;
use crate::tables::{DAV1D_LO_CTX_OFFSETS, DAV1D_TXFM_DIMENSIONS};

const COUNT: usize = 19;
/// `COEFF_BASE_RANGE + NUM_BASE_LEVELS`
const LARGEST: u32 = 14;
const UNTOUCHED: i32 = i32::MIN;

struct Random(u64);

impl Random {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as usize % end
    }

    /// Small numbers more often than large ones.
    fn skewed(&mut self, end: usize) -> usize {
        let end = self.below(end) + 1;
        self.below(end)
    }

    /// A CDF of `symbols` values: 32768 times the probability to be above each but the last, and
    /// the counter. No probability is 0: none of the defaults is, the adaptation does not get
    /// there, and the assembly's adaptation is wrong for it.
    fn cdf(&mut self, symbols: usize) -> Cdf4 {
        let mut cdf = [0; 4];
        let limit = [32767, 8191, 1023][self.below(3)];
        for i in 0..symbols - 1 {
            cdf[i] = 1 + self.below(limit) as u16;
        }
        if self.below(3) == 0 {
            for p in &mut cdf[..symbols - 1] {
                *p = 32768 - *p;
            }
        }
        cdf[..symbols - 1].sort_unstable_by(|a, b| b.cmp(a));
        cdf[symbols - 1] = self.below(33) as u16;
        cdf
    }
}

#[derive(Clone, PartialEq, Debug)]
struct Cdfs {
    eob_base: [Cdf4; 4],
    base_2d: [Cdf4; 26],
    base_1d: [Cdf4; 15],
    br: [Cdf4; 21],
}

struct Block {
    tx: TxfmSize,
    class: TxClass,
    /// The last place in the scan (`eob - 1` of the specification).
    last: usize,
    /// As coded: 64 is 32 (`Adjusted_Tx_Size`).
    width: usize,
    height: usize,
    /// Square, wide, tall: which `Coeff_Base_Ctx_Offset`.
    shape: usize,
}

/// `Quant` by row and column, with room for the neighbours of the last ones.
type Quant = [[u32; 36]; 36];

impl Block {
    fn new(random: &mut Random, tx: usize, class: TxClass) -> Option<Self> {
        let tx = TxfmSize::from_repr(tx).unwrap();
        let size = &DAV1D_TXFM_DIMENSIONS[tx as usize];
        let (width, height) = (4 * usize::from(size.w), 4 * usize::from(size.h));
        // The set of transforms with a side of 32 or 64 has no class but 2D (5.11.48).
        if class != TxClass::TwoD && width.max(height) > 16 {
            return None;
        }
        let shape = if width == height {
            0
        } else {
            1 + usize::from(width < height)
        };
        let (width, height) = (width.min(32), height.min(32));
        let largest = width * height - 1;
        Some(Self {
            tx,
            class,
            last: match random.below(16) {
                0 => largest,
                _ => 1 + random.skewed(largest),
            },
            width,
            height,
            shape,
        })
    }

    /// Row and column of a place in the scan (`get_scan`, 5.11.41): the scans of the crate go down
    /// the columns.
    fn position(&self, place: usize) -> (usize, usize) {
        match self.class {
            TxClass::TwoD => {
                let rc = usize::from(DAV1D_SCANS[self.tx as usize][place].get());
                (rc % self.height, rc / self.height)
            }
            TxClass::H => (place % self.height, place / self.height),
            TxClass::V => (place / self.width, place % self.width),
        }
    }

    /// `get_coeff_base_ctx`
    fn base_ctx(&self, quant: &Quant, (row, col): (usize, usize)) -> usize {
        let neighbours = match self.class {
            TxClass::TwoD => [(0, 1), (1, 0), (1, 1), (0, 2), (2, 0)],
            TxClass::H => [(0, 1), (1, 0), (0, 2), (0, 3), (0, 4)],
            TxClass::V => [(0, 1), (1, 0), (2, 0), (3, 0), (4, 0)],
        };
        let mag: u32 = neighbours
            .iter()
            .map(|(r, c)| quant[row + r][col + c].min(3))
            .sum();
        let ctx = ((mag + 1) >> 1).min(4) as usize;
        match self.class {
            TxClass::TwoD if row == 0 && col == 0 => 0,
            TxClass::TwoD => {
                ctx + usize::from(DAV1D_LO_CTX_OFFSETS[self.shape][row.min(4)][col.min(4)])
            }
            TxClass::H => ctx + [0, 5, 10][col.min(2)],
            TxClass::V => ctx + [0, 5, 10][row.min(2)],
        }
    }

    /// The context of `coeff_br`.
    fn br_ctx(&self, quant: &Quant, (row, col): (usize, usize)) -> usize {
        let neighbours = match self.class {
            TxClass::TwoD => [(0, 1), (1, 0), (1, 1)],
            TxClass::H => [(0, 1), (1, 0), (0, 2)],
            TxClass::V => [(0, 1), (1, 0), (2, 0)],
        };
        let mag: u32 = neighbours
            .iter()
            .map(|(r, c)| quant[row + r][col + c].min(LARGEST + 1))
            .sum();
        let mag = ((mag + 1) >> 1).min(6) as usize;
        let near = match self.class {
            TxClass::TwoD => row < 2 && col < 2,
            TxClass::H => col == 0,
            TxClass::V => row == 0,
        };
        match (row, col) {
            (0, 0) => mag,
            _ if near => mag + 7,
            _ => mag + 14,
        }
    }

    /// The levels of the block by their place in the scan (the first loop of `coeffs`).
    fn levels(&self, msac: &mut MsacContext, cdfs: &mut Cdfs) -> Vec<u32> {
        let mut quant: Quant = [[0; 36]; 36];
        let mut levels = vec![0; self.last + 1];
        for place in (0..=self.last).rev() {
            let position = self.position(place);
            let mut level = if place == self.last {
                let size = self.width * self.height;
                let ctx = if place <= size / 8 {
                    1
                } else if place <= size / 4 {
                    2
                } else {
                    3
                };
                1 + rav1d_msac_decode_symbol_adapt4(msac, &mut cdfs.eob_base[ctx], 2)
            } else {
                let ctx = self.base_ctx(&quant, position);
                let cdf = if self.class == TxClass::TwoD {
                    &mut cdfs.base_2d[ctx]
                } else {
                    &mut cdfs.base_1d[ctx]
                };
                rav1d_msac_decode_symbol_adapt4(msac, cdf, 3)
            };
            if level > 2 {
                let ctx = self.br_ctx(&quant, position);
                for _ in 0..4 {
                    let more = rav1d_msac_decode_symbol_adapt4(msac, &mut cdfs.br[ctx], 3);
                    level += more;
                    if more < 3 {
                        break;
                    }
                }
            }
            quant[position.0][position.1] = level.into();
            levels[place] = level.into();
        }
        levels
    }
}

/// The AC coefficients of `levels` (the second loop of `coeffs`, and 7.12.3), and the sum of their
/// levels.
fn coefficients(
    msac: &mut MsacContext,
    block: &Block,
    levels: &[u32],
    quantizer: &AcQuantizer,
) -> (Vec<i32>, u32) {
    let mut coefficients = vec![UNTOUCHED; levels.len()];
    let mut sum = 0u32;
    for place in 1..levels.len() {
        let mut level = levels[place];
        if level == 0 {
            continue;
        }
        let sign = rav1d_msac_decode_bool_equi(msac);
        if level > LARGEST {
            level = read_golomb(msac).wrapping_add(1 + LARGEST) & 0xfffff;
        }
        sum = sum.wrapping_add(level);
        let mut dq = u64::from(quantizer.dq);
        if let Some(matrix) = quantizer.matrix {
            let (row, col) = block.position(place);
            dq = (dq * u64::from(matrix[col * block.height + row]) + 16) >> 5;
        }
        let value = ((dq * u64::from(level) & 0xffffff) >> quantizer.shift) as i32;
        coefficients[place] = if sign { -value } else { value };
    }
    (coefficients, sum)
}

fn msac(data: &[u8], keep_cdfs: bool, dsp: &Rav1dMsacDSPContext) -> MsacContext {
    let data = CArc::wrap(CRef::Box(Box::from(data))).unwrap();
    MsacContext::new(data, keep_cdfs, dsp)
}

/// The state of the symbol decoder. The Rust functions, which the crate has where there is no
/// assembly, read the data in other portions.
fn state(msac: &MsacContext) -> (usize, u32, i32, usize) {
    if cfg!(feature = "asm") {
        (msac.dif, msac.rng, msac.cnt, msac.buf_index())
    } else {
        (msac.dif >> MsacWindow::SHIFT, msac.rng, 0, 0)
    }
}

fn the_loops_read_what_the_specification_says(dsp: &Rav1dMsacDSPContext) -> usize {
    let mut random = Random(0x1223);
    let mut scratch = Box::new(TokenScratch::new());
    let matrix: Vec<u8> = (0..1024).map(|_| random.below(256) as u8).collect();
    let (rounds, mut blocks) = (if cfg!(miri) { 1 } else { 60 }, 0);
    for round in 0..rounds * COUNT * 3 {
        let class = [TxClass::TwoD, TxClass::H, TxClass::V][round % 3];
        let data: Vec<u8> = match random.below(8) {
            0 => vec![[0, 0xff][random.below(2)]; random.below(300)],
            _ => (0..random.skewed(3000))
                .map(|_| random.below(256) as u8)
                .collect(),
        };
        let keep_cdfs = random.below(4) == 0;
        let mut expected = msac(&data, keep_cdfs, dsp);
        let mut here = msac(&data, keep_cdfs, dsp);
        let mut cdfs = Cdfs {
            eob_base: std::array::from_fn(|_| random.cdf(3)),
            base_2d: std::array::from_fn(|_| random.cdf(4)),
            base_1d: std::array::from_fn(|_| random.cdf(4)),
            br: std::array::from_fn(|_| random.cdf(4)),
        };
        let mut cdfs_here = cdfs.clone();
        // Up to the end of the data and a little further.
        for _ in 0..40 {
            let Some(block) = Block::new(&mut random, round / 3 % COUNT, class) else {
                break;
            };
            blocks += 1;
            let what = format!(
                "round {round}, {:?} {:?}, last {}",
                block.tx, class as u8, block.last
            );
            let levels = block.levels(&mut expected, &mut cdfs);
            let Cdfs {
                eob_base,
                base_2d,
                base_1d,
                br,
            } = &mut cdfs_here;
            let base = if class == TxClass::TwoD {
                TokenBaseCdf::TwoD(base_2d)
            } else {
                TokenBaseCdf::OneD(base_1d)
            };
            let token_cdfs = TokenCdfs { eob_base, base, br };
            let (count, dc) = block_tokens(
                &mut here,
                token_cdfs,
                &mut scratch,
                block.tx,
                class,
                block.last as u16,
            );

            let found: Vec<_> = scratch.tokens[..count]
                .iter()
                .map(|t| (t.index.into(), t.level.into()))
                .collect();
            let list: Vec<_> = levels
                .iter()
                .copied()
                .enumerate()
                .skip(1)
                .rev()
                .filter(|&(_, level)| level != 0)
                .collect();
            assert_eq!(found, list, "{what}");
            assert_eq!(dc, levels[0], "{what}");
            assert_eq!(cdfs_here, cdfs, "{what}");
            assert_eq!(state(&here), state(&expected), "{what}");

            let quantizer = AcQuantizer {
                dq: 4 + random.below(29244) as u32,
                shift: random.below(3) as u8,
                matrix: (class == TxClass::TwoD && random.below(3) == 0).then_some(&matrix),
            };
            let (coefficients, sum) = coefficients(&mut expected, &block, &levels, &quantizer);
            let mut written = vec![UNTOUCHED; block.last + 1];
            // SAFETY: there is a place for every coefficient up to the last one.
            let sum_here = unsafe {
                block_signs(
                    &mut here,
                    &scratch,
                    count,
                    block.tx,
                    &quantizer,
                    written.as_mut_ptr(),
                )
            };
            assert_eq!((written, sum_here), (coefficients, sum), "{what}");
            assert_eq!(state(&here), state(&expected), "{what}");
        }
    }
    blocks
}

#[test]
fn the_loops_for_every_processor_read_what_the_specification_says() {
    let flags = CpuFlags::run_time_detect() - CpuFlags::AVX2;
    let dsp = Rav1dMsacDSPContext::new(flags);
    assert!(the_loops_read_what_the_specification_says(&dsp) > 100);
}

#[test]
fn the_loops_for_avx2_read_what_the_specification_says() {
    let flags = CpuFlags::run_time_detect();
    if flags.contains(CpuFlags::AVX2) {
        let dsp = Rav1dMsacDSPContext::new(flags);
        assert!(the_loops_read_what_the_specification_says(&dsp) > 100);
    }
}
