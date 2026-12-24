//! rav1g: the parse pass behind a sink. This file is not part of upstream rav1d.
//!
//! Upstream decodes a frame in two passes when it has more than one frame context: a parse pass that
//! stores blocks, coefficients and palette data, and a reconstruction pass. This copy has the parse pass
//! only. What it reads from the bitstream goes to a [`ParseSink`] of the application instead of
//! `f.frame_thread`: one call per block, per coded transform block (whose coefficients are written,
//! dequantised and in scan order, where the sink says), per palette plane and per superblock.
//!
//! A [`Parser`] is the decoder: [`Parser::send`] takes the bytes of a temporal unit and returns when the
//! frames in it are parsed.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::c_box::CRef;
use crate::include::dav1d::data::Rav1dData;
use crate::include::dav1d::dav1d::{Rav1dDecodeFrameType, Rav1dInloopFilterType, Rav1dSettings};
use crate::include::dav1d::headers::{
    Rav1dContentLightLevel, Rav1dFrameHeader, Rav1dMasteringDisplay, Rav1dSequenceHeader,
    Rav1dWarpedMotionParams,
};
use crate::in_range::InRange;
use crate::internal::Rav1dContext;
use crate::levels::{Av1Block, BlockSize, TxfmSize, TxfmType};
use crate::log::Rav1dLogger;
use crate::obu::{rav1d_end_data, rav1d_parse_obus};
use crate::parse_tasks::rav1d_context_broken;
use crate::{rav1d_close, rav1d_flush, rav1d_open};
pub use crate::error::Rav1dError;

/// The colour description of a sequence header as it is coded: `color_primaries`,
/// `transfer_characteristics` and `matrix_coefficients` of `color_config()`, each 2 ("unspecified")
/// in a header without a description. [`Rav1dSequenceHeader`] has the three as enums, in which a value
/// the enum has no name for (one the specification reserves) is "unspecified"; an application that
/// reports the code points wants them as they are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ParseColorCodes {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
}

impl Default for ParseColorCodes {
    /// The three "unspecified".
    fn default() -> Self {
        Self {
            primaries: 2,
            transfer: 2,
            matrix: 2,
        }
    }
}

/// The HDR metadata that goes with a frame: what upstream attaches to the frame's picture. A
/// metadata OBU of the type `METADATA_TYPE_HDR_CLL` or `METADATA_TYPE_HDR_MDCV` stays with the parser
/// from the OBU on, for every frame whose last tile group, or whose `show_existing_frame` header,
/// comes behind it, until another OBU of its type replaces it or a sequence header that differs from
/// the one before forgets both.
#[derive(Clone, Copy, Default)]
pub struct ParseHdrMetadata<'a> {
    pub content_light: Option<&'a Rav1dContentLightLevel>,
    pub mastering_display: Option<&'a Rav1dMasteringDisplay>,
}

/// The frame whose parse starts: its headers and its size in 4x4 units.
pub struct ParseFrame<'a> {
    pub seq_hdr: &'a Rav1dSequenceHeader,
    pub frame_hdr: &'a Rav1dFrameHeader,
    /// Width and height of the frame in 4x4 luma units (`mi_cols`, `mi_rows`).
    pub bw: i32,
    pub bh: i32,
    /// Bits a sample.
    pub bpc: u8,
    /// The frame is predicted with a warp from this reference under global motion
    /// (`gmv_warp_allowed`: the model is a warp and the reference is not scaled).
    pub gmv_warp_allowed: [u8; 7],
    /// The seven references: the scale of each in x and y (14 fractional bits; 0 for a reference of the
    /// frame's size) and the step that follows from it (`ScalableMotionParams`). Zero in an intra frame.
    pub ref_scale: [[i32; 2]; 7],
    pub ref_step: [[i32; 2]; 7],
    /// The bytes of the data that was sent ([`Parser::send`]) from the start of the OBU that completed
    /// the frame (its last tile group) to the end of the data.
    pub data_left: usize,
    /// The bytes of the frame's tile groups, without their headers: what its entropy decode reads.
    pub tile_bytes: usize,
    /// The HDR metadata of the frame.
    pub hdr: ParseHdrMetadata<'a>,
    /// The tiles of the frame are parsed by the worker threads (more than one thread): each tile's
    /// [`ParseSink::tile_finish`] comes behind its [`ParseSink::tile_end`], and a worker with nothing to
    /// parse asks the sink for work ([`ParseSink::idle_work`]).
    pub tile_tasks: bool,
    /// The eight reference slots as the parser has them before this frame (for a report of a frame
    /// that fails: RefValid, the frame of each slot).
    pub slots: [ParseSlot; 8],
}

/// A frame header with `show_existing_frame`: the frame in a reference slot is shown.
pub struct ParseShowExisting<'a> {
    /// The header that shows the frame: `existing_frame_idx` is the slot, `spatial_id` and
    /// `temporal_id` are those of its OBU.
    pub frame_hdr: &'a Rav1dFrameHeader,
    /// The frame in the slot is a key frame: every slot refers to it from here on.
    pub key: bool,
    /// As [`ParseFrame::data_left`], from the start of the OBU of this header.
    pub data_left: usize,
    /// The HDR metadata of the frame as it is shown: what the parser has at this header, not what
    /// the frame had when it was coded.
    pub hdr: ParseHdrMetadata<'a>,
}

/// A frame header whose frame is skipped: it names a reference slot that no frame has been decoded
/// into (RefValid of AV1 6.8.2 is 0: the decoder started at a random access point, AV1 7.6, or at a
/// frame that is none), or it comes before the first sequence header. Nothing of it is parsed further
/// or decoded, nothing is shown, and it is no error.
pub struct ParseSkip {
    /// The header comes before the first sequence header and cannot be read: nothing of it is known
    /// (the other fields are 0).
    pub no_sequence_header: bool,
    /// A `show_existing_frame` of such a slot (`existing_frame_idx`); otherwise a frame that names one
    /// among its references (`ref_frame_idx`, or all eight slots with `frame_refs_short_signaling`).
    pub show_existing_frame: bool,
    pub existing_frame_idx: u8,
    /// The frame would have been shown (`show_frame`; always for a `show_existing_frame`).
    pub show_frame: bool,
    /// The slots the frame would have refreshed: they hold no frame from here on, so that the frames
    /// that name them are skipped as well.
    pub refresh_frame_flags: u8,
    pub temporal_id: u8,
    pub spatial_id: u8,
}

/// A reference slot as the parser has it when a frame begins ([`ParseFrame::slots`]): for a report of
/// a frame that fails. Nothing of the parse reads it.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct ParseSlot {
    /// RefValid of the slot (AV1 6.8.2, 7.20).
    pub valid: bool,
    /// The slot has a frame (a picture handle of the parser).
    pub picture: bool,
    /// The frame of the slot: its order hint, its size (the upscaled width and the height) and, with
    /// more than one frame in parse, whether its parse has failed (its rows carry the error mark).
    pub order_hint: u8,
    pub width: u16,
    pub height: u16,
    pub failed: bool,
}

/// Why the parse of a frame ended with an error ([`ParseFailure`]). It names the check of the parser
/// that failed; nothing of the parse depends on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParseError {
    /// The symbol decoder of a tile read past the end of the tile's data (AV1 8.2.4: SymbolMaxBits
    /// below -14): the tile's data ends early or is damaged.
    SymbolOverread,
    /// The bits behind the symbols of a tile are not a 1 and zeros (AV1 8.2.4). Checked only with
    /// `strict_std_compliance`, which rav1g does not set.
    TrailingBits,
    /// An intra block copy vector points into the superblock in parse or behind it, and no move fixes
    /// it (AV1 6.10.25, `is_dv_valid`).
    IntrabcVector,
    /// A partition that a 4:2:2 frame does not allow (AV1 6.10.4).
    Partition422,
    /// The sink gave no place for the coefficients of a transform block ([`ParseSink::txb`] returned
    /// null): what the sink ran out of, it says itself.
    SinkNoRoom,
    /// A tile size (`tile_size_minus_1`, `TileSizeBytes`) asks for more bytes than the tile group has
    /// (AV1 6.10.1, 5.11.1).
    TileSize,
    /// Memory for the parser's state of the frame (motion field, tasks) could not be had.
    Memory,
    /// [`Parser::flush`] stopped the parse of the frame.
    Flush,
    /// A reference the frame reads, `ref_frame_idx[n]` (n 0 to 6), failed: with more than one frame
    /// in parse its rows carry the error mark.
    Reference(u8),
    /// The CDFs the frame loads (those of its `primary_ref_frame`'s slot) come from a frame whose parse
    /// failed (more than one frame in parse).
    Cdf,
    /// The frame failed and no check named a reason: the error code of the parse in the place of one.
    Other,
}

impl ParseError {
    /// A short name, one word: what a log or a test looks for.
    pub fn name(self) -> &'static str {
        match self {
            Self::SymbolOverread => "symbol_overread",
            Self::TrailingBits => "trailing_bits",
            Self::IntrabcVector => "intrabc_vector",
            Self::Partition422 => "partition_422",
            Self::SinkNoRoom => "sink_no_room",
            Self::TileSize => "tile_size",
            Self::Memory => "memory",
            Self::Flush => "flush",
            Self::Reference(_) => "reference_failed",
            Self::Cdf => "cdf_from_failed_frame",
            Self::Other => "other",
        }
    }

    /// What it means, in a few words.
    pub fn text(self) -> &'static str {
        match self {
            Self::SymbolOverread => "the symbol decoder read past the end of the tile data (AV1 8.2.4)",
            Self::TrailingBits => "the trailing bits of the tile data are wrong (AV1 8.2.4)",
            Self::IntrabcVector => "an intra block copy vector points into the superblock in parse (AV1 6.10.25)",
            Self::Partition422 => "a partition 4:2:2 does not allow (AV1 6.10.4)",
            Self::SinkNoRoom => "the sink had no room for the coefficients of a transform block",
            Self::TileSize => "a tile size is larger than the tile group data (AV1 6.10.1)",
            Self::Memory => "no memory for the parser's state of the frame",
            Self::Flush => "the parse was stopped by a flush",
            Self::Reference(_) => "a reference of the frame failed",
            Self::Cdf => "the CDFs of primary_ref_frame come from a frame that failed",
            Self::Other => "no reason recorded",
        }
    }

    fn code(self) -> u64 {
        match self {
            Self::SymbolOverread => 1,
            Self::TrailingBits => 2,
            Self::IntrabcVector => 3,
            Self::Partition422 => 4,
            Self::SinkNoRoom => 5,
            Self::TileSize => 6,
            Self::Memory => 7,
            Self::Flush => 8,
            Self::Reference(n) => 9 | u64::from(n) << 8,
            Self::Cdf => 10,
            Self::Other => 11,
        }
    }

    fn from_code(code: u64) -> Option<Self> {
        Some(match code & 0xff {
            1 => Self::SymbolOverread,
            2 => Self::TrailingBits,
            3 => Self::IntrabcVector,
            4 => Self::Partition422,
            5 => Self::SinkNoRoom,
            6 => Self::TileSize,
            7 => Self::Memory,
            8 => Self::Flush,
            9 => Self::Reference((code >> 8) as u8),
            10 => Self::Cdf,
            11 => Self::Other,
            _ => return None,
        })
    }
}

/// What could not be used of the data ([`ParseSink::lost`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParseLoss {
    /// The size of an OBU cannot be read or is larger than the data (AV1 5.3.1). What is behind it is lost
    /// too.
    Obu,
    /// A sequence header that cannot be read, or that the sink refused ([`ParseSink::sequence`]). The rest
    /// of the data is dropped, and the frames up to the next sequence header are skipped
    /// ([`ParseSkip::no_sequence_header`]).
    SequenceHeader,
    /// A frame header that cannot be read, or a frame above [`ParseSettings::frame_size_limit`].
    FrameHeader,
    /// A frame whose tile groups are not all there, in order (AV1 6.10.1), or tile groups without a frame
    /// header.
    Tiles,
    /// A frame that names a reference slot whose frame was lost before its header was read, so that its
    /// own header cannot be read to the end; or that names a frame by an id its slot does not have
    /// (`frame_refs_short_signaling`, `delta_frame_id_minus_1`; AV1 5.9.2).
    Reference,
    /// A frame that was read and could not be decoded: a frame it refers to was lost, or has a size or a
    /// format it cannot be predicted from (AV1 6.8.4, 6.8.6), its parse failed, or the sink did not take it.
    Frame,
    /// The frame of a reference slot cannot be shown (`show_existing_frame`): it was lost, or the sink
    /// refused it.
    Shown,
    /// A metadata OBU that cannot be read. No frame is lost.
    Metadata,
}

impl ParseLoss {
    /// What it means, in a few words.
    pub fn text(self) -> &'static str {
        match self {
            Self::Obu => "an OBU that is larger than the data, or whose size cannot be read",
            Self::SequenceHeader => "a sequence header that cannot be read",
            Self::FrameHeader => "a frame header that cannot be read",
            Self::Tiles => "tile groups of a frame are missing or out of order",
            Self::Reference => "a frame names a reference slot whose frame was lost",
            Self::Frame => "a frame refers to one that was lost, or that it cannot be predicted from",
            Self::Shown => "the frame of a reference slot that is to be shown was lost",
            Self::Metadata => "a metadata OBU that cannot be read",
        }
    }
}

/// Where in the frame a [`ParseError`] happened: the tile (its index, row by row) and the position in
/// 4x4 luma units of the block or superblock the parser was at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ParsePlace {
    pub tile: u16,
    pub x4: u16,
    pub y4: u16,
}

/// The first error of a frame's parse ([`ParseSink::frame_failed`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ParseFailure {
    pub error: ParseError,
    /// None for an error of the frame as a whole (its setup, its references).
    pub place: Option<ParsePlace>,
}

/// The first error of the parse of the frame of a frame context: one word, written once by the check
/// that fails (any thread), read and cleared when the frame ends. Nothing is written for a frame
/// whose parse is good but the reset at its begin.
#[derive(Default)]
pub(crate) struct FailureCell(std::sync::atomic::AtomicU64);

impl FailureCell {
    /// A new frame: no error.
    pub(crate) fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    /// The parse of the frame fails here, with `error`, in the tile `tile` at the 4x4 luma position
    /// (`x4`, `y4`), or in the frame (`None`). An error that was recorded first stays.
    #[cold]
    #[inline(never)]
    pub(crate) fn record(&self, error: ParseError, place: Option<(usize, i32, i32)>) {
        let mut word = error.code();
        if let Some((tile, x4, y4)) = place {
            let clamp = |value: i32| u64::from(value.clamp(0, 0xffff) as u16);
            word |= 1 << 16 | (tile.min(0x7fff) as u64) << 17 | clamp(x4) << 32 | clamp(y4) << 48;
        }
        let _ = self.0.compare_exchange(0, word, Ordering::SeqCst, Ordering::Relaxed);
    }

    /// The error recorded for the frame, if any; the cell is empty again.
    pub(crate) fn take(&self) -> Option<ParseFailure> {
        let word = self.0.swap(0, Ordering::SeqCst);
        let error = ParseError::from_code(word & 0xffff)?;
        let place = (word & 1 << 16 != 0).then(|| ParsePlace {
            tile: (word >> 17 & 0x7fff) as u16,
            x4: (word >> 32) as u16,
            y4: (word >> 48) as u16,
        });
        Some(ParseFailure { error, place })
    }
}

/// A tile whose parse starts, on the thread that parses its first superblock row.
pub struct ParseTile {
    /// Index of the tile in the frame, row by row.
    pub index: usize,
    /// The tile in 4x4 luma units.
    pub col_start: i32,
    pub col_end: i32,
    pub row_start: i32,
    pub row_end: i32,
}

/// A block, after its mode info was read and before its coefficients are.
pub struct ParseBlock<'a> {
    /// Position in 4x4 luma units.
    pub x4: i32,
    pub y4: i32,
    pub bs: BlockSize,
    pub b: &'a Av1Block,
    /// An inter block of a frame with intra block copy.
    pub intrabc: bool,
    /// The local warp of the task, valid for a block with `MotionMode::Warp`.
    pub warpmv: &'a Rav1dWarpedMotionParams,
    /// The loop filter deltas at the block (`delta_lf`: vertical and horizontal luma, U, V).
    pub delta_lf: [i8; 4],
    /// The quantiser index at the block.
    pub qidx: u8,
    /// The index of the reference motion vector (`drl_idx`), the number of warp samples, the palette
    /// colours (they come with [`ParsePalette`]) and the other values nothing downstream reads of a
    /// block are not passed.
    pub seg_pred: bool,
}

/// A coded transform block (one with a non-zero coefficient).
pub struct ParseTxb {
    pub plane: u8,
    pub tx: TxfmSize,
    pub txtp: TxfmType,
    /// Index of the last coefficient in scan order.
    pub eob: u16,
    /// Position in 4x4 units of the plane.
    pub x4: i32,
    pub y4: i32,
}

/// The colour index map of a palette block's plane.
pub struct ParsePalette<'a> {
    /// The block: position in 4x4 luma units, and its size.
    pub x4: i32,
    pub y4: i32,
    pub bs: BlockSize,
    /// 0: luma, 1: both chroma planes.
    pub plane: u8,
    /// The colours: `[0]` for luma, `[1]` and `[2]` for chroma.
    pub pal: &'a [[u16; 8]; 3],
    pub pal_sz: u8,
    /// One index per sample, `stride` apart per row: `w` x `h` samples are the part of the block inside
    /// the frame, with the columns up to the block's width filled in.
    pub map: &'a [u8],
    pub stride: usize,
    pub w: usize,
    pub h: usize,
    /// The block's plane in samples.
    pub bw: usize,
    pub bh: usize,
}

/// A superblock, after its blocks.
pub struct ParseSuperblock<'a> {
    /// Position in 4x4 luma units.
    pub x4: i32,
    pub y4: i32,
    /// The CDEF index of each 64x64 of the superblock's 128x128 area in raster order (-1: none was coded;
    /// a 64x64 superblock uses the one of its position in that area).
    pub cdef_idx: [i8; 4],
    /// The loop restoration units read with this superblock: plane, unit column and row, and the unit.
    pub lr: &'a [ParseLrUnit],
}

/// A loop restoration unit as it was read.
#[derive(Clone, Copy, Default)]
pub struct ParseLrUnit {
    pub plane: u8,
    pub unit_x: u16,
    pub unit_y: u16,
    /// `Rav1dRestorationType` as a number: 0 none, 1 switchable, 2 Wiener, 3 SGR projection.
    pub r#type: u8,
    /// SGR: the set of parameters.
    pub sgr_idx: u8,
    /// Wiener: the three coded taps of the vertical and horizontal filter.
    pub filter_v: [i8; 3],
    pub filter_h: [i8; 3],
    /// SGR: the two weights.
    pub sgr_weights: [i8; 2],
}

/// What takes the parse of a stream. The calls of a frame come between its `frame_begin` and its
/// `frame_end`; those of a tile come from one thread at a time, in decode order.
///
/// With more than one frame in parse ([`ParseSettings::frames`]) the frames begin in decode order on
/// the thread that sends the data, and a frame ends on whichever thread parsed its last part, in any
/// order: a frame may end before one that began before it, and the calls of the tiles of several
/// frames come side by side. `frame_end` is then called with the lock of the parser's queue held, which
/// each of its threads needs for the next piece of work: it should hand the frame on and return.
///
/// With one frame in parse a frame begins and ends on the thread that sends the data, whatever the number
/// of threads that parse its tiles, and without that lock.
pub trait ParseSink: Send + Sync {
    /// A sequence header was read (the thread that sends the data), before the parser takes it. `new`:
    /// it is the first one or differs from the one before, and the parser forgets its references.
    /// `Err` refuses it: it is lost ([`ParseLoss::SequenceHeader`]). `color`: the colour description as it
    /// is coded.
    fn sequence(
        &self,
        _seq_hdr: &Rav1dSequenceHeader,
        _color: ParseColorCodes,
        _new: bool,
    ) -> Result<(), ()> {
        Ok(())
    }

    /// A frame header shows the frame of a reference slot (the thread that sends the data, in decode
    /// order with the `frame_begin` of the frames). `Err`: it cannot be shown ([`ParseLoss::Shown`]).
    /// With more than one frame in parse the frame that is shown may still be in parse.
    fn show_existing(&self, _show: &ParseShowExisting<'_>) -> Result<(), ()> {
        Ok(())
    }

    /// A frame header names a reference slot no frame has been decoded into and its frame is skipped
    /// ([`ParseSkip`]; the thread that sends the data, in decode order with the `frame_begin` of the
    /// frames and the `show_existing` calls). The slots it would have refreshed are empty in the parser
    /// from here on. No frame context is taken and nothing waits for it.
    fn skip(&self, _skip: &ParseSkip) {}

    /// A part of the data could not be used, `why` (the thread that sends the data, in decode order with
    /// the calls above and `frame_begin`). The reference slots of `slots`, a bit each, are empty in the
    /// parser from here on: they were to hold the lost frame, or may have been, and a frame that names one
    /// of them is lost as well. The sink has to empty its own, or the frames behind would be predicted from
    /// frames the stream has replaced. It comes behind the call whose `Err` lost the frame (`sequence`,
    /// `show_existing`, `frame_begin`) and, with one frame in parse, behind the `frame_end` of a frame that
    /// failed. With more, a frame whose parse fails is told by its `frame_end` alone, and the sink has to
    /// know the slots that hold it for those of a failed frame.
    fn lost(&self, _slots: u8, _why: ParseLoss) {}

    /// The clock of [`Self::tile_time`], or 0 when nothing is timed.
    fn ticks(&self) -> i64 {
        0
    }

    /// Superblock rows of a tile were parsed, one behind the other on one thread, with everything the sink
    /// was called for; `start` is what [`Self::ticks`] returned before the first.
    fn tile_time(&self, _frame: usize, _start: i64) {}

    /// The parse of a frame starts (the thread that sends the data, frames in decode order). The
    /// number returned comes back with every call of the frame. `Err`: the frame is lost
    /// ([`ParseLoss::Frame`]).
    fn frame_begin(&self, frame: &ParseFrame<'_>) -> Result<usize, ()>;

    /// The parse of a tile starts. Returns the number the tile's `block`, `txb`, `palette` and
    /// `superblock` calls come with in place of its index (`tile` there): the index itself
    /// ([`ParseTile::index`]), or what the sink finds the tile's state by without looking it up (the
    /// calls of a block are on the entropy decoder's path). The calls of the tile's end
    /// (`tile_end`, `tile_finish`) come with its index.
    fn tile_begin(&self, frame: usize, tile: &ParseTile) -> usize;

    /// A block. Its coded transform blocks follow. `tile`: what the tile's `tile_begin` returned.
    fn block(&self, frame: usize, tile: usize, block: &ParseBlock<'_>);

    /// A coded transform block of the last block of the tile. Returns where its coefficients go:
    /// `eob + 1` dequantised coefficients in scan order, 32 bits each (only the non-zero ones are
    /// written). Null fails the frame. `tile`: what the tile's `tile_begin` returned.
    fn txb(&self, frame: usize, tile: usize, txb: &ParseTxb) -> *mut i32;

    /// The colour index map of a palette block, before its `block` call. `tile`: what the tile's
    /// `tile_begin` returned.
    fn palette(&self, frame: usize, tile: usize, palette: &ParsePalette<'_>);

    /// A superblock is parsed. `tile`: what the tile's `tile_begin` returned.
    fn superblock(&self, frame: usize, tile: usize, sb: &ParseSuperblock<'_>);

    /// The last superblock row of a tile is parsed.
    fn tile_end(&self, frame: usize, tile: usize);

    /// With [`ParseFrame::tile_tasks`]: the thread of a tile's last superblock row is through with the
    /// tile, after its `tile_end` (if the tile got that far) and after the frame's CDFs were saved from
    /// it (AV1 7.20) and made available to the frames that load them. Comes for every tile of the frame
    /// before the frame's `frame_end`, also for a tile whose parse failed or did not begin, without the
    /// lock of the queue. Not for the tiles of a frame that [`Parser::flush`] drops before they are
    /// through: that frame's `frame_end` comes without it.
    fn tile_finish(&self, _frame: usize, _tile: usize) {}

    /// Whether the sink has work for a worker thread that has nothing to parse ([`Self::idle_work`]).
    /// Asked often: it should be one load.
    fn idle_work_pending(&self) -> bool {
        false
    }

    /// A worker thread has nothing to parse: the sink may give it a piece of its own work, and returns
    /// whether it did. Without the lock of the queue; a piece should be short, since the thread looks for
    /// a tile again behind it.
    fn idle_work(&self) -> bool {
        false
    }

    /// The parse of the frame has ended, with or without an error. Returns whether the frame stands:
    /// `false` fails a frame whose parse was good (the sink could not take it), and the parser then
    /// treats it as it treats a frame with damaged data. A frame that [`Parser::flush`] drops ends here
    /// with `ok` false, on the thread of the flush, while every worker thread is parked, and maybe
    /// without the `tile_finish` of some of its tiles.
    fn frame_end(&self, frame: usize, ok: bool) -> bool;

    /// The parse of the frame has ended with an error: the first check that failed, and where. Comes
    /// right before the frame's `frame_end` with `ok` false, on the same thread (with the lock of the
    /// queue held when more than one frame is in parse). Not for a frame whose parse was good and that the
    /// sink failed itself at its `frame_end`.
    fn frame_failed(&self, _frame: usize, _failure: &ParseFailure) {}

    /// The parser is broken ([`Parser::broken`]): a frame in parse never ends, and nothing in the sink may
    /// go on waiting for one, on any thread. On the thread the panic ended, with the lock of the queue held.
    fn broken(&self) {}

    /// A line of the parser's own log (upstream's `logger`: "Error parsing frame header", ...),
    /// without its line end. Any thread.
    fn log(&self, _line: &str) {}
}

/// The settings of a [`Parser`].
#[derive(Clone, Copy)]
pub struct ParseSettings {
    /// Worker threads; 1 parses on the thread that sends the data.
    pub threads: u16,
    /// Frames that may be in parse at once (at most `threads`). With more than one, [`Parser::send`]
    /// returns while frames are in parse, and an error of a frame's parse is told to the sink
    /// (`ParseSink::frame_end`) and to nobody else.
    pub frames: u16,
    /// The operating point of a scalable stream.
    pub operating_point: u8,
    /// Largest frame size in samples, 0 for no limit.
    pub frame_size_limit: u32,
    /// The parse pass fills the loop filter masks and levels of upstream's filters, block by block, as
    /// upstream does. Nothing of the parse reads them and no sink is given them: `false` leaves them out.
    pub lf_masks: bool,
    /// A tile whose next superblock row waits for nothing goes on with it on the thread it is on.
    /// `false`: after every superblock row the tile goes back into the queue, as upstream has it, and the
    /// thread that takes it next may be another one.
    pub tile_keeps_thread: bool,
}

impl Default for ParseSettings {
    fn default() -> Self {
        Self {
            threads: 1,
            frames: 1,
            operating_point: 0,
            frame_size_limit: 0,
            lf_masks: true,
            tile_keeps_thread: false,
        }
    }
}

/// The parse pass of rav1d with a sink.
pub struct Parser {
    c: Arc<Rav1dContext>,
}

impl Parser {
    pub fn new(settings: &ParseSettings, sink: Arc<dyn ParseSink>) -> Result<Self, Rav1dError> {
        // The parser's own log goes to the sink, a line a call (upstream writes a line with one
        // `writeln!`).
        let log_sink = sink.clone();
        let logger = Rav1dLogger::Sink(Arc::new(move |text: &str| {
            for line in text.lines().filter(|line| !line.is_empty()) {
                log_sink.log(line);
            }
        }));
        let s = Rav1dSettings {
            n_threads: InRange::new(settings.threads.max(1)).ok_or(Rav1dError::InvalidArgument)?,
            max_frame_delay: InRange::new(settings.frames.max(1))
                .ok_or(Rav1dError::InvalidArgument)?,
            apply_grain: false,
            operating_point: InRange::new(settings.operating_point)
                .ok_or(Rav1dError::InvalidArgument)?,
            all_layers: true,
            frame_size_limit: settings.frame_size_limit,
            allocator: Default::default(),
            logger: Some(logger),
            strict_std_compliance: false,
            output_invisible_frames: false,
            inloop_filters: Rav1dInloopFilterType::all(),
            decode_frame_type: Rav1dDecodeFrameType::All,
        };
        Ok(Self {
            c: rav1d_open(&s, sink, settings)?,
        })
    }

    /// Parses the frames in `data`: a temporal unit, or several. Returns when they are parsed when one
    /// frame is parsed at a time; with more, frames may still be in parse ([`Self::wait`]).
    ///
    /// The error returned is the first one of the data. What is lost with it is told to the sink
    /// ([`ParseSink::lost`]), and the data behind it is parsed on: of a unit with several frames only the
    /// damaged ones are missing, and those that refer to them. With more than one frame in parse, a frame
    /// whose parse fails is no error of this call (the sink knows it from `frame_end`). A frame that names
    /// a reference slot no frame has been decoded into is no error either: it is skipped
    /// ([`ParseSink::skip`]).
    ///
    /// Nothing of the data stays with the parser: a frame whose tile groups are not all there at the end of
    /// the data is lost.
    pub fn send(&self, data: &[u8]) -> Result<(), Rav1dError> {
        if self.broken() {
            return Err(Rav1dError::InvalidArgument);
        }
        let Rav1dData { data, m: props } = Rav1dData::wrap(CRef::Box(Box::from(data)))?;
        let Some(mut data) = data else { return Ok(()) };
        let state = &mut *self.c.state.try_lock().unwrap();
        while !data.is_empty() {
            // Where this OBU starts, for the sink.
            state.data_left = data.len();
            let len = rav1d_parse_obus(&self.c, state, &data, &props);
            // The pictures are handles without samples here, and the sink is told how each frame ended:
            // upstream's next picture and the error of an earlier frame that comes in its place are dropped.
            state.out = Default::default();
            state.cached_error = None;
            if self.broken() {
                return Err(Rav1dError::InvalidArgument);
            }
            let Some(len) = len else { break };
            data.slice_in_place(len..);
        }
        rav1d_end_data(&self.c, state)
    }

    /// Waits until no frame is in parse: every frame that has begun has ended at the sink. The state
    /// of the stream stays. Returns at once when one frame is parsed at a time.
    pub fn wait(&self) {
        if self.c.fc.len() == 1 {
            return;
        }
        for fc in self.c.fc.iter() {
            let mut queue = self.c.workers.lock();
            while !fc.task_thread.finished.load(Ordering::SeqCst) && !self.broken() {
                fc.task_thread.cond.wait(&mut queue);
            }
        }
    }

    /// The operating point of a scalable stream, from the next sequence header on (where upstream
    /// reads the one of its settings).
    pub fn set_operating_point(&self, operating_point: u8) {
        self.c.operating_point.store(operating_point.min(31), Ordering::Relaxed);
    }

    /// The frames that may be in parse at once: what the settings asked for, and at most the
    /// threads.
    pub fn frames(&self) -> usize {
        self.c.fc.len()
    }

    /// A thread of the parser ended with a panic. Frames in parse do not end any more, and
    /// [`Self::send`] fails; the parser can only be dropped.
    pub fn broken(&self) -> bool {
        self.c.broken.load(Ordering::SeqCst)
    }

    /// For a caller that caught a panic of [`Self::send`]: the parser is as after a panic of one of its
    /// threads ([`Self::broken`]). The frame the call had begun never ends, and [`Self::wait`] would wait
    /// for it.
    pub fn set_broken(&self) {
        rav1d_context_broken(&self.c, &self.c.workers.lock());
    }

    /// Forgets the state of the stream for a seek or any other break in the data (AV1 7.5, 7.6: the
    /// decode goes on at a random access point). Between two calls of [`Self::send`].
    ///
    /// The frames in parse are dropped where they are, as upstream's `rav1d_flush` drops them: the worker
    /// threads stop at their next superblock and wait, and every frame that has begun ends at the
    /// sink with `frame_end(.., false)`, on this thread, without the `tile_finish` of the tiles it had not
    /// parsed through ([`ParseSink::frame_end`]). Nothing waits for the parse of a dropped frame; a sink
    /// call of a worker that waits for room the frames in parse hold has to return when the sink is told
    /// of the flush (rav1g's host stops its pools for it). The eight reference slots are empty and not
    /// valid (RefValid 0, 7.20).
    ///
    /// Kept, where upstream forgets it: the sequence header and the HDR metadata that goes with it
    /// ([`ParseHdrMetadata`]), so that a stream whose sequence header is only in the codec data of its
    /// container decodes again from the next random access point. A sequence header that comes again
    /// and is the same is not a new sequence; one that differs is, as ever.
    pub fn flush(&self) {
        let kept = {
            let state = self.c.state.try_lock().unwrap();
            (
                state.seq_hdr.clone(),
                state.content_light.clone(),
                state.mastering_display.clone(),
            )
        };
        rav1d_flush(&self.c);
        let state = &mut *self.c.state.try_lock().unwrap();
        (state.seq_hdr, state.content_light, state.mastering_display) = kept;
    }
}

impl Drop for Parser {
    fn drop(&mut self) {
        rav1d_close(&self.c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_of_a_frame_stays_with_its_place() {
        let cell = FailureCell::default();
        assert_eq!(cell.take(), None);
        cell.record(ParseError::SymbolOverread, Some((3, 1919 / 4, 1079 / 4)));
        // A later check of the same frame (another tile, the catch-all of the superblock) keeps the first.
        cell.record(ParseError::Other, Some((0, 0, 0)));
        cell.record(ParseError::Reference(6), None);
        assert_eq!(
            cell.take(),
            Some(ParseFailure {
                error: ParseError::SymbolOverread,
                place: Some(ParsePlace { tile: 3, x4: 479, y4: 269 }),
            })
        );
        assert_eq!(cell.take(), None, "taken: the cell is empty again");
        cell.record(ParseError::Reference(6), None);
        assert_eq!(cell.take(), Some(ParseFailure { error: ParseError::Reference(6), place: None }));
        // Every reason comes back as it went in.
        for error in [
            ParseError::SymbolOverread,
            ParseError::TrailingBits,
            ParseError::IntrabcVector,
            ParseError::Partition422,
            ParseError::SinkNoRoom,
            ParseError::TileSize,
            ParseError::Memory,
            ParseError::Flush,
            ParseError::Reference(0),
            ParseError::Cdf,
            ParseError::Other,
        ] {
            cell.reset();
            cell.record(error, Some((40_000, -5, 70_000)));
            let failure = cell.take().unwrap();
            assert_eq!(failure.error, error);
            assert_eq!(failure.place, Some(ParsePlace { tile: 0x7fff, x4: 0, y4: 0xffff }), "clamped");
        }
    }
}
