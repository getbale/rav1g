// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! What becomes of the reference slots when a frame is lost (`third_party/rav1d/PATCHES.md`, "Lost frames").
//!
//! Small streams made here, with frames that refer to each other at random, are damaged in the ways a
//! temporal unit can be damaged and parsed with one and with several frames in parse. The sink keeps the
//! reference slots as the host of the decoder does. Two things have to hold:
//!
//! - no picture is wrong: a frame that comes out was predicted from the same frames as in the whole stream;
//! - no more is lost than has to be: the frames that come out are exactly those a model of the rule expects
//!   ([`expect`]), and with one frame in parse the calls that return an error are those that lost something.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use rav1d::include::dav1d::headers::{Rav1dFrameHeader, Rav1dFrameType, Rav1dSequenceHeader};
use rav1d::parse::{
    ParseBlock, ParseColorCodes, ParseFrame, ParseLoss, ParsePalette, ParseSettings, ParseShowExisting, ParseSink,
    ParseSkip, ParseSuperblock, ParseTile, ParseTxb, Parser,
};

/// The OBU types (AV1 6.2.2).
const SEQUENCE_HEADER: u8 = 1;
const TEMPORAL_DELIMITER: u8 = 2;
const FRAME_HEADER: u8 = 3;
const TILE_GROUP: u8 = 4;
const METADATA: u8 = 5;
const FRAME: u8 = 6;

/// `OrderHintBits` of the streams with order hints.
const ORDER_HINT_BITS: u32 = 7;

/// The data of a tile: every symbol decodes, and the rest of it is left.
const TILE_DATA: [u8; 100] = [0; 100];

/// Bits, the first one the highest of the first byte (`f(n)`, AV1 4.10.2).
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn put(&mut self, value: impl Into<u32>, count: u32) {
        let value = value.into();
        for bit in (0..count).rev() {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> bit & 1) as u8) << (7 - self.used % 8);
            self.used += 1;
        }
    }

    /// `trailing_bits` (5.3.4): the end of an OBU without tile data.
    fn end(mut self) -> Vec<u8> {
        self.put(1u32, 1);
        self.bytes
    }

    /// `byte_alignment` (5.3.5).
    fn align(&mut self) {
        self.used = self.used.next_multiple_of(8);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Key,
    IntraOnly,
    Inter,
    /// A header with `show_existing_frame` of the slot.
    Show(u8),
}

/// What is wrong with a frame.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Damage {
    No,
    /// The parse of a tile fails: there is no data for it.
    Tile,
    /// The frame header ends early.
    Header,
    /// The last tile group is not there.
    MissingTiles,
    /// The second tile group comes in front of the first.
    TileOrder,
    /// The frame header OBU is not there, the tile groups are.
    MissingHeader,
    /// An OBU of the frame says that it is larger than the data.
    Size,
    /// The sequence header in front of the frame ends early.
    Sequence,
    /// A metadata OBU in front of the frame ends early.
    Metadata,
    /// The sink refuses the frame.
    Refused,
    /// The sink fails the frame when its parse has ended.
    Failed,
}

#[derive(Clone, Debug)]
struct Frame {
    kind: Kind,
    /// The number of the frame in the stream, from 1: its `base_q_idx`, by which the sink knows it.
    id: u8,
    show_frame: bool,
    refresh: u8,
    refs: [u8; 7],
    /// `frame_refs_short_signaling`: the first and the fourth of `refs` are coded.
    short: bool,
    error_resilient: bool,
    primary_ref_frame: u8,
    /// The frame header and each tile in OBUs of their own.
    split: bool,
    /// The sequence header in front of the frame: its level. Between the frame's OBUs with `repeated`.
    sequence: Option<u8>,
    repeated: bool,
    damage: Damage,
}

/// The frames of a stream, a vector for each temporal unit.
#[derive(Clone, Debug)]
struct Stream {
    order_hints: bool,
    tiles: u8,
    delimiters: bool,
    units: Vec<Vec<Frame>>,
}

impl Stream {
    fn sequence_header(&self, level: u8) -> Vec<u8> {
        let mut b = Bits::default();
        // seq_profile, still_picture, reduced_still_picture_header, timing_info_present_flag,
        // initial_display_delay_present_flag, operating_points_cnt_minus_1, operating_point_idc
        b.put(0u8, 3 + 1 + 1 + 1 + 1 + 5 + 12);
        b.put(level, 5);
        // The largest frame: 6 bits each for a superblock of 64x64 a tile, side by side.
        b.put(6u8, 4);
        b.put(6u8, 4);
        b.put(64 * u32::from(self.tiles) - 1, 7);
        b.put(63u8, 7);
        // frame_id_numbers_present_flag, use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter,
        // enable_interintra_compound, enable_masked_compound, enable_warped_motion, enable_dual_filter
        b.put(0u8, 8);
        b.put(self.order_hints, 1);
        if self.order_hints {
            // enable_jnt_comp, enable_ref_frame_mvs
            b.put(0u8, 2);
        }
        // seq_choose_screen_content_tools, seq_force_screen_content_tools
        b.put(0u8, 2);
        if self.order_hints {
            b.put(ORDER_HINT_BITS - 1, 3);
        }
        // enable_superres, enable_cdef, enable_restoration, high_bitdepth
        b.put(0u8, 4);
        // mono_chrome; color_description_present_flag, color_range, film_grain_params_present
        b.put(1u8, 1);
        b.put(0u8, 3);
        b.end()
    }

    /// `slots`: the frames in the reference slots.
    fn frame_header(&self, frame: &Frame, slots: &[u8; 8]) -> Bits {
        let mut b = Bits::default();
        if let Kind::Show(slot) = frame.kind {
            b.put(1u8, 1);
            b.put(slot, 3);
            return b;
        }
        let (key, inter) = (frame.kind == Kind::Key, frame.kind == Kind::Inter);
        b.put(0u8, 1);
        b.put(if key { 0u8 } else { 2 - u8::from(inter) }, 2);
        b.put(frame.show_frame, 1);
        if !frame.show_frame {
            // showable_frame
            b.put(1u8, 1);
        }
        let shown_key = key && frame.show_frame;
        if !shown_key {
            b.put(frame.error_resilient, 1);
        }
        let error_resilient = shown_key || frame.error_resilient;
        // disable_cdf_update, frame_size_override_flag
        b.put(0u8, 2);
        if self.order_hints {
            b.put(frame.id, ORDER_HINT_BITS);
        }
        if inter && !error_resilient {
            b.put(frame.primary_ref_frame, 3);
        }
        if !shown_key {
            b.put(frame.refresh, 8);
        }
        if (inter || frame.refresh != 0xff) && error_resilient && self.order_hints {
            for &slot in slots {
                b.put(slot, ORDER_HINT_BITS);
            }
        }
        if inter {
            if self.order_hints {
                b.put(frame.short, 1);
            }
            if frame.short {
                b.put(frame.refs[0], 3);
                b.put(frame.refs[3], 3);
            } else {
                frame.refs.iter().for_each(|&slot| b.put(slot, 3));
            }
            // render_and_frame_size_different, allow_high_precision_mv, is_filter_switchable,
            // interpolation_filter, is_motion_mode_switchable
            b.put(0u8, 1 + 1 + 1 + 2 + 1);
        } else {
            // render_and_frame_size_different
            b.put(0u8, 1);
        }
        // disable_frame_end_update_cdf, uniform_tile_spacing_flag
        b.put(1u8, 2);
        if self.tiles == 2 {
            // increment_tile_cols_log2, context_update_tile_id, tile_size_bytes_minus_1
            b.put(0b1000u8, 1 + 1 + 2);
        }
        b.put(frame.id, 8);
        // DeltaQYDc, using_qmatrix, segmentation_enabled, delta_q_present, loop_filter_level[2],
        // loop_filter_sharpness, loop_filter_delta_enabled, tx_mode_select
        b.put(0u8, 1 + 1 + 1 + 1 + 12 + 3 + 1 + 1);
        // reference_select and is_global of the seven references around reduced_tx_set
        b.put(0u8, if inter { 1 + 1 + 7 } else { 1 });
        b
    }

    /// The tile group with the tiles from `first` to `last`.
    fn tile_group(&self, first: u8, last: u8, damage: Damage) -> Vec<u8> {
        let mut b = Bits::default();
        if self.tiles == 2 {
            let whole = (first, last) == (0, 1);
            b.put(!whole, 1);
            if !whole {
                b.put(first, 1);
                b.put(last, 1);
            }
            b.align();
        }
        let mut out = b.bytes;
        if damage != Damage::Tile {
            for tile in first..=last {
                if tile != last {
                    out.push(TILE_DATA.len() as u8 - 1);
                }
                out.extend(TILE_DATA);
            }
        }
        out
    }

    /// The bytes of the stream, a vector for each temporal unit. `undamaged`: without the damage.
    fn bytes(&self, undamaged: bool) -> Vec<Vec<u8>> {
        let mut slots = [0u8; 8];
        let mut units = Vec::new();
        for unit in &self.units {
            let mut out = Vec::new();
            if self.delimiters {
                push_obu(&mut out, TEMPORAL_DELIMITER, 0, &[], 0);
            }
            for frame in unit {
                let damage = if undamaged { Damage::No } else { frame.damage };
                if let Some(level) = frame.sequence {
                    let header = self.sequence_header(level);
                    let end = if damage == Damage::Sequence { 3 } else { header.len() };
                    push_obu(&mut out, SEQUENCE_HEADER, 0, &header[..end], 0);
                }
                if damage == Damage::Metadata {
                    // METADATA_TYPE_HDR_CLL, and one byte of its four.
                    push_obu(&mut out, METADATA, 0, &[1, 0], 0);
                }
                for (kind, payload) in self.frame_obus(frame, &slots, damage) {
                    // The layer tells the sink which shown frame it refuses.
                    let layer = u8::from(damage == Damage::Refused && matches!(frame.kind, Kind::Show(_)));
                    let more = if damage == Damage::Size { 1 << 20 } else { 0 };
                    push_obu(&mut out, kind, layer, &payload, more);
                    if let (true, Some(level), FRAME_HEADER) = (frame.repeated, frame.sequence, kind) {
                        push_obu(&mut out, SEQUENCE_HEADER, 0, &self.sequence_header(level), 0);
                    }
                }
                let (refresh, id) = match frame.kind {
                    Kind::Show(slot) => (frame.refresh, slots[usize::from(slot)]),
                    _ => (frame.refresh, frame.id),
                };
                slots_of(refresh).for_each(|slot| slots[slot] = id);
            }
            units.push(out);
        }
        units
    }

    /// The OBUs of a frame, damaged.
    fn frame_obus(&self, frame: &Frame, slots: &[u8; 8], damage: Damage) -> Vec<(u8, Vec<u8>)> {
        let header = self.frame_header(frame, slots);
        if matches!(frame.kind, Kind::Show(_)) {
            let payload = if damage == Damage::Header { Vec::new() } else { header.end() };
            return vec![(FRAME_HEADER, payload)];
        }
        // Every header is longer than three bytes, and what is behind them decides what it says.
        let cut = 1 + usize::from(frame.id % 3);
        if !frame.split {
            let mut payload = header.bytes;
            if damage == Damage::Header {
                payload.truncate(cut);
            } else {
                payload.extend(self.tile_group(0, self.tiles - 1, damage));
            }
            // A header OBU in the place of the frame OBU has no tiles.
            return vec![(if damage == Damage::MissingTiles { FRAME_HEADER } else { FRAME }, payload)];
        }
        let mut header = header.end();
        if damage == Damage::Header {
            header.truncate(cut);
        }
        let mut obus = vec![(FRAME_HEADER, header)];
        obus.extend((0..self.tiles).map(|tile| (TILE_GROUP, self.tile_group(tile, tile, damage))));
        match damage {
            Damage::MissingTiles => {
                obus.pop();
            }
            Damage::TileOrder => obus.swap(1, 2),
            Damage::MissingHeader => {
                obus.remove(0);
            }
            _ => {}
        }
        obus
    }
}

/// An OBU with its header and its size field, which says `more` bytes than there are.
fn push_obu(out: &mut Vec<u8>, kind: u8, temporal_id: u8, payload: &[u8], more: usize) {
    let extension = temporal_id != 0;
    out.push(kind << 3 | u8::from(extension) << 2 | 2);
    if extension {
        out.push(temporal_id << 5);
    }
    let mut size = payload.len() + more;
    while size >= 0x80 {
        out.push(size as u8 | 0x80);
        size >>= 7;
    }
    out.push(size as u8);
    out.extend(payload);
}

fn slots_of(flags: u8) -> impl Iterator<Item = usize> {
    (0..8).filter(move |slot| flags >> slot & 1 != 0)
}

/// A frame at the sink.
struct Picture {
    id: u8,
    key: bool,
    /// The slots it names and the frames that were in them.
    refidx: [u8; 7],
    refs: Vec<Arc<Picture>>,
    parse: AtomicU8,
}

const IN_PARSE: u8 = 0;
const PARSED: u8 = 1;
const FAILED: u8 = 2;

#[derive(Default)]
struct SinkState {
    slots: [Option<Arc<Picture>>; 8],
    begun: Vec<Arc<Picture>>,
    shown: Vec<Arc<Picture>>,
    lost: Vec<(u8, ParseLoss)>,
    problems: Vec<String>,
}

/// Keeps the reference slots and the frames as the host of the decoder does.
#[derive(Default)]
struct TestSink {
    state: Mutex<SinkState>,
    refused: Vec<u8>,
    failed: Vec<u8>,
}

impl ParseSink for TestSink {
    fn sequence(&self, _: &Rav1dSequenceHeader, _: ParseColorCodes, new: bool) -> Result<(), ()> {
        if new {
            self.state.lock().unwrap().slots = Default::default();
        }
        Ok(())
    }

    fn show_existing(&self, show: &ParseShowExisting<'_>) -> Result<(), ()> {
        let state = &mut *self.state.lock().unwrap();
        let slot = usize::from(show.frame_hdr.existing_frame_idx);
        let Some(picture) = state.slots[slot].clone() else {
            state.problems.push(format!("slot {slot} is shown and the sink has no frame for it"));
            return Err(());
        };
        if picture.parse.load(Ordering::SeqCst) == FAILED || show.frame_hdr.temporal_id != 0 {
            return Err(());
        }
        if picture.key != show.key {
            state.problems.push(format!("frame {} is shown as another type of frame", picture.id));
        }
        if show.key {
            state.slots = std::array::from_fn(|_| Some(picture.clone()));
        }
        state.shown.push(picture);
        Ok(())
    }

    fn skip(&self, skip: &ParseSkip) {
        let state = &mut *self.state.lock().unwrap();
        slots_of(skip.refresh_frame_flags).for_each(|slot| state.slots[slot] = None);
    }

    fn lost(&self, slots: u8, why: ParseLoss) {
        let state = &mut *self.state.lock().unwrap();
        slots_of(slots).for_each(|slot| state.slots[slot] = None);
        state.lost.push((slots, why));
    }

    fn frame_begin(&self, frame: &ParseFrame<'_>) -> Result<usize, ()> {
        let hdr: &Rav1dFrameHeader = frame.frame_hdr;
        let state = &mut *self.state.lock().unwrap();
        for (slot, (parser, sink)) in frame.slots.iter().zip(&state.slots).enumerate() {
            if parser.picture != sink.is_some() {
                let problem = format!("frame {}: slot {slot}: the parser and the sink disagree", hdr.quant.yac);
                state.problems.push(problem);
            }
        }
        let mut refs = Vec::new();
        if hdr.frame_type == Rav1dFrameType::Inter {
            for &slot in &hdr.refidx {
                refs.push(state.slots[slot as usize].clone().ok_or(())?);
            }
        }
        let id = hdr.quant.yac;
        if refs.iter().any(|picture| picture.parse.load(Ordering::SeqCst) == FAILED) || self.refused.contains(&id) {
            return Err(());
        }
        let picture = Arc::new(Picture {
            id,
            key: hdr.frame_type == Rav1dFrameType::Key,
            refidx: hdr.refidx.map(|slot| slot as u8),
            refs,
            parse: AtomicU8::new(IN_PARSE),
        });
        slots_of(hdr.refresh_frame_flags).for_each(|slot| state.slots[slot] = Some(picture.clone()));
        state.begun.push(picture);
        Ok(state.begun.len() - 1)
    }

    fn tile_begin(&self, _: usize, tile: &ParseTile) -> usize {
        tile.index
    }

    fn block(&self, _: usize, _: usize, _: &ParseBlock<'_>) {}

    fn txb(&self, _: usize, _: usize, _: &ParseTxb) -> *mut i32 {
        thread_local!(static COEFFICIENTS: UnsafeCell<[i32; 1024]> = const { UnsafeCell::new([0; 1024]) });
        COEFFICIENTS.with(|coefficients| coefficients.get().cast())
    }

    fn palette(&self, _: usize, _: usize, _: &ParsePalette<'_>) {}

    fn superblock(&self, _: usize, _: usize, _: &ParseSuperblock<'_>) {}

    fn tile_end(&self, _: usize, _: usize) {}

    fn frame_end(&self, frame: usize, ok: bool) -> bool {
        let picture = self.state.lock().unwrap().begun[frame].clone();
        let stands = ok && !self.failed.contains(&picture.id);
        picture.parse.store(if stands { PARSED } else { FAILED }, Ordering::SeqCst);
        stands
    }
}

/// What comes out of a stream.
#[derive(PartialEq, Debug, Default)]
struct Outcome {
    /// The frames that are decoded, each with the frames it is predicted from, in decode order.
    decoded: Vec<(u8, Vec<u8>)>,
    /// The frames `show_existing_frame` shows.
    shown: Vec<u8>,
    /// Which calls return an error, and what they lost. With one frame in parse only: with more, a frame whose
    /// parse fails is no error of the call that sent it.
    errors: Vec<bool>,
    lost: Vec<(u8, ParseLoss)>,
}

/// Parses the units. Returns what came out, and the slots each frame names.
fn parse(units: &[Vec<u8>], sink: TestSink, threads: u16, frames: u16) -> (Outcome, HashMap<u8, [u8; 7]>) {
    let sink = Arc::new(sink);
    let parser = Parser::new(&ParseSettings { threads, frames, ..Default::default() }, sink.clone()).unwrap();
    let mut errors: Vec<bool> = units.iter().map(|unit| parser.send(unit).is_err()).collect();
    parser.wait();
    drop(parser);
    let state = &mut *sink.state.lock().unwrap();
    assert!(state.problems.is_empty(), "{:?}", state.problems);
    // A frame stands when its parse was good and every frame it refers to stands.
    let mut stands = HashMap::new();
    for picture in &state.begun {
        let whole =
            picture.parse.load(Ordering::SeqCst) == PARSED && picture.refs.iter().all(|frame| stands[&frame.id]);
        stands.insert(picture.id, whole);
    }
    if frames > 1 {
        errors.clear();
        state.lost.clear();
    }
    let ids = |pictures: &[Arc<Picture>]| pictures.iter().map(|picture| picture.id).collect();
    let decoded = state.begun.iter().filter(|picture| stands[&picture.id]);
    let outcome = Outcome {
        decoded: decoded.map(|picture| (picture.id, ids(&picture.refs))).collect(),
        shown: state.shown.iter().map(|picture| picture.id).filter(|id| stands[id]).collect(),
        errors,
        lost: std::mem::take(&mut state.lost),
    };
    (outcome, state.begun.iter().map(|picture| (picture.id, picture.refidx)).collect())
}

/// A reference slot of the model.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    /// No frame was decoded into it (RefValid 0): a frame that names it is skipped without an error.
    Empty,
    Frame(u8),
    /// Its frame was lost; `Some` when the header of that frame was read.
    Lost(Option<u8>),
}

/// The rule: which frames of the damaged stream come out, and what the calls say. `refidx`: the slots each
/// frame names; `keys`: the key frames.
fn expect(stream: &Stream, refidx: &HashMap<u8, [u8; 7]>, keys: &[u8]) -> Outcome {
    /// The slots of the lost frame hold nothing any more. Nothing is known of a frame without `header`: every
    /// slot that had a frame may be one it was to refresh.
    fn lose(slots: &mut [Slot; 8], flags: u8, header: Option<u8>) {
        for slot in slots_of(flags) {
            if header.is_some() || slots[slot] != Slot::Empty {
                slots[slot] = Slot::Lost(header);
            }
        }
    }

    /// A frame without all its tile groups is lost where the next frame begins, a new sequence, or the end
    /// of the unit is.
    fn close(slots: &mut [Slot; 8], unfinished: &mut Option<&Frame>, lost: &mut Vec<(u8, ParseLoss)>) {
        if let Some(frame) = unfinished.take() {
            lose(slots, frame.refresh, Some(frame.id));
            lost.push((frame.refresh, ParseLoss::Tiles));
        }
    }

    let mut out = Outcome::default();
    let mut slots = [Slot::Empty; 8];
    let mut sequence = None;
    for unit in &stream.units {
        let before = out.lost.len();
        let mut unfinished = None;
        for frame in unit {
            if frame.damage == Damage::Sequence {
                (sequence, slots, unfinished) = (None, [Slot::Empty; 8], None);
                out.lost.push((0xff, ParseLoss::SequenceHeader));
                break;
            }
            if frame.sequence.is_some() && frame.sequence != sequence {
                close(&mut slots, &mut unfinished, &mut out.lost);
                (sequence, slots) = (frame.sequence, [Slot::Empty; 8]);
            }
            if frame.damage == Damage::Metadata {
                out.lost.push((0, ParseLoss::Metadata));
            }
            if frame.damage == Damage::Size {
                unfinished = None;
                lose(&mut slots, 0xff, None);
                out.lost.push((0xff, ParseLoss::Obu));
                break;
            }
            close(&mut slots, &mut unfinished, &mut out.lost);
            if frame.damage == Damage::MissingHeader {
                lose(&mut slots, 0xff, None);
                out.lost.push((0xff, ParseLoss::Tiles));
                continue;
            }
            // Nothing is read of a frame without a sequence header, not even that its header is damaged.
            if sequence.is_none() {
                continue;
            }
            if frame.damage == Damage::Header {
                lose(&mut slots, 0xff, None);
                out.lost.push((0xff, ParseLoss::FrameHeader));
                continue;
            }
            if let Kind::Show(slot) = frame.kind {
                let slot = slots[usize::from(slot)];
                match slot {
                    Slot::Empty => {}
                    Slot::Frame(id) if frame.damage != Damage::Refused => {
                        out.shown.push(id);
                        if keys.contains(&id) {
                            slots = [slot; 8];
                        }
                    }
                    Slot::Frame(id) | Slot::Lost(Some(id)) => {
                        // A key frame that is shown is the frame of every slot from there on (AV1 7.21).
                        let flags = if keys.contains(&id) { 0xff } else { 0 };
                        lose(&mut slots, flags, Some(id));
                        out.lost.push((flags, ParseLoss::Shown));
                    }
                    Slot::Lost(None) => {
                        lose(&mut slots, 0xff, None);
                        out.lost.push((0xff, ParseLoss::Shown));
                    }
                }
                continue;
            }
            // The references: those the header needs to be read, then those the frame is predicted from.
            let refs = refidx[&frame.id].map(|slot| slots[usize::from(slot)]);
            let refs = if frame.kind == Kind::Inter { &refs[..] } else { &[] };
            let read = if frame.short { &slots[..] } else { refs };
            if read.contains(&Slot::Empty) {
                slots_of(frame.refresh).for_each(|slot| slots[slot] = Slot::Empty);
                continue;
            }
            if read.contains(&Slot::Lost(None)) {
                // Its header is read as far as the slots it was to refresh: all of them held it, also one that
                // had no frame yet.
                slots_of(frame.refresh).for_each(|slot| slots[slot] = Slot::Lost(None));
                out.lost.push((frame.refresh, ParseLoss::Reference));
                continue;
            }
            if frame.damage == Damage::MissingTiles {
                unfinished = Some(frame);
                continue;
            }
            let order = frame.damage == Damage::TileOrder;
            let fails = matches!(frame.damage, Damage::Tile | Damage::Refused | Damage::Failed);
            let reference = refs.iter().any(|slot| matches!(slot, Slot::Lost(_)));
            if order || fails || reference {
                lose(&mut slots, frame.refresh, Some(frame.id));
                out.lost.push((frame.refresh, if order { ParseLoss::Tiles } else { ParseLoss::Frame }));
                continue;
            }
            let ids = refs.iter().map(|slot| if let Slot::Frame(id) = slot { *id } else { unreachable!() });
            out.decoded.push((frame.id, ids.collect()));
            slots_of(frame.refresh).for_each(|slot| slots[slot] = Slot::Frame(frame.id));
        }
        close(&mut slots, &mut unfinished, &mut out.lost);
        out.errors.push(out.lost.len() > before);
    }
    out
}

/// Numbers that look random (xorshift).
struct Random(u64);

impl Random {
    /// A number below `end`.
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % end
    }

    fn one_in(&mut self, count: u64) -> bool {
        self.below(count) == 0
    }
}

/// A valid stream of random frames, some of them damaged.
fn random_stream(random: &mut Random) -> Stream {
    let mut stream = Stream {
        order_hints: random.one_in(2),
        tiles: 1 + random.below(2) as u8,
        delimiters: !random.one_in(3),
        units: Vec::new(),
    };
    let damage_one_in = 3 + random.below(12);
    let mut level = 0;
    let mut slots = [0u8; 8];
    let mut keys = Vec::new();
    let mut id = 0;
    for _ in 0..8 + random.below(16) {
        let mut unit = Vec::new();
        for _ in 0..1 + random.below(3) {
            let first = id == 0;
            id += 1;
            let mut frame = Frame {
                kind: match random.below(14) {
                    _ if first => Kind::Key,
                    0 | 1 => Kind::Key,
                    2 => Kind::IntraOnly,
                    3 | 4 => Kind::Show(random.below(8) as u8),
                    _ => Kind::Inter,
                },
                id,
                show_frame: first || !random.one_in(3),
                refresh: random.below(256) as u8 & random.below(256) as u8,
                refs: std::array::from_fn(|_| random.below(8) as u8),
                short: false,
                error_resilient: random.one_in(3),
                primary_ref_frame: random.below(8) as u8,
                split: random.one_in(2),
                sequence: None,
                repeated: false,
                damage: Damage::No,
            };
            let shown_key = frame.kind == Kind::Key && frame.show_frame;
            match frame.kind {
                Kind::Show(slot) => {
                    let shown = slots[usize::from(slot)];
                    frame.refresh = if keys.contains(&shown) { 0xff } else { 0 };
                    slots_of(frame.refresh).for_each(|slot| slots[slot] = shown);
                }
                _ => {
                    if shown_key {
                        frame.refresh = 0xff;
                    }
                    slots_of(frame.refresh).for_each(|slot| slots[slot] = id);
                }
            }
            if frame.kind == Kind::Key {
                keys.push(id);
            }
            frame.short = frame.kind == Kind::Inter && stream.order_hints && random.one_in(3);
            if first || random.one_in(if shown_key { 2 } else { 20 }) {
                if shown_key && random.one_in(4) {
                    level ^= 1;
                }
                frame.sequence = Some(level);
                frame.repeated = frame.split && random.one_in(2);
            }
            if random.one_in(damage_one_in) {
                let tiles = !matches!(frame.kind, Kind::Show(_));
                frame.damage = match random.below(10) {
                    0 if tiles => Damage::Tile,
                    1 if tiles => Damage::MissingTiles,
                    2 if tiles && frame.split && stream.tiles == 2 => Damage::TileOrder,
                    // Behind a lost frame of the same unit, its tile groups would pass for those of that frame.
                    3 if tiles && frame.split && unit.is_empty() => Damage::MissingHeader,
                    4 if frame.sequence.is_some() => Damage::Sequence,
                    5 if tiles => Damage::Failed,
                    6 => Damage::Refused,
                    7 => Damage::Metadata,
                    8 => Damage::Size,
                    _ => Damage::Header,
                };
            }
            unit.push(frame);
        }
        stream.units.push(unit);
    }
    stream
}

fn sink_of(stream: &Stream) -> TestSink {
    let with = |damage| {
        let frames = stream.units.iter().flatten().filter(|frame| frame.damage == damage);
        frames.map(|frame| frame.id).collect()
    };
    TestSink { refused: with(Damage::Refused), failed: with(Damage::Failed), ..Default::default() }
}

fn check(stream: &Stream, what: &str) {
    // The whole stream: every frame comes out. What each is predicted from is what it has to be predicted
    // from in the damaged stream.
    let (whole, refidx) = parse(&stream.bytes(true), TestSink::default(), 1, 1);
    let frames = || stream.units.iter().flatten().filter(|frame| !matches!(frame.kind, Kind::Show(_)));
    assert_eq!(whole.decoded.len(), frames().count(), "{what}: the whole stream: {stream:#?}");
    assert!(!whole.errors.contains(&true), "{what}: the whole stream: {stream:#?}");
    let truth: HashMap<_, _> = whole.decoded.into_iter().collect();
    let keys: Vec<u8> = frames().filter(|frame| frame.kind == Kind::Key).map(|frame| frame.id).collect();
    let expected = expect(stream, &refidx, &keys);
    let damaged = stream.bytes(false);
    for (threads, frames) in [(1, 1), (3, 1), (2, 2), (4, 4)] {
        let (outcome, _) = parse(&damaged, sink_of(stream), threads, frames);
        let how = format!("{what}, {threads} threads, {frames} frames in parse");
        for (id, refs) in &outcome.decoded {
            assert_eq!(refs, &truth[id], "{how}: frame {id} is predicted from other frames: {stream:#?}");
        }
        assert_eq!(outcome.decoded, expected.decoded, "{how}: {stream:#?}");
        assert_eq!(outcome.shown, expected.shown, "{how}: {stream:#?}");
        if frames == 1 {
            assert_eq!(outcome, expected, "{how}: {stream:#?}");
        }
    }
}

#[test]
fn no_picture_is_predicted_from_a_frame_that_was_to_be_replaced() {
    std::thread::scope(|scope| {
        for part in 1..=4 {
            scope.spawn(move || {
                let mut random = Random(0x2545_f491_4f6c_dd1d * part);
                for number in 0..400 {
                    check(&random_stream(&mut random), &format!("part {part}, stream {number}"));
                }
            });
        }
    });
}

/// A stream from its middle on, with a frame in the first slot alone. That one is lost before its header is
/// read, and so is the frame predicted from it. The slot this frame was to refresh had no frame yet, and it
/// holds a lost one from there on: the next frame, which names it, is lost and not skipped.
#[test]
fn a_slot_that_had_no_frame_holds_the_lost_frame_that_was_to_refresh_it() {
    let frame = |id, kind, refresh, slot, damage| Frame {
        kind,
        id,
        show_frame: true,
        refresh,
        refs: [slot; 7],
        short: false,
        error_resilient: false,
        primary_ref_frame: 7,
        split: false,
        sequence: (id == 1).then_some(0),
        repeated: false,
        damage,
    };
    let frames = [
        frame(1, Kind::IntraOnly, 0b0001, 0, Damage::No),
        frame(2, Kind::IntraOnly, 0b0001, 0, Damage::Header),
        frame(3, Kind::Inter, 0b0010, 0, Damage::No),
        frame(4, Kind::Inter, 0b0100, 1, Damage::No),
        frame(5, Kind::Key, 0xff, 0, Damage::No),
    ];
    let units = frames.map(|frame| vec![frame]).to_vec();
    check(&Stream { order_hints: false, tiles: 1, delimiters: true, units }, "a start in the middle");
}
