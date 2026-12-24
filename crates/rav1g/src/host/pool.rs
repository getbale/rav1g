// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The pools of what a frame's parse writes for the stages (docs/phase2-rav1d.md, step 5): the mode info
//! records, the coefficients and the transform block records of all frames in flight come from one
//! buffer each, in pieces, as the parse proceeds. A frame holds what it uses, not a share that is sized
//! for the worst frame. (The entropy decoder of libaom, while it was a parser of the decoder, had a
//! share of each buffer for every slot; it left in step 6.)
//!
//! **Chunks and pieces.** A pool is divided into chunks: what a 64x64 area needs at worst, so a tile of
//! `c` such areas ("cells") never needs more than `c` chunks:
//!
//! | Pool | A chunk | Why |
//! | --- | --- | --- |
//! | mode info | 256 records | a block is 4x4 or larger |
//! | coefficients | 7680 values | at most 6144 per 64x64 of 4:2:0, with room for the unused end of a piece |
//! | transform block records | 384 records | 256 of luma, 64 of each chroma plane |
//!
//! A tile takes a piece when it needs room: up to [`PIECE_CHUNKS`] chunks that follow each other, fewer
//! when no such run is free, and never more than its cells that are not parsed yet. When the tile ends,
//! the chunks of its last piece that it did not write go back at once. The frame's pieces go back when
//! its GPU work is done, or when the frame fails.
//!
//! **Waiting.** A pool holds the worst case of one frame of the largest size, so a frame always fits
//! once the frames in front of it are through. Until then a tile that finds no chunk free waits for the
//! GPU to finish an older frame. With more than one frame in parse there is a second reason to wait:
//! the frames behind the oldest frame in parse cannot give anything back before that frame is
//! submitted, so they must leave it what it can still need. What a frame in parse can still need is
//! known as it goes: `held + cells that are not parsed`, at most what it was when the frame began (all
//! its cells) and never rising. The rule ([`Pools::take_growing`]): a frame takes chunks only while, for every
//! frame in parse in front of it, that frame's bound and what the frames behind that frame hold fit
//! the pool. The oldest frame in parse takes whatever is free. So frames that are parsed side by side
//! share the room the worst case leaves, which is nearly all of it: a second frame in parse costs no
//! memory, and waits for the first one only where the first one really is a worst case.
//!
//! When the oldest frame needs more and nothing in front can return a chunk, the pool can grow. The
//! indices of existing pieces stay fixed. New pieces use the new backing buffer, and the recording
//! sees a single buffer after the old pieces of the frame are copied across (pool_buffers.rs).
//!
//! **A pool below the worst case of a frame** (the same `AV1_LOW_MEMORY_*`: half the mode info pool,
//! four fifths of the coefficient pool; the rule is the same for every pool, by its own chunks).
//! Held against `held + cells that are not parsed`, a frame in front could need more than the pool
//! until half of it is parsed, and the frame behind it would wait that long for its first chunk,
//! though the pool is nearly empty (measured: 1.4 to 1.8 ms a 4K frame). Such a pool holds a frame
//! only if the frame needs less than a chunk a cell, so that is what the frame in front is left: for
//! its cells that are not parsed, their share of the pool (`cells not parsed * pool / cells of the
//! frame`, [`Frame::can_need`]). At its begin that is the whole pool, as `cells` is in a pool of the
//! worst case, and it falls as the frame is parsed. What this gives up: a frame that has more than
//! that share in its last part, behind a part with less, can find the room taken by the frame behind
//! it and need growth, where alone it would have fit. A frame whose cells are no more than the pool is held
//! against its cells, as ever. The waits are counted by pool (`-memstats`, [`Pools::take_stat_waits`]).
//!
//! **Two sets of pools.** A decoder for 4K is created with a set of pools of half the size a heavy stream needs
//! (`create::first_pool_chunks`), which holds what films use several times over. Whether a stream needs more shows in
//! time and not in chunks: a tile that waits costs nothing as long as the recording has a parsed frame to go on
//! with. So the pools count for how long tiles waited for a chunk while the recording waited for the parse of its
//! next frame ([`Pools::recording_waits`]), and take a twentieth of the other time off. At [`HELD_UP_LIMIT`] the thread that
//! waits, which has nothing else to do, allocates the second set ([`Growth::Set`]) without the lock of the pools, and the
//! frames that begin from then on take their pieces there. The frames in flight stay in the first set, whose
//! buffers go with the last of them. That happens once in the life of a decoder, and nothing is copied for it. The two
//! sets have nothing to do with each other: a frame waits for frames of its own set only, and those are in
//! front of it, so the rules above hold in each.
//!
//! A frame that is too large for the first set would have to let its pool grow, which takes a buffer for the worst
//! case and a copy. How much a frame needs shows when it begins, in its compressed size ([`BYTES_A_CHUNK`]) and in the
//! number of its tiles, of which each has chunks of its own: with a frame that may not fit, the change comes at once
//! ([`Pools::make_room`]).
//!
//! **The test switch** (`AV1_PARSER_OPTION_TEST_POOL_WAIT`, `-parseopt poolwait`). A pool that holds
//! the worst case is exhausted only by streams made for it, so the switch makes every stream a test
//! of the waits: a frame's first piece of a pool is given as always, and every piece after it counts
//! the pool as empty for as long as a frame in front holds anything of it. So a tile waits in the
//! middle of its parse, with pieces in hand, for the GPU to finish every older frame, and with more
//! than one frame in parse for the frames in parse in front as well. Nothing fails for it.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The pools.
pub(crate) const KINDS: usize = 3;
/// What a pool holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    ModeInfo = 0,
    Coefs = 1,
    Txb = 2,
}

impl Kind {
    pub(crate) const ALL: [Kind; KINDS] = [Kind::ModeInfo, Kind::Coefs, Kind::Txb];

    /// The pool's name in a log line.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::ModeInfo => "mode info",
            Kind::Coefs => "coefficient",
            Kind::Txb => "transform block",
        }
    }
}

/// Why a tile's take of a pool gave it nothing (`frame::take_piece`), for the report of its frame
/// (`PARSE FAILED`, `parse_failure.rs`). Nothing else reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TakeFailure {
    /// The decoder has no pools.
    NoPools,
    /// The tile has taken as many chunks of the pool as it has cells (a chunk is the worst case of a
    /// cell): it asks for more than it can need.
    NothingLeft,
    /// [`Take::Full`].
    Full,
    /// [`Take::Refused`]: the pool could not grow (memory budget, allocation).
    Refused,
    /// [`Take::Stopped`]: the decoder is released, stopped with a panic, or a flush drops the frames.
    Stopped,
}

impl TakeFailure {
    pub(crate) fn name(self) -> &'static str {
        match self {
            TakeFailure::NoPools => "no pools",
            TakeFailure::NothingLeft => "the tile has taken a chunk for each of its cells",
            TakeFailure::Full => "full",
            TakeFailure::Refused => "refused (could not grow)",
            TakeFailure::Stopped => "stopped (release, panic or flush)",
        }
    }
}

/// The mode info records of a chunk: a 64x64 area of 4x4 blocks.
pub(crate) const MODE_INFO_CHUNK: usize = crate::sys::MI_POOL_CHUNK_RECORDS;
/// AV1 5.11 limits a transform to 32x32 coded coefficients. The sink rounds the last
/// coefficient's index plus one up to four, within the transform's area. A 64x64 4:2:0
/// area therefore writes at most 6144 values. An append that needs another piece leaves
/// fewer than 1024 values unused. Even at one chunk per piece, a tile that already
/// holds as many chunks as it has cells always has room for its next transform.
pub(crate) const COEF_CHUNK: usize = 256 * 30;
const _: () = assert!(COEF_CHUNK - 32 * 32 >= 64 * 64 + 2 * 32 * 32);
/// The transform block records of a chunk: one for each 4x4 block of luma and of both chroma planes.
pub(crate) const TXB_CHUNK: usize = 384;
/// The items of a chunk, by [`Kind`].
pub(crate) const CHUNK_ITEMS: [usize; KINDS] = [MODE_INFO_CHUNK, COEF_CHUNK, TXB_CHUNK];
/// The chunks of a piece at most, by [`Kind`]: 0.9 MiB of mode info, 0.5 MiB of coefficients, 0.4 MiB of
/// transform block records. A stage that goes through a tile's records has a dispatch for each piece
/// that does not follow the one before it. A small pool has smaller pieces ([`Pools::piece`]).
pub(crate) const PIECE_CHUNKS: [usize; KINDS] = [16, 16, 64];
/// The pipeline slots a decoder has at most (`FrameThreadDataCount`): the frames that hold pieces.
const SLOTS: usize = 4;
/// The sets of pools a decoder can have: the one it is created with, and a larger one (see the module).
pub(crate) const SETS: usize = 2;
/// For how long tiles that wait for a chunk may hold up the recording before the decoder changes to its second set
/// of pools. The first frames of a stream come to 10 ms on the console's times (film, four frames in parse, nothing
/// recorded yet), a stream that is too heavy for the first set to 20 ms within the first five frames.
const HELD_UP_LIMIT: Duration = Duration::from_millis(20);
/// What the time without such a wait takes off: this part of it.
const HELD_UP_DECAY: u32 = 20;
/// The bytes of a frame's tiles that fill a chunk of coefficients, at the least: eight coefficients a byte. In the
/// streams measured, frames of more than 150 KB have 2.2 to 8.3, and those of more than 400 KB 2.9 to 5.3
/// (docs/memory.md).
const BYTES_A_CHUNK: usize = COEF_CHUNK / 8;

/// The sizes of a set of pools, by [`Kind`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PoolChunks {
    /// The chunks of each pool that the frames in parse share under the rule of [`Pools::take_growing`] (at most the
    /// total; what is above it is for the oldest frame in parse alone).
    pub rule: [usize; KINDS],
    /// All of them.
    pub total: [usize; KINDS],
}

/// The buffer of a pool a piece is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub set: usize,
    /// The buffer that took the place of the set's own when its pool ran out of chunks.
    pub grown: bool,
}

/// What a take asks its caller to allocate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Growth {
    /// A buffer of `chunks` chunks for a pool of the set that ran out. Under the lock of the pools.
    Pool { set: usize, kind: Kind, chunks: usize },
    /// The buffers of the second set. Without the lock of the pools.
    Set,
}

/// What [`Pools::take_growing`] gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Take {
    /// Chunks `first..first + chunks`.
    Piece { first: usize, chunks: usize, place: Place },
    /// The frame does not fit the pool.
    Full,
    /// The replacement buffer did not fit the memory budget or could not be allocated.
    Refused,
    /// The pools are closed: the decoder is being released, or it stopped with a panic; or a flush drops
    /// the frames in parse ([`Pools::set_flushing`]).
    Stopped,
}

/// A piece a frame holds.
#[derive(Clone, Copy)]
struct Piece {
    kind: Kind,
    grown: bool,
    first: u32,
    chunks: u32,
}

/// The chunks of one pool.
struct Chunks {
    /// The chunks a frame in parse behind another one is held against (the rule of [`Pools::take_growing`]).
    rule: usize,
    /// One bit a chunk, set while it is free.
    free: Vec<u64>,
    total: usize,
    free_count: usize,
    /// The most chunks that were in use at once.
    peak: usize,
    /// The same since the statistics last asked (`Pools::take_stat_peak`).
    stat_peak: usize,
}

impl Chunks {
    fn new(total: usize, rule: usize) -> Chunks {
        let mut free = vec![0u64; total.div_ceil(64)];
        for chunk in 0..total {
            free[chunk / 64] |= 1 << (chunk % 64);
        }
        Chunks { rule: rule.min(total), free, total, free_count: total, peak: 0, stat_peak: 0 }
    }

    fn is_free(&self, chunk: usize) -> bool {
        self.free[chunk / 64] & (1 << (chunk % 64)) != 0
    }

    /// Up to `want` free chunks that follow each other: the first run of `want`, or else the longest
    /// run there is (the first of that length).
    fn take(&mut self, want: usize) -> Option<(usize, usize)> {
        if self.free_count == 0 || want == 0 {
            return None;
        }
        let mut best: Option<(usize, usize)> = None;
        let mut chunk = 0;
        while chunk < self.total {
            let word = self.free[chunk / 64] >> (chunk % 64);
            if word == 0 {
                // Nothing free in the rest of this word.
                chunk = (chunk / 64 + 1) * 64;
                continue;
            }
            chunk += word.trailing_zeros() as usize;
            let first = chunk;
            while chunk < self.total && chunk - first < want && self.is_free(chunk) {
                chunk += 1;
            }
            let run = chunk - first;
            if best.is_none_or(|(_, len)| run > len) {
                best = Some((first, run));
                if run == want {
                    break;
                }
            }
        }
        let (first, run) = best?;
        for taken in first..first + run {
            self.free[taken / 64] &= !(1 << (taken % 64));
        }
        self.free_count -= run;
        self.peak = self.peak.max(self.total - self.free_count);
        self.stat_peak = self.stat_peak.max(self.total - self.free_count);
        Some((first, run))
    }

    fn give(&mut self, first: usize, chunks: usize) {
        for chunk in first..first + chunks {
            debug_assert!(!self.is_free(chunk), "a chunk is given back once");
            self.free[chunk / 64] |= 1 << (chunk % 64);
        }
        self.free_count += chunks;
    }

    fn grow(&mut self, total: usize) {
        self.free.resize(total.div_ceil(64), 0);
        self.give(self.total, total - self.total);
        self.total = total;
        self.rule = total;
    }
}

/// The pools of a set.
struct Set {
    chunks: [Chunks; KINDS],
    /// The pools that have grown, a bit each, and those of them whose first buffer is still in use.
    grown: u8,
    retiring: u8,
}

/// Where a decoder is between its two sets of pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    /// There is no second set, or not any more: the frames of the first one are through, or there was no memory.
    None,
    /// In the first set; the second one is there for the asking.
    Open,
    /// A thread allocates the second set.
    Allocating,
    /// Frames begin in the second set, and frames of the first one are in flight.
    Leaving,
}

/// The frame of a pipeline slot, as the pools see it.
struct Frame {
    /// Its place in decode order among the frames that hold pieces; 0: the slot has no frame.
    order: u64,
    /// The set of pools it takes its pieces from.
    set: usize,
    /// Its parse has not ended.
    in_parse: bool,
    /// The chunks it holds.
    held: [usize; KINDS],
    /// The most chunks it can hold when its parse has ended: what `held + cells not parsed` was at
    /// its lowest, the times it was looked at (in a pool below the frame's worst case: the share of
    /// the pool of the cells not parsed, [`Frame::can_need`]).
    bound: [usize; KINDS],
    /// Its cells.
    cells: usize,
    pieces: Vec<Piece>,
    /// Buffers prepared for recording on this slot, before or after growth.
    old_bindings: u8,
    new_bindings: u8,
    /// A growth refused for this frame is reported once, even when many tiles need it.
    refused: u8,
}

impl Frame {
    /// The chunks the frame is left for `remaining` cells that are not parsed, in a pool of which the
    /// frames in parse share `rule` chunks: a chunk a cell, which is the worst case, or in a pool that
    /// is smaller than the frame's cells the share of the pool those cells are of the frame, rounded
    /// up (see the module).
    fn can_need(&self, remaining: usize, rule: usize) -> usize {
        if self.cells <= rule { remaining } else { (remaining * rule).div_ceil(self.cells) }
    }
}

struct State {
    sets: [Set; SETS],
    /// The set of the frames that begin.
    current: usize,
    change: Change,
    /// The recording waits for the parse of the next frame.
    recording_waits: bool,
    /// The threads that wait for a chunk.
    tiles_waiting: u32,
    /// How long the two came together, up to `counted` ([`State::count`]). Only while the change is open.
    held_up: Duration,
    counted: Instant,
    frames: [Frame; SLOTS],
    /// The frames that have begun.
    begun: u64,
    stop: bool,
    /// A flush drops the frames in parse (`rav1g_decoder_flush`): until it is through, a take gives
    /// [`Take::Stopped`] and nothing waits, so that a tile that waits for room a frame in front holds
    /// returns and its thread parks, as the flush needs.
    flushing: bool,
    /// The test switch: see the module.
    test_wait: bool,
    /// The takes that waited, by [`Kind`]: for a chunk to come back from the GPU, and for a frame in
    /// front.
    waits: [[u64; 2]; KINDS],
    /// The same since the statistics last asked ([`Pools::take_stat_waits`]).
    stat_waits: [[u64; 2]; KINDS],
}

impl State {
    /// Brings `held_up` up to `now`, before anything it depends on changes.
    fn count(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.counted);
        self.counted = now;
        self.held_up = if self.recording_waits && self.tiles_waiting != 0 {
            self.held_up + passed
        } else {
            self.held_up.saturating_sub(passed / HELD_UP_DECAY)
        };
    }

    /// How much longer a tile that waits now may hold up the recording; `None`: it does not, or there is no other
    /// set to change to.
    fn change_due(&mut self) -> Option<Duration> {
        if self.change != Change::Open || !self.recording_waits {
            return None;
        }
        self.count(Instant::now());
        Some(HELD_UP_LIMIT.saturating_sub(self.held_up))
    }

    /// A thread begins to wait for a chunk, or has what it waited for.
    fn tile_waits(&mut self, waits: bool) {
        if self.change == Change::Open {
            self.count(Instant::now());
        }
        self.tiles_waiting = if waits { self.tiles_waiting + 1 } else { self.tiles_waiting - 1 };
    }

    /// Gives the buffers of the first set to `retire`, once, when frames begin in the second one and none of the first is
    /// left.
    fn leave_first_set(&mut self, mut retire: impl FnMut(Kind, Place)) {
        if self.change == Change::Leaving && self.frames_of(0).next().is_none() {
            self.change = Change::None;
            for kind in Kind::ALL {
                // A pool that has grown has retired its first buffer with the last frame that used it.
                retire(kind, Place { set: 0, grown: self.sets[0].grown & (1 << kind as usize) != 0 });
            }
        }
    }

    /// The frames of a set that hold pieces of it or are recorded with its buffers.
    fn frames_of(&self, set: usize) -> impl Iterator<Item = &Frame> {
        self.frames.iter().filter(move |frame| frame.order != 0 && frame.set == set)
    }
}

/// What the pools did, for the "MEMORY pools" line of a decoder's release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    /// The set in which frames begin, and the sizes of its pools now.
    pub set: usize,
    pub rule: [usize; KINDS],
    pub total: [usize; KINDS],
    /// The most chunks in use at once.
    pub peak: [usize; KINDS],
    /// The takes that waited for the GPU to finish an older frame.
    pub waits_for_gpu: u64,
    /// The takes that waited for a frame in parse in front of theirs.
    pub waits_for_frame: u64,
}

/// The pools of a decoder.
pub(crate) struct Pools {
    state: Mutex<State>,
    changed: Condvar,
    /// The threads that wait in [`Pools::take_growing`]: the progress of a frame wakes them only when there are
    /// any.
    waiting: AtomicUsize,
    /// The cells of a slot's frame that are not parsed yet.
    remaining: [AtomicI32; SLOTS],
    /// The chunks each pool of the sets is created with.
    total: [[usize; KINDS]; SETS],
}

impl Pools {
    /// One set of pools of `total` chunks each, of which the frames in parse share `rule`.
    #[cfg(test)]
    pub(crate) fn new(total: [usize; KINDS], rule: [usize; KINDS]) -> Pools {
        Self::with_sets(PoolChunks { rule, total }, None, false)
    }

    /// The pools of a decoder: the set it is created with, and the one it may change to. `test_wait`: the test
    /// switch (see the module).
    pub(crate) fn with_sets(first: PoolChunks, second: Option<PoolChunks>, test_wait: bool) -> Pools {
        let set = |sizes: PoolChunks| Set {
            chunks: [0, 1, 2].map(|kind| Chunks::new(sizes.total[kind], sizes.rule[kind])),
            grown: 0,
            retiring: 0,
        };
        let frame = || Frame {
            order: 0,
            set: 0,
            in_parse: false,
            held: [0; KINDS],
            bound: [0; KINDS],
            cells: 0,
            pieces: Vec::with_capacity(64),
            old_bindings: 0,
            new_bindings: 0,
            refused: 0,
        };
        Pools {
            state: Mutex::new(State {
                sets: [set(first), set(second.unwrap_or_default())],
                current: 0,
                change: if second.is_some() { Change::Open } else { Change::None },
                recording_waits: false,
                tiles_waiting: 0,
                held_up: Duration::ZERO,
                counted: Instant::now(),
                frames: [frame(), frame(), frame(), frame()],
                begun: 0,
                stop: false,
                flushing: false,
                test_wait,
                waits: [[0; 2]; KINDS],
                stat_waits: [[0; 2]; KINDS],
            }),
            changed: Condvar::new(),
            waiting: AtomicUsize::new(0),
            remaining: [const { AtomicI32::new(0) }; SLOTS],
            total: [first.total, second.unwrap_or_default().total],
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The chunks a tile asks for when it needs room in a pool of the set: a piece, an eighth of a pool that is
    /// smaller than eight pieces (the frames of a small decoder are small), and never more than the
    /// cells of the tile that are not parsed yet (a chunk is the worst case of a cell).
    pub(crate) fn piece(&self, set: usize, kind: Kind, cells_left: usize) -> usize {
        PIECE_CHUNKS[kind as usize].min(self.total[set][kind as usize] / 8).min(cells_left).max(1)
    }

    /// A frame of `cells` cells in `tiles` tiles of `bytes` bytes together is about to begin ([`Pools::begin`]; the same
    /// thread): if it may not fit the first set, the frames begin in the second one from here on. `make` allocates that,
    /// without the lock of the pools, and says whether it did; `retire` gets the buffers of the first set if no
    /// frame is in it.
    pub(crate) fn make_room(
        &self,
        cells: usize,
        tiles: usize,
        bytes: usize,
        make: impl FnOnce() -> bool,
        retire: impl FnMut(Kind, Place),
    ) {
        let mut state = self.state();
        let fits = |kind: Kind, chunks: usize| chunks <= state.sets[0].chunks[kind as usize].rule;
        // Coefficients are what a large frame has most of, against the size of its pool. And a tile has at least one
        // block, whose record is in a chunk no other tile has.
        if fits(Kind::Coefs, (bytes / BYTES_A_CHUNK).min(cells)) && fits(Kind::ModeInfo, tiles) {
            return;
        }
        // A tile that waits may be making the second set at the moment.
        while state.change == Change::Allocating && !state.stop {
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        if state.change == Change::Open {
            self.change_set(state, make).leave_first_set(retire);
        }
    }

    /// The second set for the frames that begin from here on, if `make` finds the memory; it runs without the lock.
    fn change_set<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        make: impl FnOnce() -> bool,
    ) -> MutexGuard<'a, State> {
        state.change = Change::Allocating;
        drop(state);
        let made = make();
        let mut state = self.state();
        (state.change, state.current) = if made { (Change::Leaving, 1) } else { (Change::None, 0) };
        // A frame that is about to begin may wait for this.
        self.changed.notify_all();
        state
    }

    /// The parse of a frame of `cells` cells begins on the slot: the frame is the youngest of those that
    /// hold pieces. Frames begin in decode order. Returns the set of pools it takes its pieces from.
    pub(crate) fn begin(&self, slot: usize, cells: usize) -> usize {
        let mut state = self.state();
        state.begun += 1;
        let (order, set) = (state.begun, state.current);
        let rules = [0, 1, 2].map(|kind| state.sets[set].chunks[kind].rule);
        let frame = &mut state.frames[slot];
        debug_assert!(frame.pieces.is_empty(), "the slot's last frame gave its pieces back");
        frame.order = order;
        frame.set = set;
        frame.in_parse = true;
        frame.held = [0; KINDS];
        frame.cells = cells;
        frame.refused = 0;
        frame.bound = rules.map(|rule| frame.can_need(cells, rule));
        self.remaining[slot].store(cells as i32, Ordering::Release);
        set
    }

    /// The thread that records frames begins to wait for the parse of the next one, or has it. A decoder with one
    /// frame in parse says it once: the thread that waits for a chunk is the one that records.
    pub(crate) fn recording_waits(&self, waits: bool) {
        let mut state = self.state();
        if state.change == Change::Open {
            state.count(Instant::now());
        }
        state.recording_waits = waits;
        if waits && state.change == Change::Open && state.tiles_waiting != 0 {
            // From now on their wait has an end.
            self.changed.notify_all();
        }
    }

    /// `cells` more cells of the slot's frame are parsed. A tile's thread.
    pub(crate) fn progress(&self, slot: usize, cells: usize) {
        // Sequentially consistent, as in `take_growing`: this thread writes `remaining` and reads `waiting`, that
        // one writes `waiting` and reads `remaining`, and one of the two has to see what the other wrote.
        self.remaining[slot].fetch_sub(cells as i32, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) != 0 {
            // Under the lock, so that a thread that is about to wait does not miss it.
            let _state = self.state();
            self.changed.notify_all();
        }
    }

    /// The parse of the slot's frame has ended: it takes no more, and the frames behind it are held
    /// against the next frame in parse, or against none. Returns the buffer of each pool the frame is recorded with;
    /// `copy` gets every piece that is not in it (its set, kind, first chunk and chunks).
    pub(crate) fn finish_parse(
        &self,
        slot: usize,
        ok: bool,
        mut copy: impl FnMut(usize, Kind, usize, usize),
    ) -> [Place; KINDS] {
        let mut state = self.state();
        let set = state.frames[slot].set;
        let grown = state.sets[set].grown;
        let frame = &mut state.frames[slot];
        frame.in_parse = false;
        if ok {
            if grown != 0 {
                for piece in &frame.pieces {
                    if !piece.grown && grown & (1 << piece.kind as usize) != 0 {
                        copy(set, piece.kind, piece.first as usize, piece.chunks as usize);
                    }
                }
            }
            frame.new_bindings = grown;
        }
        self.remaining[slot].store(0, Ordering::Release);
        drop(state);
        self.changed.notify_all();
        [0, 1, 2].map(|kind| Place { set, grown: grown & (1 << kind) != 0 })
    }

    #[cfg(all(feature = "wgpu", not(feature = "d3d12")))]
    /// Visits every piece currently held by `slot`.
    pub(crate) fn for_each_piece(&self, slot: usize, mut visit: impl FnMut(Kind, usize, usize)) {
        let state = self.state();
        for piece in &state.frames[slot].pieces {
            visit(piece.kind, piece.first as usize, piece.chunks as usize);
        }
    }

    /// Up to `want` chunks that follow each other for the frame of the slot; waits until the frame may
    /// take a chunk and one is free (see the module). `grow` allocates what the pools need then, and says whether it
    /// did.
    pub(crate) fn take_growing(
        &self,
        slot: usize,
        kind: Kind,
        want: usize,
        worst: usize,
        mut grow: impl FnMut(Growth) -> bool,
    ) -> Take {
        let k = kind as usize;
        let bit = 1 << k;
        let want = want.max(1);
        let mut state = self.state();
        let mut waited = [false; 2];
        // Whether this thread is among `waiting`.
        let mut announced = false;
        let taken = loop {
            if state.stop || state.flushing {
                break Take::Stopped;
            }
            if state.frames[slot].refused & bit != 0 {
                break Take::Refused;
            }
            let (order, set) = (state.frames[slot].order, state.frames[slot].set);
            let grown = state.sets[set].grown & bit != 0;
            let rule = state.sets[set].chunks[k].rule;
            // What the frames in parse in front of this one leave it.
            let mut allowed = want;
            for other in 0..SLOTS {
                let front = &state.frames[other];
                if !front.in_parse || front.order == 0 || front.order >= order || front.set != set {
                    continue;
                }
                let bound = if grown {
                    front.cells
                } else {
                    let remaining = usize::try_from(self.remaining[other].load(Ordering::SeqCst)).unwrap_or(0);
                    front.bound[k].min(front.held[k] + front.can_need(remaining, rule))
                };
                let front_order = front.order;
                state.frames[other].bound[k] = bound;
                let behind: usize =
                    state.frames_of(set).filter(|frame| frame.order > front_order).map(|frame| frame.held[k]).sum();
                allowed = allowed.min(rule.saturating_sub(bound + behind));
            }
            let in_front = state.frames_of(set).any(|frame| frame.order < order && frame.held[k] != 0);
            // The test switch: behind its first piece the frame finds the pool empty while a frame in
            // front holds something.
            let empty = state.test_wait && in_front && state.frames[slot].held[k] != 0;
            let why = usize::from(allowed == 0);
            if allowed != 0 {
                let taken = if empty { None } else { state.sets[set].chunks[k].take(allowed) };
                if let Some((first, chunks)) = taken {
                    let remaining = usize::try_from(self.remaining[slot].load(Ordering::Acquire)).unwrap_or(0);
                    let frame = &mut state.frames[slot];
                    frame.bound[k] = frame.bound[k].min(frame.held[k] + frame.can_need(remaining, rule));
                    frame.held[k] += chunks;
                    frame.pieces.push(Piece { kind, first: first as u32, chunks: chunks as u32, grown });
                    break Take::Piece { first, chunks, place: Place { set, grown } };
                }
                // No chunk is free. The frames in front give theirs back by themselves; when none of
                // them holds one, nothing ever comes back to this frame.
                if !in_front {
                    // The smaller pool let younger frames take pieces against a proportional bound.
                    // Keep their offsets and add room for the oldest frame's full bound.
                    let had = state.sets[set].chunks[k].total;
                    let total = worst + had - state.frames[slot].held[k];
                    if !grown && worst != 0 && total > had {
                        if grow(Growth::Pool { set, kind, chunks: total }) {
                            state.sets[set].chunks[k].grow(total);
                            state.sets[set].grown |= bit;
                            state.sets[set].retiring |= bit;
                            for frame in &mut state.frames {
                                if !frame.in_parse && frame.order != 0 && frame.set == set {
                                    frame.old_bindings |= bit;
                                }
                            }
                            self.changed.notify_all();
                            continue;
                        }
                        state.frames[slot].refused |= bit;
                        break Take::Refused;
                    }
                    break Take::Full;
                }
            }
            if !announced {
                // The progress of a frame, which does not take the lock, wakes this thread only from here on:
                // look once more at what is parsed.
                self.waiting.fetch_add(1, Ordering::SeqCst);
                announced = true;
                state.tile_waits(true);
                continue;
            }
            waited[why] = true;
            state = match state.change_due() {
                None => self.changed.wait(state).unwrap_or_else(PoisonError::into_inner),
                // The waits have held up the recording for long enough: a larger set for the frames that begin
                // from here on. This thread would only wait; the others take and give meanwhile.
                Some(Duration::ZERO) => self.change_set(state, || grow(Growth::Set)),
                Some(left) => self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0,
            };
        };
        if announced {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            state.tile_waits(false);
        }
        for why in 0..2 {
            state.waits[k][why] += u64::from(waited[why]);
            state.stat_waits[k][why] += u64::from(waited[why]);
        }
        taken
    }

    /// The piece of the slot's frame that starts at `first` keeps its first `keep` chunks; the rest is
    /// free again.
    pub(crate) fn shrink(&self, slot: usize, kind: Kind, first: usize, keep: usize) {
        let mut state = self.state();
        let state = &mut *state;
        let frame = &mut state.frames[slot];
        let Some(at) = frame.pieces.iter().rposition(|piece| piece.kind == kind && piece.first as usize == first)
        else {
            return;
        };
        let chunks = frame.pieces[at].chunks as usize;
        if keep >= chunks {
            return;
        }
        if keep == 0 {
            frame.pieces.swap_remove(at);
        } else {
            frame.pieces[at].chunks = keep as u32;
        }
        frame.held[kind as usize] -= chunks - keep;
        let set = frame.set;
        state.sets[set].chunks[kind as usize].give(first + keep, chunks - keep);
        self.changed.notify_all();
    }

    /// The frame of the slot is through, on the GPU or because it failed: its pieces are free again.
    /// `each` gets every piece first (kind, first chunk, chunks, the buffer it is in), and `retire` every buffer no
    /// frame can use any more, under the lock of the pools.
    pub(crate) fn release_with(
        &self,
        slot: usize,
        mut each: impl FnMut(Kind, usize, usize, Place),
        mut retire: impl FnMut(Kind, Place),
    ) {
        let mut state = self.state();
        let state = &mut *state;
        let frame = &mut state.frames[slot];
        let set = frame.set;
        for piece in frame.pieces.drain(..) {
            let grown = piece.grown || frame.new_bindings & (1 << piece.kind as usize) != 0;
            each(piece.kind, piece.first as usize, piece.chunks as usize, Place { set, grown });
            state.sets[set].chunks[piece.kind as usize].give(piece.first as usize, piece.chunks as usize);
        }
        frame.order = 0;
        frame.in_parse = false;
        frame.held = [0; KINDS];
        frame.old_bindings = 0;
        frame.new_bindings = 0;
        for kind in Kind::ALL {
            let bit = 1 << kind as usize;
            if state.sets[set].retiring & bit != 0
                && !state.frames_of(set).any(|frame| {
                    frame.old_bindings & bit != 0 || frame.pieces.iter().any(|p| p.kind == kind && !p.grown)
                })
            {
                retire(kind, Place { set, grown: false });
                state.sets[set].retiring &= !bit;
            }
        }
        state.leave_first_set(retire);
        self.remaining[slot].store(0, Ordering::Release);
        self.changed.notify_all();
    }

    /// The chunks of the pool the frame of the slot takes its pieces from, and those the frames behind it hold:
    /// what a frame that does not fit ([`Take::Full`]) did not have for itself.
    pub(crate) fn held_behind(&self, slot: usize, kind: Kind) -> (usize, usize) {
        let state = self.state();
        let Frame { order, set, .. } = state.frames[slot];
        let behind = state.frames_of(set).filter(|frame| frame.order > order);
        (state.sets[set].chunks[kind as usize].total, behind.map(|frame| frame.held[kind as usize]).sum())
    }

    /// The chunks the frame of the slot holds, by [`Kind`].
    pub(crate) fn held(&self, slot: usize) -> [usize; KINDS] {
        self.state().frames[slot].held
    }

    /// The most chunks of each pool that were in use at once since the last call; the count starts
    /// over with what is in use now. Of the set in which frames begin. For the statistics of `mem_stats.rs`.
    pub(crate) fn take_stat_peak(&self) -> [usize; KINDS] {
        let mut state = self.state();
        let set = state.current;
        [0, 1, 2].map(|kind| {
            let chunks = &mut state.sets[set].chunks[kind];
            std::mem::replace(&mut chunks.stat_peak, chunks.total - chunks.free_count)
        })
    }

    /// The takes of each pool that waited since the last call: for the GPU to finish an older frame,
    /// and for a frame in parse in front. For the statistics of `mem_stats.rs`.
    pub(crate) fn take_stat_waits(&self) -> [[u64; 2]; KINDS] {
        std::mem::take(&mut self.state().stat_waits)
    }

    /// Closes the pools: nothing waits any more, and a take gives [`Take::Stopped`].
    pub(crate) fn stop(&self) {
        self.state().stop = true;
        self.changed.notify_all();
    }

    /// While a flush drops the frames in parse: a take gives [`Take::Stopped`] (the tile's frame fails,
    /// and it is dropped anyway) and the takes that wait return. Off again when the parser's threads
    /// have parked and the frames have ended.
    pub(crate) fn set_flushing(&self, flushing: bool) {
        let mut state = self.state();
        state.flushing = flushing;
        // The first frames behind a flush are parsed at once, as those of a stream are: they start from nothing. A
        // wait the flush ends does not count either.
        (state.held_up, state.counted) = (Duration::ZERO, Instant::now());
        drop(state);
        self.changed.notify_all();
    }

    /// The numbers of the set in which frames begin.
    pub(crate) fn stats(&self) -> Stats {
        let state = self.state();
        let chunks = &state.sets[state.current].chunks;
        Stats {
            set: state.current,
            rule: [0, 1, 2].map(|kind| chunks[kind].rule),
            total: [0, 1, 2].map(|kind| chunks[kind].total),
            peak: [0, 1, 2].map(|kind| chunks[kind].peak),
            waits_for_gpu: state.waits.iter().map(|waits| waits[0]).sum(),
            waits_for_frame: state.waits.iter().map(|waits| waits[1]).sum(),
        }
    }
}

#[cfg(test)]
impl Pools {
    fn take(&self, slot: usize, kind: Kind, want: usize) -> Take {
        self.take_growing(slot, kind, want, 0, |_| unreachable!())
    }

    fn parsed(&self, slot: usize) {
        self.finish_parse(slot, true, |_, _, _, _| unreachable!());
    }

    fn release(&self, slot: usize, mut each: impl FnMut(Kind, usize, usize)) {
        self.release_with(slot, |kind, first, chunks, _| each(kind, first, chunks), |_, _| unreachable!());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    /// The own buffer of a pool of the first set, and the one that takes its place.
    const FIRST: Place = Place { set: 0, grown: false };
    const GROWN: Place = Place { set: 0, grown: true };

    fn piece(take: Take) -> (usize, usize) {
        match take {
            Take::Piece { first, chunks, .. } => (first, chunks),
            other => panic!("no piece: {other:?}"),
        }
    }

    /// A take on another thread, and whether it has come back.
    fn take_on_thread(pools: &Arc<Pools>, slot: usize, want: usize) -> (thread::JoinHandle<Take>, Arc<AtomicBool>) {
        let done = Arc::new(AtomicBool::new(false));
        let waiting = pools.waiting.load(Ordering::SeqCst);
        let (of_thread, flag) = (pools.clone(), done.clone());
        let handle = thread::spawn(move || {
            let taken = of_thread.take(slot, Kind::ModeInfo, want);
            flag.store(true, Ordering::Release);
            taken
        });
        // The thread counts itself among those that wait, and keeps the lock from there until it is in its wait: who
        // has seen the count and then gets the lock finds it there. A take that does not wait is done instead.
        let begun = Instant::now();
        while pools.waiting.load(Ordering::SeqCst) <= waiting && !done.load(Ordering::Acquire) {
            assert!(begun.elapsed() < Duration::from_secs(60), "the take neither waits nor ends");
            thread::sleep(Duration::from_millis(1));
        }
        drop(pools.state());
        (handle, done)
    }

    #[test]
    fn pieces_are_runs_of_chunks() {
        let pools = Pools::new([100, 10, 10], [100, 10, 10]);
        pools.begin(0, 100);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 16)), (0, 16));
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 16)), (16, 16));
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 16)), (32, 16));
        // The pools are apart.
        assert_eq!(piece(pools.take(0, Kind::Coefs, 4)), (0, 4));
        // The end of a piece goes back and is where the next piece starts.
        pools.shrink(0, Kind::ModeInfo, 16, 3);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 5)), (19, 5));
        // The first run that is long enough: 8 chunks are free in front of the piece at 32.
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 20)), (48, 20));
        // A piece that goes back whole. Then no run has 40 chunks: the longest one, and then the other.
        pools.shrink(0, Kind::ModeInfo, 19, 0);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 40)), (68, 32));
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 40)), (19, 13));
        // What went back is not held any more: the size a pool grows to depends on it.
        assert_eq!(pools.held(0), [100, 4, 0]);
        // Nothing is free, and no frame in front holds anything: the frame does not fit.
        assert_eq!(pools.take(0, Kind::ModeInfo, 1), Take::Full);
        let stats = pools.stats();
        assert_eq!((stats.total, stats.peak), ([100, 10, 10], [100, 4, 0]));
        assert_eq!((stats.waits_for_gpu, stats.waits_for_frame), (0, 0));
        // The frame is through: everything is free, and the pieces were named.
        let mut chunks = [0; KINDS];
        pools.release(0, |kind, _, count| chunks[kind as usize] += count);
        assert_eq!(chunks, [100, 4, 0]);
        pools.begin(0, 100);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 100)), (0, 100));
    }

    #[test]
    fn a_take_waits_for_a_frame_on_the_gpu() {
        let pools = Arc::new(Pools::new([10, 10, 10], [10, 10, 10]));
        pools.begin(0, 10);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 16)), (0, 10));
        pools.parsed(0);
        // The next frame: nothing is free until the first one is through.
        pools.begin(1, 10);
        let (handle, done) = take_on_thread(&pools, 1, 4);
        assert!(!done.load(Ordering::Acquire));
        pools.release(0, |_, _, _| {});
        assert_eq!(piece(handle.join().unwrap()), (0, 4));
        assert_eq!(pools.stats().waits_for_gpu, 1);
    }

    #[test]
    fn a_frame_behind_leaves_the_frame_in_front_what_it_can_need() {
        let pools = Arc::new(Pools::new([20, 20, 20], [20, 20, 20]));
        pools.begin(0, 20);
        pools.begin(1, 20);
        // The frame in front has parsed nothing: it can need all of the pool.
        let (handle, done) = take_on_thread(&pools, 1, 16);
        assert!(!done.load(Ordering::Acquire));
        // Five of its cells are parsed, and it holds one chunk: four chunks are what it cannot need.
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 1)), (0, 1));
        pools.progress(0, 5);
        assert_eq!(piece(handle.join().unwrap()), (1, 4));
        // No more for the frame behind, however much is free.
        let (handle, done) = take_on_thread(&pools, 1, 1);
        assert!(!done.load(Ordering::Acquire));
        // The frame in front takes what it asks for.
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 15)), (5, 15));
        assert!(!done.load(Ordering::Acquire));
        // Its end: the chunks it did not use go back, and the frame behind is the oldest in parse.
        pools.shrink(0, Kind::ModeInfo, 5, 2);
        pools.parsed(0);
        assert_eq!(piece(handle.join().unwrap()), (7, 1));
        assert_eq!(piece(pools.take(1, Kind::ModeInfo, 16)), (8, 12));
        let stats = pools.stats();
        assert_eq!((stats.waits_for_gpu, stats.waits_for_frame), (0, 2));
        assert_eq!(stats.peak[0], 20);
    }

    /// The progress of the frame in front that comes while the frame behind is about to wait for it wakes it: it
    /// may be the last one for long.
    #[test]
    fn progress_at_the_begin_of_a_wait_is_not_missed() {
        const ROUNDS: usize = 20_000;
        let spin = |until: &dyn Fn() -> bool| {
            let mut spins = 0;
            while !until() {
                spins += 1;
                if spins % 1024 == 0 { thread::yield_now() } else { std::hint::spin_loop() }
            }
        };
        let pools = Pools::new([20, 20, 20], [20, 20, 20]);
        let (begun, taken) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut missed = None;
        thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    spin(&|| begun.load(Ordering::Acquire) == round);
                    let take = pools.take(1, Kind::ModeInfo, 16);
                    taken.store(round, Ordering::Release);
                    if take == Take::Stopped {
                        break;
                    }
                }
            });
            for round in 1..=ROUNDS {
                pools.begin(0, 20);
                pools.begin(1, 20);
                begun.store(round, Ordering::Release);
                for _ in 0..round % 32 {
                    std::hint::spin_loop();
                }
                pools.progress(0, 20);
                let deadline = Instant::now() + Duration::from_secs(2);
                spin(&|| taken.load(Ordering::Acquire) == round || Instant::now() > deadline);
                if taken.load(Ordering::Acquire) != round {
                    missed = Some(round);
                    pools.stop();
                    break;
                }
                for slot in 0..2 {
                    pools.parsed(slot);
                    pools.release(slot, |_, _, _| {});
                }
            }
        });
        assert_eq!(missed, None, "the round in which the frame behind was not woken");
    }

    #[test]
    fn a_flush_ends_the_wait_of_a_frame_behind_and_the_pools_go_on() {
        // A flush (rav1g_decoder_flush) parks the parser's threads: a tile of the frame behind that waits
        // for the frame in front would wait for ever, so the take returns while the flush is on.
        let pools = Arc::new(Pools::new([20, 20, 20], [20, 20, 20]));
        pools.begin(0, 20);
        pools.begin(1, 20);
        let (handle, done) = take_on_thread(&pools, 1, 16);
        assert!(!done.load(Ordering::Acquire));
        pools.set_flushing(true);
        assert_eq!(handle.join().unwrap(), Take::Stopped);
        assert_eq!(pools.take(0, Kind::ModeInfo, 1), Take::Stopped);
        // The dropped frames end and give back what they hold; the pools serve the next frame as ever.
        for slot in 0..2 {
            pools.finish_parse(slot, false, |_, _, _, _| unreachable!("a dropped frame copies nothing"));
            pools.release(slot, |_, _, _| {});
        }
        pools.set_flushing(false);
        pools.begin(2, 20);
        assert_eq!(piece(pools.take(2, Kind::ModeInfo, 4)), (0, 4));
    }

    #[test]
    fn the_chunks_above_the_rule_are_the_oldest_frames() {
        // Two chunks more than the frames in parse share.
        let pools = Arc::new(Pools::new([12, 12, 12], [10, 10, 10]));
        pools.begin(0, 10);
        pools.begin(1, 10);
        pools.progress(0, 10);
        // The frame in front holds nothing and has parsed all its cells but is not at its end: the
        // frame behind gets the ten chunks of the rule, not the two above it.
        assert_eq!(piece(pools.take(1, Kind::ModeInfo, 16)), (0, 10));
        let (handle, done) = take_on_thread(&pools, 1, 1);
        assert!(!done.load(Ordering::Acquire));
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 16)), (10, 2));
        pools.stop();
        assert_eq!(handle.join().unwrap(), Take::Stopped);
        assert_eq!(pools.take(0, Kind::ModeInfo, 1), Take::Stopped);
    }

    #[test]
    fn a_pool_below_the_worst_case_leaves_the_frame_in_front_its_share() {
        // Half the worst case of a frame of 40 cells.
        let pools = Arc::new(Pools::new([20, 40, 40], [20, 40, 40]));
        pools.begin(0, 40);
        pools.begin(1, 40);
        // The frame in front has parsed nothing: it can need all of the pool.
        let (handle, done) = take_on_thread(&pools, 1, 16);
        assert!(!done.load(Ordering::Acquire));
        // Ten of its cells are parsed and it holds one chunk: of the 20 chunks it can need the 15 of
        // its 30 cells and the one it holds, so four are the frame's behind. (Held against a chunk a
        // cell it could need 31: the frame behind would wait until 21 cells are parsed.)
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 1)), (0, 1));
        pools.progress(0, 10);
        assert_eq!(piece(handle.join().unwrap()), (1, 4));
        let (handle, done) = take_on_thread(&pools, 1, 16);
        assert!(!done.load(Ordering::Acquire));
        // All of it parsed with that one chunk: the rest of the pool is free for the frame behind.
        pools.progress(0, 30);
        assert_eq!(piece(handle.join().unwrap()), (5, 15));
        // The frame in front does not fit now, and the pools say what was not its own.
        assert_eq!(pools.take(0, Kind::ModeInfo, 1), Take::Full);
        assert_eq!(pools.held_behind(0, Kind::ModeInfo), (20, 19));
        assert_eq!(pools.held_behind(1, Kind::ModeInfo), (20, 0));
        let stats = pools.stats();
        assert_eq!((stats.waits_for_gpu, stats.waits_for_frame), (0, 2));
    }

    #[test]
    fn growth_keeps_younger_pieces_and_pending_bindings_live() {
        let kind = Kind::ModeInfo;
        // The first buffer goes with the last frame that uses it: the one recorded with it, or the one behind the
        // frame that grew the pool, whose tiles still write to it.
        for order in [[1, 2, 0], [1, 0, 2]] {
            let pools = Pools::new([8; KINDS], [8; KINDS]);
            pools.begin(0, 16);
            // Even a recording with no pieces can bind the initial buffer.
            pools.parsed(0);
            pools.begin(1, 16);
            assert_eq!(piece(pools.take(1, kind, 2)), (0, 2));
            pools.begin(2, 16);
            pools.progress(1, 8);
            assert_eq!(piece(pools.take(2, kind, 2)), (2, 2));
            assert_eq!(piece(pools.take(1, kind, 4)), (4, 4));
            assert_eq!(
                pools.take_growing(1, kind, 10, 16, |growth| {
                    assert_eq!(growth, Growth::Pool { set: 0, kind, chunks: 16 + 2 });
                    true
                }),
                Take::Piece { first: 8, chunks: 10, place: GROWN }
            );
            let mut copies = Vec::new();
            let places =
                pools.finish_parse(1, true, |set, kind, first, chunks| copies.push((set, kind, first, chunks)));
            assert_eq!(places, [GROWN, FIRST, FIRST]);
            assert_eq!(copies, [(0, kind, 0, 2), (0, kind, 4, 4)]);
            let mut retired = Vec::new();
            for slot in order {
                assert_eq!(retired, [], "{order:?}: slot {slot} still uses it");
                let expected = if slot == 1 { GROWN } else { FIRST };
                pools.release_with(
                    slot,
                    |_, _, _, place| assert_eq!(place, expected),
                    |kind, place| retired.push((kind, place)),
                );
            }
            assert_eq!(retired, [(kind, FIRST)]);
        }
    }

    #[test]
    fn a_refused_growth_leaves_the_pool_usable() {
        let kind = Kind::Coefs;
        let pools = Pools::new([8; KINDS], [8; KINDS]);
        pools.begin(0, 16);
        assert_eq!(piece(pools.take(0, kind, 8)), (0, 8));
        assert_eq!(pools.take_growing(0, kind, 1, 24, |_| false), Take::Refused);
        assert_eq!(pools.take_growing(0, kind, 1, 24, |_| unreachable!()), Take::Refused);
        assert_eq!(pools.stats().total, [8; KINDS]);
        pools.release_with(0, |_, _, _, place| assert_eq!(place, FIRST), |_, _| unreachable!());
        pools.begin(0, 16);
        assert_eq!(piece(pools.take(0, kind, 8)), (0, 8));
        assert_eq!(pools.take_growing(0, kind, 1, 24, |_| true), Take::Piece { first: 8, chunks: 1, place: GROWN });
    }

    /// Two sets, of 8 chunks a pool and of 20.
    fn two_sets() -> Arc<Pools> {
        let sizes = |chunks| PoolChunks { rule: [chunks; KINDS], total: [chunks; KINDS] };
        Arc::new(Pools::with_sets(sizes(8), Some(sizes(20)), false))
    }

    /// The buffer of the second set.
    const SECOND: Place = Place { set: 1, grown: false };

    /// A take of `want` mode info chunks on another thread, which answers a question for the second set with
    /// `answer`, and how often it was asked. Nobody has the lock of the pools then.
    fn take_that_may_change(
        pools: &Arc<Pools>,
        slot: usize,
        want: usize,
        answer: bool,
    ) -> (thread::JoinHandle<Take>, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let (pools, count) = (pools.clone(), asked.clone());
        let handle = thread::spawn(move || {
            pools.take_growing(slot, Kind::ModeInfo, want, 0, |growth| {
                assert_eq!(growth, Growth::Set);
                drop(pools.state());
                count.fetch_add(1, Ordering::Release);
                answer
            })
        });
        // Several times the limit.
        thread::sleep(HELD_UP_LIMIT * 5);
        (handle, asked)
    }

    /// Until the change is through or given up.
    fn change_is(pools: &Pools, change: Change) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while pools.state().change != change {
            assert!(Instant::now() < deadline, "no {change:?}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn waits_that_hold_up_the_recording_change_the_set_for_the_frames_that_begin_later() {
        let kind = Kind::ModeInfo;
        let pools = two_sets();
        assert_eq!(pools.begin(0, 8), 0);
        assert_eq!(piece(pools.take(0, kind, 8)), (0, 8));
        pools.parsed(0);
        // The next frame waits for the first one, but the recording has something to do: nothing changes.
        assert_eq!(pools.begin(1, 8), 0);
        let (handle, asked) = take_that_may_change(&pools, 1, 4, true);
        assert_eq!((asked.load(Ordering::Acquire), handle.is_finished()), (0, false));
        // It waits for the frame of that tile now.
        pools.recording_waits(true);
        change_is(&pools, Change::Leaving);
        assert_eq!(asked.load(Ordering::Acquire), 1);
        // The frame stays in the first set, and goes on waiting there. The next one begins in the second set, and
        // no frame of the first one is in its way.
        assert!(!handle.is_finished());
        assert_eq!(pools.begin(2, 20), 1);
        assert_eq!(pools.take(2, kind, 16), Take::Piece { first: 0, chunks: 16, place: SECOND });
        assert_eq!(pools.held_behind(1, kind), (8, 0));
        assert_eq!(pools.held_behind(2, kind), (20, 0));
        // The buffers of the first set go with the last frame of it, each once.
        pools.release_with(0, |_, _, _, place| assert_eq!(place, FIRST), |_, _| panic!("slot 1 is in the first set"));
        assert_eq!(handle.join().unwrap(), Take::Piece { first: 0, chunks: 4, place: FIRST });
        assert_eq!(pools.finish_parse(1, true, |_, _, _, _| unreachable!()), [FIRST; KINDS]);
        let mut retired = Vec::new();
        pools.release_with(1, |_, _, _, place| assert_eq!(place, FIRST), |kind, place| retired.push((kind, place)));
        assert_eq!(retired, Kind::ALL.map(|kind| (kind, FIRST)));
        assert_eq!(pools.finish_parse(2, true, |_, _, _, _| unreachable!()), [SECOND; KINDS]);
        pools.release_with(2, |_, _, _, place| assert_eq!(place, SECOND), |_, _| panic!("the second set stays"));
        // There is no third one: a wait is a wait from here on.
        assert_eq!(pools.begin(0, 20), 1);
        assert_eq!(piece(pools.take(0, kind, 20)), (0, 20));
        pools.parsed(0);
        assert_eq!(pools.begin(1, 20), 1);
        let (handle, asked) = take_that_may_change(&pools, 1, 4, true);
        assert_eq!((asked.load(Ordering::Acquire), handle.is_finished()), (0, false));
        pools.release(0, |_, _, _| {});
        assert_eq!(handle.join().unwrap(), Take::Piece { first: 0, chunks: 4, place: SECOND });
        let stats = pools.stats();
        assert_eq!((stats.set, stats.rule, stats.total, stats.waits_for_gpu), (1, [20; KINDS], [20; KINDS], 2));
    }

    #[test]
    fn a_second_set_there_is_no_memory_for_is_asked_for_once() {
        let pools = two_sets();
        pools.recording_waits(true);
        pools.begin(0, 8);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 8)), (0, 8));
        pools.parsed(0);
        pools.begin(1, 8);
        let (handle, asked) = take_that_may_change(&pools, 1, 4, false);
        change_is(&pools, Change::None);
        thread::sleep(HELD_UP_LIMIT * 5);
        assert_eq!((asked.load(Ordering::Acquire), handle.is_finished()), (1, false));
        pools.release(0, |_, _, _| {});
        assert_eq!(piece(handle.join().unwrap()), (0, 4));
        // The decoder goes on in the first set, whose buffers stay.
        assert_eq!(pools.begin(0, 8), 0);
        pools.parsed(1);
        pools.release(1, |_, _, _| {});
        assert_eq!((pools.stats().set, pools.stats().total), (0, [8; KINDS]));
    }

    /// Bytes that may fill `chunks` chunks of coefficients.
    const fn bytes_of(chunks: usize) -> usize {
        chunks * BYTES_A_CHUNK
    }

    #[test]
    fn a_frame_that_may_not_fit_the_first_set_begins_in_the_second_one() {
        let pools = two_sets();
        // As many bytes as fill the pool, and more in a frame that has no more cells than the pool has chunks.
        pools.make_room(20, 1, bytes_of(9) - 1, || panic!("it fits"), |_, _| unreachable!());
        pools.make_room(8, 1, bytes_of(100), || panic!("a cell needs a chunk at most"), |_, _| unreachable!());
        assert_eq!(pools.begin(0, 20), 0);
        pools.parsed(0);
        // The next one may not fit. The buffers of the first set are still in use.
        let mut asked = 0;
        let make = || {
            drop(pools.state());
            asked += 1;
            true
        };
        pools.make_room(20, 1, bytes_of(9), make, |_, _| panic!("slot 0 is in the first set"));
        assert_eq!((asked, pools.begin(1, 20)), (1, 1));
        assert_eq!(pools.take(1, Kind::Coefs, 20), Take::Piece { first: 0, chunks: 20, place: SECOND });
        let mut retired = Vec::new();
        pools.release_with(0, |_, _, _, _| unreachable!(), |kind, place| retired.push((kind, place)));
        assert_eq!(retired, Kind::ALL.map(|kind| (kind, FIRST)));
        // The decoder has one set from here on.
        pools.make_room(20, 1, bytes_of(20), || panic!("there is no third set"), |_, _| unreachable!());
        assert_eq!(pools.begin(0, 20), 1);
    }

    #[test]
    fn a_frame_of_more_tiles_than_the_first_set_has_chunks_begins_in_the_second_one() {
        let pools = two_sets();
        // Each tile has a chunk of mode info, however few bytes it has.
        pools.make_room(20, 8, 8, || panic!("a chunk for every tile"), |_, _| unreachable!());
        let mut retired = 0;
        pools.make_room(20, 9, 9, || true, |_, _| retired += 1);
        assert_eq!((retired, pools.begin(0, 20)), (KINDS, 1));
    }

    #[test]
    fn the_first_set_goes_at_once_when_no_frame_is_in_it() {
        let pools = two_sets();
        // A frame that is through, so that the set has been in use.
        pools.begin(0, 20);
        assert_eq!(piece(pools.take(0, Kind::Coefs, 8)), (0, 8));
        pools.parsed(0);
        pools.release(0, |_, _, _| {});
        let mut retired = Vec::new();
        pools.make_room(20, 1, bytes_of(9), || true, |kind, place| retired.push((kind, place)));
        assert_eq!(retired, Kind::ALL.map(|kind| (kind, FIRST)));
        assert_eq!(pools.begin(0, 20), 1);
        pools.parsed(0);
        pools.release(0, |_, _, _| {});
    }

    #[test]
    fn a_large_frame_without_memory_for_the_second_set_begins_in_the_first() {
        let pools = two_sets();
        pools.make_room(20, 1, bytes_of(9), || false, |_, _| unreachable!());
        assert_eq!(pools.begin(0, 20), 0);
        // It may grow the pool as any frame does, and nobody asks for the second set again.
        assert_eq!(piece(pools.take(0, Kind::Coefs, 8)), (0, 8));
        let grown = Take::Piece { first: 8, chunks: 4, place: GROWN };
        assert_eq!(pools.take_growing(0, Kind::Coefs, 4, 20, |growth| growth != Growth::Set), grown);
        pools.make_room(20, 1, bytes_of(9), || panic!("asked for once"), |_, _| unreachable!());
        assert_eq!(pools.begin(1, 20), 0);
    }

    #[test]
    fn a_large_frame_waits_for_the_second_set_a_tile_makes() {
        let kind = Kind::ModeInfo;
        let pools = two_sets();
        pools.recording_waits(true);
        pools.begin(0, 8);
        assert_eq!(piece(pools.take(0, kind, 8)), (0, 8));
        pools.parsed(0);
        pools.begin(1, 8);
        thread::scope(|scope| {
            // The tile of the frame behind waits, and makes the second set until it is told to go on.
            let (go, told) = std::sync::mpsc::channel::<()>();
            let tile = scope.spawn({
                let pools = pools.clone();
                move || pools.take_growing(1, kind, 4, 0, |_| told.recv().is_ok())
            });
            change_is(&pools, Change::Allocating);
            let next = scope.spawn(|| {
                pools.make_room(20, 1, bytes_of(9), || panic!("a tile makes it"), |_, _| unreachable!());
                pools.begin(2, 20)
            });
            thread::sleep(Duration::from_millis(100));
            assert!(!next.is_finished());
            go.send(()).unwrap();
            assert_eq!(next.join().unwrap(), 1);
            pools.release_with(0, |_, _, _, _| {}, |_, _| panic!("slot 1 is in the first set"));
            assert_eq!(piece(tile.join().unwrap()), (0, 4));
        });
        // The end of the decoder ends such a wait too.
        let pools = two_sets();
        pools.state().change = Change::Allocating;
        thread::scope(|scope| {
            let next = scope.spawn(|| pools.make_room(20, 1, bytes_of(9), || unreachable!(), |_, _| unreachable!()));
            thread::sleep(Duration::from_millis(50));
            assert!(!next.is_finished());
            pools.stop();
            next.join().unwrap();
        });
    }

    #[test]
    fn a_grown_pool_of_the_first_set_goes_with_the_set() {
        let kind = Kind::ModeInfo;
        let pools = two_sets();
        pools.recording_waits(true);
        pools.begin(0, 16);
        assert_eq!(piece(pools.take(0, kind, 8)), (0, 8));
        let grown = Take::Piece { first: 8, chunks: 8, place: GROWN };
        assert_eq!(pools.take_growing(0, kind, 8, 16, |growth| growth != Growth::Set), grown);
        assert_eq!(pools.finish_parse(0, true, |_, _, _, _| {}), [GROWN, FIRST, FIRST]);
        pools.begin(1, 16);
        let (handle, _) = take_that_may_change(&pools, 1, 4, true);
        change_is(&pools, Change::Leaving);
        let mut retired = Vec::new();
        pools.release_with(0, |_, _, _, place| assert_eq!(place, GROWN), |kind, place| retired.push((kind, place)));
        assert_eq!(retired, [(kind, FIRST)]);
        assert_eq!(handle.join().unwrap(), Take::Piece { first: 0, chunks: 4, place: GROWN });
        pools.finish_parse(1, false, |_, _, _, _| unreachable!());
        retired.clear();
        pools.release_with(1, |_, _, _, _| {}, |kind, place| retired.push((kind, place)));
        assert_eq!(retired, [(Kind::ModeInfo, GROWN), (Kind::Coefs, FIRST), (Kind::Txb, FIRST)]);
    }

    #[test]
    fn the_time_waits_have_held_up_the_recording() {
        let pools = two_sets();
        let ms = Duration::from_millis;
        let mut state = pools.state();
        let start = state.counted;
        // A tile waits, and the recording does not; then both.
        state.tiles_waiting = 1;
        state.count(start + ms(1000));
        assert_eq!(state.held_up, Duration::ZERO);
        state.recording_waits = true;
        state.count(start + ms(1012));
        assert_eq!(state.held_up, ms(12));
        // A twentieth of the time without a wait goes off again, down to nothing.
        state.tiles_waiting = 0;
        state.count(start + ms(1112));
        assert_eq!(state.held_up, ms(7));
        state.tiles_waiting = 2;
        state.count(start + ms(1117));
        assert_eq!(state.held_up, ms(12));
        state.recording_waits = false;
        state.count(start + ms(1417));
        assert_eq!(state.held_up, Duration::ZERO);
        // A flush starts over, and the wait it ends is not counted when the tile is awake.
        state.held_up = ms(15);
        state.recording_waits = true;
        state.counted = Instant::now().checked_sub(ms(10_000)).unwrap();
        drop(state);
        pools.set_flushing(true);
        let mut state = pools.state();
        state.tile_waits(false);
        assert!(state.held_up < ms(5_000), "{:?}", state.held_up);
        drop(state);
        pools.set_flushing(false);
        assert_eq!(pools.state().held_up, Duration::ZERO);
    }

    #[test]
    fn the_share_of_a_frame_in_a_pool() {
        let frame = |cells| Frame {
            order: 1,
            set: 0,
            in_parse: true,
            held: [0; KINDS],
            bound: [0; KINDS],
            cells,
            pieces: Vec::new(),
            old_bindings: 0,
            new_bindings: 0,
            refused: 0,
        };
        // A pool of the frame's cells, or of more: a chunk a cell.
        assert_eq!(frame(2040).can_need(2040, 2040), 2040);
        assert_eq!(frame(2040).can_need(700, 2040), 700);
        assert_eq!(frame(510).can_need(510, 1020), 510);
        // Half the worst case of the frame: the whole pool at its begin, then half a chunk a cell, rounded up.
        assert_eq!(frame(2040).can_need(2040, 1020), 1020);
        assert_eq!(frame(2040).can_need(1021, 1020), 511);
        assert_eq!(frame(2040).can_need(1, 1020), 1);
        assert_eq!(frame(2040).can_need(0, 1020), 0);
        // Four fifths (the coefficient pool of the low memory part).
        assert_eq!(frame(2040).can_need(100, 1632), 80);
        assert_eq!(frame(2040).can_need(2040, 1632), 1632);
        assert_eq!(frame(2040).can_need(1, 1632), 1);
        // A frame of 1080p in the decoder for 4K: its cells.
        assert_eq!(frame(510).can_need(510, 1632), 510);
    }

    #[test]
    fn the_coefficient_pool_at_four_fifths_leaves_the_frame_in_front_its_share() {
        // The pool of a decoder for 3840x2176 with `AV1_LOW_MEMORY_COEFS`: 1632 of 2040 chunks under the
        // rule and 63 for the ends of pieces, which are the oldest frame's alone.
        let pools = Arc::new(Pools::new([2040, 1695, 2040], [2040, 1632, 2040]));
        let coefs = |pools: &Arc<Pools>, slot: usize, want: usize| {
            let pools = pools.clone();
            let done = Arc::new(AtomicBool::new(false));
            let flag = done.clone();
            let handle = thread::spawn(move || {
                let taken = pools.take(slot, Kind::Coefs, want);
                flag.store(true, Ordering::Release);
                taken
            });
            thread::sleep(Duration::from_millis(100));
            (handle, done)
        };
        pools.begin(0, 2040);
        pools.begin(1, 2040);
        // The other pools hold the worst case: the frame behind waits for nothing but the bound.
        // The frame in front has parsed nothing: the whole of the rule is what it can need.
        let (handle, done) = coefs(&pools, 1, 16);
        assert!(!done.load(Ordering::Acquire));
        // A piece of 16 and 20 cells parsed: it can need the 16 it holds and 1616 for its 2020 cells,
        // which is the pool. The frame behind still waits.
        assert_eq!(piece(pools.take(0, Kind::Coefs, 16)), (0, 16));
        pools.progress(0, 20);
        assert!(!done.load(Ordering::Acquire));
        // 40 cells parsed with that piece: 16 + 1600 of 1632, and the frame behind has its piece. Held
        // against a chunk a cell it would get its first chunk when 425 cells are parsed.
        pools.progress(0, 20);
        assert_eq!(piece(handle.join().unwrap()), (16, 16));
        // Half of the frame in front is parsed with those 16 chunks. It takes a large piece for the
        // rest: at its end it can hold the 16 and the 816 of its 1020 cells, the piece is of those.
        pools.progress(0, 980);
        assert_eq!(piece(pools.take(0, Kind::Coefs, 304)), (32, 304));
        // So of the 1632 the frame behind can have 800: the 16 it holds, and 784 more.
        assert_eq!(piece(pools.take(1, Kind::Coefs, 400)), (336, 400));
        assert_eq!(piece(pools.take(1, Kind::Coefs, 400)), (736, 384));
        let (handle, done) = coefs(&pools, 1, 1);
        assert!(!done.load(Ordering::Acquire));
        // The oldest frame in parse takes what is free, the chunks above the rule too.
        assert_eq!(piece(pools.take(0, Kind::Coefs, 2000)), (1120, 575));
        assert_eq!(pools.take(0, Kind::Coefs, 1), Take::Full);
        assert_eq!(pools.held_behind(0, Kind::Coefs), (1695, 800));
        pools.stop();
        assert_eq!(handle.join().unwrap(), Take::Stopped);
        // The waits are counted by pool.
        assert_eq!(pools.take_stat_waits(), [[0, 0], [0, 2], [0, 0]]);
        assert_eq!(pools.take_stat_waits(), [[0; 2]; KINDS]);
        let stats = pools.stats();
        assert_eq!((stats.waits_for_gpu, stats.waits_for_frame), (0, 2));
        assert_eq!(stats.peak, [0, 1695, 0]);
    }

    #[test]
    fn the_test_switch_makes_a_frame_wait_behind_its_first_piece() {
        let sizes = PoolChunks { rule: [100; KINDS], total: [100; KINDS] };
        let pools = Arc::new(Pools::with_sets(sizes, None, true));
        pools.begin(0, 100);
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 4)), (0, 4));
        // Nothing in front: the oldest frame takes as always.
        assert_eq!(piece(pools.take(0, Kind::ModeInfo, 4)), (4, 4));
        pools.parsed(0);
        pools.begin(1, 100);
        assert_eq!(piece(pools.take(1, Kind::ModeInfo, 4)), (8, 4));
        // Another pool: its first piece there.
        assert_eq!(piece(pools.take(1, Kind::Txb, 4)), (0, 4));
        let (handle, done) = take_on_thread(&pools, 1, 4);
        assert!(!done.load(Ordering::Acquire));
        pools.release(0, |_, _, _| {});
        assert_eq!(piece(handle.join().unwrap()), (0, 4));
        assert_eq!(pools.stats().waits_for_gpu, 1);
    }

    #[test]
    fn the_piece_a_tile_asks_for() {
        let set = |total| PoolChunks { rule: total, total };
        let pools = Pools::with_sets(set([2040, 36, 4]), Some(set([2040, 72, 2040])), false);
        assert_eq!(pools.piece(0, Kind::ModeInfo, 500), 16);
        assert_eq!(pools.piece(0, Kind::ModeInfo, 3), 3);
        assert_eq!(pools.piece(0, Kind::ModeInfo, 0), 1);
        assert_eq!(pools.piece(0, Kind::Coefs, 30), 4);
        assert_eq!(pools.piece(0, Kind::Txb, 4), 1);
        // The pools of the second set are larger, and so are the pieces.
        assert_eq!(pools.piece(1, Kind::Coefs, 30), 9);
        assert_eq!(pools.piece(1, Kind::Txb, 400), 64);
    }
}

#[cfg(test)]
#[path = "pool_stress.rs"]
mod stress;
