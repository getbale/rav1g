// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! What is read from a stream does not depend on the threads that read it (`parse_tasks.rs` of
//! `third_party/rav1d`).
//!
//! Streams made here at random have what ties the work of the threads together: frames that load the CDFs
//! another frame saves (AV1 7.20), project the motion vectors of other frames (7.9) and read their segment
//! ids (5.11.21), and frames of several tiles. The data of the tiles is random, too: it decodes to blocks of
//! every kind. One thread parses a stream, then several do, with one and with several frames in parse, while
//! some of them are held up now and then, and in some streams the sink fails a frame, in a tile or at its end,
//! with which the frames fail that refer to it. What the sink is handed has to be the same every time, and its
//! calls have to come as [`ParseSink`] says.

use std::array;
use std::cell::UnsafeCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::thread::{self, ThreadId};
use std::time::Duration;

use rav1d::include::dav1d::headers::Rav1dFrameHeader;
use rav1d::parse::{
    ParseBlock, ParseFailure, ParseFrame, ParsePalette, ParseSettings, ParseSink, ParseSuperblock, ParseTile, ParseTxb,
    Parser,
};
use rav1d::parse_stats;
use rav1g_parse::record::{self, RecordFrame};
use rav1g_sys::MB_MODE_INFO;

mod common;

use common::{Bits, FRAME, Random, SEQUENCE_HEADER, TEMPORAL_DELIMITER, push_obu, unless_it_hangs};

/// `frame_type` (AV1 6.8.2).
const KEY: u8 = 0;
const INTER: u8 = 1;
const INTRA_ONLY: u8 = 2;

/// The zeros behind the random data of a tile, for each 64x64 samples of it.
const ZEROS: usize = 2000;

/// `OrderHintBits`. No stream is so long that an order hint wraps.
const ORDER_HINT_BITS: u32 = 7;

/// `base_q_idx` of the frame with a number in its stream, by which the sink knows it. No segment of it is
/// lossless.
fn base_q_idx(number: usize) -> u8 {
    20 + 8 * number as u8
}

/// A frame that is in a reference slot.
#[derive(Clone, Copy, Default)]
struct Reference {
    order_hint: u32,
    /// Neither the frame nor one it refers to fails.
    stands: bool,
}

struct Stream {
    /// What is sent for each frame: its OBU and those in front of it.
    frames: Vec<Vec<u8>>,
    /// By the number of a frame: the sink fails it. It has no room for the coefficients of a transform block in
    /// this row or below it (in units of 4 samples), and a frame without such a block fails at its end.
    fails: Vec<Option<i32>>,
    /// By the number of a frame: [`Reference::stands`].
    stands: Vec<bool>,
}

/// Writes a random stream, frame by frame.
struct Writer<'a> {
    random: &'a mut Random,
    width: u32,
    height: u32,
    /// The size of a superblock in luma samples.
    sb_size: u32,
    /// The order hints go up and down around this one.
    order: u32,
    slots: [Reference; 8],
    fails: Vec<Option<i32>>,
    stands: Vec<bool>,
}

impl Writer<'_> {
    fn flip(&mut self) -> bool {
        self.random.one_in(2)
    }

    /// A number of `count` bits.
    fn any(&mut self, count: u32) -> u32 {
        self.random.below(1 << count) as u32
    }

    fn sequence_header(&mut self) -> Vec<u8> {
        let mut b = Bits::default();
        // seq_profile, still_picture, reduced_still_picture_header, timing_info_present_flag,
        // initial_display_delay_present_flag, operating_points_cnt_minus_1, operating_point_idc, seq_level_idx
        b.put(0u8, 3 + 1 + 1 + 1 + 1 + 5 + 12 + 5);
        // The largest frame, with 16 bits for each side.
        b.put(0xffu8, 4 + 4);
        b.put(self.width - 1, 16);
        b.put(self.height - 1, 16);
        // frame_id_numbers_present_flag
        b.put(0u8, 1);
        b.put(self.sb_size == 128, 1);
        // enable_filter_intra, enable_intra_edge_filter, enable_interintra_compound, enable_masked_compound
        b.put(self.any(4), 4);
        // enable_warped_motion, enable_dual_filter
        b.put(self.any(1), 2);
        // enable_order_hint, enable_jnt_comp, enable_ref_frame_mvs
        b.put(1u8, 1);
        b.put(self.any(1), 1);
        b.put(1u8, 1);
        // seq_choose_screen_content_tools, seq_force_screen_content_tools
        b.put(0u8, 2);
        b.put(ORDER_HINT_BITS - 1, 3);
        // enable_superres, enable_cdef, enable_restoration; high_bitdepth, mono_chrome,
        // color_description_present_flag, color_range, chroma_sample_position, separate_uv_delta_q;
        // film_grain_params_present
        b.put(0u8, 3 + 1 + 1 + 1 + 1 + 2 + 1 + 1);
        b.end()
    }

    /// The payload of a frame OBU. `fails`: [`Stream::fails`].
    fn frame(&mut self, fails: Option<i32>) -> Vec<u8> {
        let mut b = Bits::default();
        let first = self.fails.is_empty();
        let kind = match self.random.below(16) {
            _ if first => KEY,
            0 => KEY,
            1 => INTRA_ONLY,
            _ => INTER,
        };
        let inter = kind == INTER;
        let show_frame = first || !self.random.one_in(3);
        let shown_key = kind == KEY && show_frame;
        let error_resilient = shown_key || self.random.one_in(8);
        self.order += self.random.below(3) as u32;
        let order_hint = self.order + self.random.below(6) as u32;
        assert!(order_hint < 1 << ORDER_HINT_BITS);
        // show_existing_frame
        b.put(0u8, 1);
        b.put(kind, 2);
        b.put(show_frame, 1);
        if !show_frame {
            // showable_frame
            b.put(1u8, 1);
        }
        if !shown_key {
            b.put(error_resilient, 1);
        }
        // disable_cdf_update, frame_size_override_flag
        b.put(0u8, 2);
        b.put(order_hint, ORDER_HINT_BITS);
        // primary_ref_frame; 7: none.
        let primary = if inter && !error_resilient && !self.random.one_in(5) { self.random.below(7) as u8 } else { 7 };
        if inter && !error_resilient {
            b.put(primary, 3);
        }
        let refresh: u32 = match self.random.below(5) {
            _ if shown_key => 0xff,
            0 => 0,
            _ => 1 << self.any(3) | 1 << self.any(3),
        };
        if !shown_key {
            b.put(refresh, 8);
            if error_resilient {
                self.slots.iter().for_each(|slot| b.put(slot.order_hint, ORDER_HINT_BITS));
            }
        }
        let refs: [usize; 7] = array::from_fn(|_| self.any(3) as usize);
        if inter {
            // frame_refs_short_signaling
            b.put(0u8, 1);
            refs.iter().for_each(|&slot| b.put(slot as u32, 3));
            // render_and_frame_size_different
            b.put(0u8, 1);
            // allow_high_precision_mv
            b.put(self.any(1), 1);
            let is_filter_switchable = self.flip();
            b.put(is_filter_switchable, 1);
            if !is_filter_switchable {
                // interpolation_filter
                b.put(self.any(2), 2);
            }
            // is_motion_mode_switchable
            b.put(self.any(1), 1);
            if !error_resilient {
                // use_ref_frame_mvs
                b.put(!self.random.one_in(4), 1);
            }
        } else {
            // render_and_frame_size_different
            b.put(0u8, 1);
        }
        // disable_frame_end_update_cdf
        b.put(self.random.one_in(6), 1);
        let tiles = self.tile_info(&mut b);
        b.put(base_q_idx(self.fails.len()), 8);
        // DeltaQYDc, DeltaQUDc, DeltaQUAc, using_qmatrix
        b.put(0u8, 1 + 1 + 1 + 1);
        self.segmentation_params(&mut b, primary != 7);
        // delta_q_present, loop_filter_level[2], loop_filter_sharpness, loop_filter_delta_enabled
        b.put(0u8, 1 + 12 + 3 + 1);
        // tx_mode_select
        b.put(self.any(1), 1);
        if inter {
            let reference_select = self.flip();
            b.put(reference_select, 1);
            if reference_select && skip_mode_allowed(order_hint, refs.map(|slot| self.slots[slot].order_hint)) {
                // skip_mode_present
                b.put(self.any(1), 1);
            }
        }
        // reduced_tx_set
        b.put(self.any(1), 1);
        if inter {
            // is_global of the seven references
            b.put(0u8, 7);
        }
        let stands = fails.is_none() && (!inter || refs.iter().all(|&slot| self.slots[slot].stands));
        self.fails.push(fails);
        self.stands.push(stands);
        for (slot, reference) in self.slots.iter_mut().enumerate() {
            if refresh >> slot & 1 != 0 {
                *reference = Reference { order_hint, stands };
            }
        }
        b.align();
        let mut payload = b.bytes;
        self.tile_group(&mut payload, tiles);
        payload
    }

    /// `tile_info` (5.9.15). Returns the number of tiles.
    fn tile_info(&mut self, b: &mut Bits) -> usize {
        // uniform_tile_spacing_flag
        b.put(1u8, 1);
        let one_tile = self.flip();
        let (mut tiles, mut bits) = (1, 0);
        for side in [self.width, self.height] {
            let superblocks = side.div_ceil(self.sb_size);
            // The columns are doubled as often as a bit says, and then the rows: until there is a tile for each
            // superblock at most.
            let most = superblocks.next_power_of_two().trailing_zeros();
            let log2 = if one_tile { 0 } else { most.min(self.any(2)) };
            (0..log2).for_each(|_| b.put(1u8, 1));
            if log2 < most {
                b.put(0u8, 1);
            }
            tiles *= superblocks.div_ceil(superblocks.div_ceil(1 << log2));
            bits += log2;
        }
        if bits != 0 {
            // context_update_tile_id, tile_size_bytes_minus_1
            b.put(self.random.below(tiles.into()) as u32, bits);
            b.put(3u8, 2);
        }
        tiles as usize
    }

    /// `segmentation_params` (5.9.14): eight segments, each with a quantizer index of its own.
    fn segmentation_params(&mut self, b: &mut Bits, has_primary: bool) {
        let segmentation_enabled = !self.random.one_in(3);
        b.put(segmentation_enabled, 1);
        if !segmentation_enabled {
            return;
        }
        if has_primary {
            let update_map = !self.random.one_in(3);
            b.put(update_map, 1);
            if update_map {
                // segmentation_temporal_update
                b.put(!self.random.one_in(3), 1);
            }
            // segmentation_update_data
            b.put(1u8, 1);
        }
        for segment in 0..8u8 {
            // SEG_LVL_ALT_Q, and none of the seven others.
            b.put(1u8, 1);
            b.put(2 * segment, 9);
            b.put(0u8, 7);
        }
    }

    /// `tile_group_obu` (5.11.1) with all tiles.
    fn tile_group(&mut self, out: &mut Vec<u8>, tiles: usize) {
        if tiles > 1 {
            // tile_start_and_end_present_flag, byte_alignment
            out.push(0);
        }
        // The rest of a tile is made of zeros, of which its blocks take few: a tile that reads more than its data
        // fails.
        let areas = (self.width.div_ceil(64) as usize * self.height.div_ceil(64) as usize).div_ceil(tiles);
        let random = areas * (50 + self.random.below(800) as usize);
        let size = random + areas * ZEROS;
        for tile in 0..tiles {
            if tile + 1 < tiles {
                out.extend((size as u32 - 1).to_le_bytes());
            }
            out.extend((0..random).map(|_| self.random.below(256) as u8));
            out.resize(out.len() + size - random, 0);
        }
    }
}

/// `skipModeAllowed` (5.9.22): there is a reference before the frame, and one behind it or another one before.
fn skip_mode_allowed(order_hint: u32, refs: [u32; 7]) -> bool {
    let before = refs.iter().filter(|&&hint| hint < order_hint).max();
    before.is_some_and(|before| refs.iter().any(|hint| hint > &order_hint || hint < before))
}

fn random_stream(random: &mut Random) -> Stream {
    let (width, height) = (64 + random.below(512) as u32, 256 + random.below(768) as u32);
    let sb_size = if random.one_in(3) { 128 } else { 64 };
    let some_fail = random.one_in(3);
    let slots = Default::default();
    let mut writer = Writer { random, width, height, sb_size, order: 0, slots, fails: Vec::new(), stands: Vec::new() };
    let mut frames = Vec::new();
    for number in 0..12 + writer.random.below(9) {
        let mut out = Vec::new();
        push_obu(&mut out, TEMPORAL_DELIMITER, 0, &[], 0);
        if number == 0 {
            push_obu(&mut out, SEQUENCE_HEADER, 0, &writer.sequence_header(), 0);
        }
        // Half of the rows are below the frame.
        let row = writer.random.below(u64::from(height) / 2) as i32;
        let fails = (some_fail && writer.random.one_in(8)).then_some(row);
        push_obu(&mut out, FRAME, 0, &writer.frame(fails), 0);
        frames.push(out);
    }
    Stream { frames, fails: writer.fails, stands: writer.stands }
}

/// What the parser has handed over for a tile, summed up (FNV-1a over 64-bit words), and which of its calls
/// have come.
#[derive(Default)]
struct Tile {
    sum: u64,
    begun: bool,
    ended: bool,
    finished: bool,
}

impl Tile {
    fn add(&mut self, words: impl IntoIterator<Item = u64>) {
        for word in words {
            self.sum = (self.sum ^ word).wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
}

struct Frame {
    number: usize,
    hdr: Rav1dFrameHeader,
    mi_cols: i32,
    mi_rows: i32,
    tile_tasks: bool,
    tiles: Vec<Mutex<Tile>>,
    failure: OnceLock<ParseFailure>,
    /// It has ended, and how.
    end: OnceLock<bool>,
}

impl Frame {
    fn tile(&self, tile: usize) -> MutexGuard<'_, Tile> {
        assert!(self.end.get().is_none(), "a call of a tile behind the end of its frame");
        self.tiles[tile].try_lock().expect("one thread at a time is in a tile")
    }
}

#[derive(Default)]
struct TestSink {
    frames: RwLock<Vec<Arc<Frame>>>,
    /// [`Stream::fails`].
    fails: Vec<Option<i32>>,
    /// With one frame in parse: the thread that sends the data, on which every frame ends.
    frames_end_on: Option<ThreadId>,
    /// Threads are held up at random, and there is work for those that have none (`ParseSink::idle_work`).
    /// 0: neither.
    seed: u64,
    idle_work: AtomicUsize,
    idle_work_done: AtomicUsize,
    /// The parser has no frame.
    flushed: AtomicBool,
}

impl TestSink {
    fn frame(&self, frame: usize) -> Arc<Frame> {
        self.frames.read().unwrap()[frame].clone()
    }

    /// A frame that ends, on the thread it has to end on.
    fn ending(&self, frame: usize) -> Arc<Frame> {
        let here = thread::current().id();
        assert!(self.frames_end_on.is_none_or(|thread| thread == here), "a frame ends on the thread of the call");
        self.frame(frame)
    }
}

impl ParseSink for TestSink {
    fn frame_begin(&self, frame: &ParseFrame<'_>) -> Result<usize, ()> {
        let tiles = usize::from(frame.frame_hdr.tiling.cols) * usize::from(frame.frame_hdr.tiling.rows);
        let number = |frame: &Rav1dFrameHeader| (0..self.fails.len()).find(|&n| base_q_idx(n) == frame.quant.yac);
        let frames = &mut *self.frames.write().unwrap();
        frames.push(Arc::new(Frame {
            number: number(frame.frame_hdr).expect("a frame of the stream"),
            hdr: frame.frame_hdr.clone(),
            mi_cols: frame.bw,
            mi_rows: frame.bh,
            tile_tasks: frame.tile_tasks,
            tiles: (0..tiles).map(|_| Mutex::default()).collect(),
            failure: OnceLock::new(),
            end: OnceLock::new(),
        }));
        Ok(frames.len() - 1)
    }

    fn tile_begin(&self, frame: usize, tile: &ParseTile) -> usize {
        let frame = self.frame(frame);
        let mut state = frame.tile(tile.index);
        assert!(!std::mem::replace(&mut state.begun, true), "a tile begins once");
        state.add([tile.col_start, tile.col_end, tile.row_start, tile.row_end].map(|at| at as u64));
        tile.index
    }

    fn block(&self, frame: usize, tile: usize, block: &ParseBlock<'_>) {
        let frame = self.frame(frame);
        let record_frame =
            RecordFrame { hdr: &frame.hdr, mi_cols: frame.mi_cols, mi_rows: frame.mi_rows, has_chroma: true };
        let mut mi = MB_MODE_INFO::default();
        record::fill(&mut mi, &record_frame, block, false);
        // SAFETY: all bytes of the record are initialized fields.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const mi).cast::<u8>(), size_of::<MB_MODE_INFO>()) };
        frame.tile(tile).add(bytes.as_chunks().0.iter().map(|word| u64::from_le_bytes(*word)));
    }

    fn txb(&self, frame: usize, tile: usize, txb: &ParseTxb) -> *mut i32 {
        thread_local!(static COEFFICIENTS: UnsafeCell<[i32; 1024]> = const { UnsafeCell::new([0; 1024]) });
        let frame = self.frame(frame);
        if self.fails[frame.number].is_some_and(|row| txb.y4 >= row) {
            return ptr::null_mut();
        }
        frame.tile(tile).add([txb.x4 as u64, txb.y4 as u64, txb.plane.into(), txb.eob.into()]);
        COEFFICIENTS.with(|coefficients| coefficients.get().cast())
    }

    fn palette(&self, _: usize, _: usize, _: &ParsePalette<'_>) {
        unreachable!("the streams have no screen content tools");
    }

    fn superblock(&self, frame: usize, tile: usize, superblock: &ParseSuperblock<'_>) {
        let state = self.frame(frame);
        let mut tile_state = state.tile(tile);
        tile_state.add([superblock.x4 as u64, superblock.y4 as u64]);
        if self.seed == 0 {
            return;
        }
        // With the tile held, so that another thread in it would be seen.
        let place = [frame, tile, superblock.x4 as usize, superblock.y4 as usize];
        let seed = place.iter().fold(self.seed, |seed, &at| (seed ^ at as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut random = Random(seed | 1);
        if random.one_in(30) {
            thread::sleep(Duration::from_micros(random.below(300)));
        }
        if random.one_in(6) {
            self.idle_work.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn tile_end(&self, frame: usize, tile: usize) {
        let frame = self.frame(frame);
        let mut state = frame.tile(tile);
        assert!(state.begun && !std::mem::replace(&mut state.ended, true), "a tile that has begun ends once");
    }

    fn tile_finish(&self, frame: usize, tile: usize) {
        let frame = self.frame(frame);
        let mut state = frame.tile(tile);
        assert!(frame.tile_tasks && !std::mem::replace(&mut state.finished, true), "a tile is finished once");
    }

    fn idle_work_pending(&self) -> bool {
        self.idle_work.load(Ordering::Relaxed) != 0
    }

    fn idle_work(&self) -> bool {
        let take = |left: usize| left.checked_sub(1);
        let taken = self.idle_work.try_update(Ordering::SeqCst, Ordering::SeqCst, take).is_ok();
        if taken {
            thread::sleep(Duration::from_micros(20));
            assert!(!self.flushed.load(Ordering::SeqCst), "a flush waits for every thread");
            self.idle_work_done.fetch_add(1, Ordering::SeqCst);
        }
        taken
    }

    fn frame_failed(&self, frame: usize, failure: &ParseFailure) {
        self.ending(frame).failure.set(*failure).expect("a frame fails once");
    }

    fn frame_end(&self, frame: usize, ok: bool) -> bool {
        let frame = self.ending(frame);
        for tile in &frame.tiles {
            let tile = tile.try_lock().expect("no thread is in a tile of a frame that ends");
            assert!(!ok || tile.ended && tile.finished == frame.tile_tasks, "a frame ends behind its tiles");
        }
        let stands = ok && self.fails[frame.number].is_none();
        frame.end.set(stands).expect("a frame ends once");
        stands
    }
}

/// How a stream is parsed.
#[derive(Clone, Copy, Debug)]
struct Way {
    threads: u16,
    frames: u16,
    tile_keeps_thread: bool,
    /// [`TestSink::seed`].
    seed: u64,
    /// A frame is sent when the one before it has ended. Without it two are sent with each call.
    one_by_one: bool,
    /// The parser is flushed behind this many frames, and starts again with the first.
    flush_behind: Option<usize>,
}

/// The sums of the tiles of the frames that stand, with the numbers of the frames, and how much work of the
/// sink threads without any did.
fn parse(stream: &Stream, way: Way) -> (Vec<(usize, Vec<u64>)>, usize) {
    let frames_end_on = (way.frames == 1).then(|| thread::current().id());
    let sink = Arc::new(TestSink { fails: stream.fails.clone(), frames_end_on, seed: way.seed, ..Default::default() });
    let settings = ParseSettings {
        threads: way.threads,
        frames: way.frames,
        lf_masks: false,
        tile_keeps_thread: way.tile_keeps_thread,
        ..Default::default()
    };
    let parser = Parser::new(&settings, sink.clone()).unwrap();
    // Returns whether a call said that a frame has failed.
    let send = |frames: &[Vec<u8>]| {
        let mut failed = false;
        for call in frames.chunks(if way.one_by_one { 1 } else { 2 }) {
            failed |= parser.send(&call.concat()).is_err();
            if way.one_by_one {
                parser.wait();
            }
        }
        failed
    };
    let mut failed = false;
    if let Some(frames_before) = way.flush_behind {
        failed |= send(&stream.frames[..frames_before]);
        parser.flush();
        sink.flushed.store(true, Ordering::SeqCst);
        let dropped = std::mem::take(&mut *sink.frames.write().unwrap());
        assert!(dropped.iter().all(|frame| frame.end.get().is_some()), "a flush ends every frame");
        sink.idle_work.store(0, Ordering::SeqCst);
        sink.flushed.store(false, Ordering::SeqCst);
    }
    failed |= send(&stream.frames);
    parser.wait();
    drop(parser);
    let sink = Arc::into_inner(sink).expect("the threads end with the parser");
    let frames = sink.frames.into_inner().unwrap();
    for frame in &frames {
        let (end, stands) = (*frame.end.get().expect("every frame has ended"), stream.stands[frame.number]);
        // The parse of a frame that refers to a failed one can have ended before that of the other. The sink takes
        // it for what it is then, as the host does.
        let right = if way.one_by_one { end == stands } else { end || !stands };
        assert!(right, "frame {} has ended with {end}: {:?}", frame.number, frame.failure);
    }
    assert!(!failed || stream.fails.iter().any(Option::is_some), "no call fails when no frame does");
    let sums = |frame: &Arc<Frame>| (frame.number, frame.tiles.iter().map(|tile| tile.lock().unwrap().sum).collect());
    let stand = frames.iter().filter(|frame| frame.end.get() == Some(&true) && stream.stands[frame.number]);
    (stand.map(sums).collect(), sink.idle_work_done.into_inner())
}

#[test]
fn a_stream_is_read_the_same_by_every_number_of_threads() {
    parse_stats::set_enabled(true);
    let idle_work_done = AtomicUsize::new(0);
    thread::scope(|scope| {
        for part in 1..=4 {
            let idle_work_done = &idle_work_done;
            scope.spawn(move || {
                let mut random = Random(0x2545_f491_4f6c_dd1d * part);
                for number in 0..8 {
                    let stream = random_stream(&mut random);
                    let one_thread = Way {
                        threads: 1,
                        frames: 1,
                        tile_keeps_thread: true,
                        seed: 0,
                        one_by_one: true,
                        flush_behind: None,
                    };
                    let (expected, _) = parse(&stream, one_thread);
                    let stand = (0..stream.stands.len()).filter(|&number| stream.stands[number]);
                    assert!(stand.eq(expected.iter().map(|frame| frame.0)), "part {part}, stream {number}");
                    for (threads, frames) in [(2, 1), (4, 1), (2, 2), (4, 2), (3, 3), (4, 4), (8, 4)] {
                        for tile_keeps_thread in [true, false] {
                            let sent = stream.frames.len() as u64;
                            let flush_behind = random.one_in(3).then(|| random.below(sent) as usize);
                            let seed = random.below(1 << 40) + 1;
                            let one_by_one = random.one_in(4);
                            let way = Way { threads, frames, tile_keeps_thread, seed, one_by_one, flush_behind };
                            let what = format!("part {part}, stream {number}, {way:?}");
                            let (sums, done) = unless_it_hangs(&what, || parse(&stream, way));
                            idle_work_done.fetch_add(done, Ordering::Relaxed);
                            for (sums, expected) in sums.iter().zip(&expected) {
                                assert_eq!(sums, expected, "{what}: a frame with the sums of its tiles");
                            }
                            assert_eq!(sums.len(), expected.len(), "{what}: the frames that stand");
                        }
                    }
                }
            });
        }
    });
    // The streams are of use only if their frames get in each other's way.
    let frames = parse_stats::take();
    let waited = |wait: fn(&parse_stats::FrameTimes) -> f64| frames.iter().filter(|times| wait(times) > 0.05).count();
    let (rows, cdfs) = (waited(|times| times.ref_wait), waited(|times| times.cdf_wait));
    let idle_work_done = idle_work_done.into_inner();
    println!(
        "{} frames; {rows} waited for the rows of a reference, {cdfs} for CDFs; idle work {idle_work_done}",
        frames.len()
    );
    assert!(rows > 100 && cdfs > 100 && idle_work_done > 100);
}
