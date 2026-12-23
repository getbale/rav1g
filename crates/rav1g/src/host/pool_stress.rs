// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! Random streams through the pools (`pool.rs`), with the threads of a decoder and a ledger of who has what.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::{BYTES_A_CHUNK, Growth, KINDS, Kind, Place, PoolChunks, Pools, SETS, SLOTS, Take};

/// What the pools must never mix up: who has a chunk, who uses a buffer, and which coefficients are not zero.
struct Ledger {
    /// By set, kind and chunk: the frame that holds it, or 0.
    owners: Vec<AtomicUsize>,
    /// By buffer ([`Ledger::buffer`]): its pieces and the recordings that bind it, and whether it went back.
    users: [AtomicUsize; SETS * KINDS * 2],
    retired: [AtomicBool; SETS * KINDS * 2],
    /// By buffer and chunk: something is written there that nobody has cleared.
    written: Vec<AtomicBool>,
}

/// More chunks than a pool of these tests has, also behind its growth.
const LEDGER_CHUNKS: usize = 256;

impl Ledger {
    fn new() -> Ledger {
        Ledger {
            owners: (0..SETS * KINDS * LEDGER_CHUNKS).map(|_| AtomicUsize::new(0)).collect(),
            users: [const { AtomicUsize::new(0) }; SETS * KINDS * 2],
            retired: [const { AtomicBool::new(false) }; SETS * KINDS * 2],
            written: (0..SETS * KINDS * 2 * LEDGER_CHUNKS).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    fn buffer(kind: Kind, place: Place) -> usize {
        (place.set * KINDS + kind as usize) * 2 + usize::from(place.grown)
    }

    fn enter(&self, kind: Kind, place: Place) {
        self.users[Self::buffer(kind, place)].fetch_add(1, Ordering::SeqCst);
        assert!(!self.is_retired(kind, place), "{kind:?} {place:?} is gone");
    }

    fn leave(&self, kind: Kind, place: Place) {
        assert_ne!(self.users[Self::buffer(kind, place)].fetch_sub(1, Ordering::SeqCst), 0);
    }

    fn retire(&self, kind: Kind, place: Place) {
        assert_eq!(self.users[Self::buffer(kind, place)].load(Ordering::SeqCst), 0, "{kind:?} {place:?} in use");
        assert!(!self.retired[Self::buffer(kind, place)].swap(true, Ordering::SeqCst), "{kind:?} {place:?} twice");
    }

    fn is_retired(&self, kind: Kind, place: Place) -> bool {
        self.retired[Self::buffer(kind, place)].load(Ordering::SeqCst)
    }

    /// Chunks go from the frame `from` to the frame `to`; 0 is nobody.
    fn hand(&self, set: usize, kind: Kind, (first, chunks): (usize, usize), from: usize, to: usize) {
        let start = (set * KINDS + kind as usize) * LEDGER_CHUNKS + first;
        for owner in &self.owners[start..start + chunks] {
            assert_eq!(owner.swap(to, Ordering::SeqCst), from, "set {set}, {kind:?}");
        }
    }

    /// The chunks of a buffer are written, or cleared.
    fn write(&self, kind: Kind, place: Place, (first, chunks): (usize, usize), written: bool) {
        let start = Self::buffer(kind, place) * LEDGER_CHUNKS + first;
        self.written[start..start + chunks].iter().for_each(|chunk| chunk.store(written, Ordering::SeqCst));
    }

    /// A tile adds to what is there: its chunks have to be clear.
    fn assert_clear(&self, kind: Kind, place: Place, (first, chunks): (usize, usize)) {
        let start = Self::buffer(kind, place) * LEDGER_CHUNKS + first;
        let clear = self.written[start..start + chunks].iter().all(|chunk| !chunk.load(Ordering::SeqCst));
        assert!(clear, "{kind:?} {place:?}: chunks {first}..{} are not clear", first + chunks);
    }
}

/// Random numbers (xorshift), the same ones for the same seed.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Random {
        Random((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % end
    }

    fn pause(&mut self, micros: usize) {
        thread::sleep(Duration::from_micros(self.below(micros) as u64));
    }
}

/// The largest frame of a random stream, in cells.
const STREAM_CELLS: usize = 40;

/// A tile of a random stream.
struct Tile {
    slot: usize,
    /// The set its frame began in.
    set: usize,
    frame: usize,
    cells: usize,
    /// The pools its frame takes something of.
    uses: [bool; KINDS],
    /// The tiles of its frame that are not parsed yet, and whether one of them failed.
    left: Arc<(AtomicUsize, AtomicBool)>,
    parsed: Sender<Parsed>,
}

/// Whether the parse of a frame went well, and the buffers it is recorded with.
type Parsed = (bool, [Place; KINDS]);

/// The part of a decoder around its pools, with a ledger.
struct Decoder {
    pools: Pools,
    ledger: Ledger,
    /// Whether there is memory for the second set, and for a larger buffer of a pool.
    room: [bool; 2],
    /// How often the second set was asked for, and whether it is there.
    asked: AtomicUsize,
    made: AtomicBool,
}

impl Decoder {
    fn make_second_set(&self) -> bool {
        assert_eq!(self.asked.fetch_add(1, Ordering::SeqCst), 0, "asked for once");
        thread::sleep(Duration::from_millis(2));
        self.made.store(self.room[0], Ordering::SeqCst);
        self.room[0]
    }

    /// The parse of a tile, on its thread: pieces as it needs them, what it did not use of the last ones back, and the
    /// end of the frame behind its last tile.
    fn parse(&self, tile: &Tile, random: &mut Random) {
        let failed = &tile.left.1;
        // By kind, the last piece: where it is, its first chunk, its chunks, and how many of them are used.
        let mut pieces = [(Place { set: tile.set, grown: false }, 0, 0, 0); KINDS];
        for cell in 0..tile.cells {
            for kind in Kind::ALL {
                let k = kind as usize;
                // Most cells need a chunk of these pools, which is the worst case.
                if failed.load(Ordering::SeqCst) || !tile.uses[k] || random.below(8) == 0 {
                    continue;
                }
                if pieces[k].2 == pieces[k].3 {
                    let want = self.pools.piece(tile.set, kind, tile.cells - cell);
                    let grow = |growth| match growth {
                        Growth::Set => self.make_second_set(),
                        Growth::Pool { set, .. } => {
                            assert_eq!(set, tile.set);
                            self.room[1]
                        }
                    };
                    match self.pools.take_growing(tile.slot, kind, want, STREAM_CELLS, grow) {
                        Take::Piece { first, chunks, place } => {
                            assert_eq!(place.set, tile.set);
                            self.ledger.enter(kind, place);
                            self.ledger.hand(place.set, kind, (first, chunks), 0, tile.frame);
                            self.ledger.assert_clear(kind, place, (first, chunks));
                            pieces[k] = (place, first, chunks, 0);
                        }
                        Take::Full => panic!("a frame of the largest size fits a grown pool"),
                        Take::Refused | Take::Stopped => {
                            failed.store(true, Ordering::SeqCst);
                            continue;
                        }
                    }
                }
                // A tile that fails may do so with a piece it has not written to.
                if random.below(256) == 0 {
                    failed.store(true, Ordering::SeqCst);
                    continue;
                }
                let (place, first, _, used) = &mut pieces[k];
                self.ledger.write(kind, *place, (*first + *used, 1), true);
                *used += 1;
            }
            if random.below(4) == 0 {
                random.pause(100);
            }
            self.pools.progress(tile.slot, 1);
        }
        for (kind, (place, first, chunks, used)) in Kind::ALL.into_iter().zip(pieces) {
            if used < chunks {
                self.ledger.hand(place.set, kind, (first + used, chunks - used), tile.frame, 0);
                if used == 0 {
                    self.ledger.leave(kind, place);
                }
                self.pools.shrink(tile.slot, kind, first, used);
            }
        }
        if tile.left.0.fetch_sub(1, Ordering::SeqCst) == 1 {
            let ok = !failed.load(Ordering::SeqCst);
            let places = self.pools.finish_parse(tile.slot, ok, |set, kind, first, chunks| {
                self.ledger.hand(set, kind, (first, chunks), tile.frame, tile.frame);
                self.ledger.enter(kind, Place { set, grown: true });
                self.ledger.leave(kind, Place { set, grown: false });
                self.ledger.assert_clear(kind, Place { set, grown: true }, (first, chunks));
                self.ledger.write(kind, Place { set, grown: true }, (first, chunks), true);
            });
            if ok {
                Kind::ALL.into_iter().for_each(|kind| self.ledger.enter(kind, places[kind as usize]));
            }
            tile.parsed.send((ok, places)).unwrap();
        }
    }

    /// The GPU is through with a frame (`submitted`), which clears what it reads, or never had it.
    fn give_back(&self, slot: usize, frame: usize, (ok, places): Parsed, submitted: bool) {
        if ok {
            Kind::ALL.into_iter().for_each(|kind| self.ledger.leave(kind, places[kind as usize]));
        }
        let piece = |kind, first, chunks, place: Place| {
            self.ledger.write(kind, if submitted { places[kind as usize] } else { place }, (first, chunks), false);
            self.ledger.hand(place.set, kind, (first, chunks), frame, 0);
            self.ledger.leave(kind, place);
        };
        self.pools.release_with(slot, piece, |kind, place| self.ledger.retire(kind, place));
    }
}

/// What a random stream came to.
#[derive(Clone, Copy, Debug)]
struct Outcome {
    /// The set the last frame was in.
    set: usize,
    /// By set: the pools that have grown, a bit each.
    grown: [u8; SETS],
    /// The decoder was stopped in the middle of the stream.
    stopped: bool,
}

/// A stream of random frames through the pools as a decoder runs them: this thread begins the frames, four parse
/// their tiles, one records and one gives them back. With one frame in parse this thread records too.
fn random_stream(seed: u64) -> Outcome {
    let mut random = Random::new(seed);
    let one_in_parse = seed % 5 == 2;
    let stop_before = if seed % 6 == 3 { 1 + random.below(40) } else { usize::MAX };
    let first = PoolChunks { rule: [0; KINDS].map(|_| 8 + random.below(24)), total: [32 + random.below(8); KINDS] };
    // Room for the largest frame, or less, so that the pools of the second set grow as well.
    let second = if seed % 3 == 0 {
        PoolChunks { rule: [0; KINDS].map(|_| 16 + random.below(8)), total: [24 + random.below(8); KINDS] }
    } else {
        PoolChunks { rule: [STREAM_CELLS; KINDS], total: [STREAM_CELLS + random.below(9); KINDS] }
    };
    let decoder = &Decoder {
        pools: Pools::with_sets(first, (seed % 8 != 0).then_some(second), seed % 4 == 1),
        ledger: Ledger::new(),
        room: [random.below(4) != 0, random.below(4) != 0],
        asked: AtomicUsize::new(0),
        made: AtomicBool::new(false),
    };
    let (pools, ledger) = (&decoder.pools, &decoder.ledger);
    let (to_parse, tiles) = channel::<Tile>();
    let (to_record, frames) = channel::<(usize, usize, Receiver<Parsed>)>();
    let (to_gpu, recorded) = channel();
    let (free, freed) = channel();
    let tiles = &Mutex::new(tiles);
    let mut began = 0;
    thread::scope(|scope| {
        for worker in 0..4 {
            let mut random = Random::new(seed * 8 + worker);
            scope.spawn(move || {
                loop {
                    let tile = tiles.lock().unwrap().recv();
                    let Ok(tile) = tile else { break };
                    decoder.parse(&tile, &mut random);
                }
            });
        }
        let recorder = to_gpu.clone();
        scope.spawn(move || {
            for (slot, frame, parsed) in frames {
                let result = parsed.try_recv().unwrap_or_else(|_| {
                    pools.recording_waits(true);
                    let result = parsed.recv().unwrap();
                    pools.recording_waits(false);
                    result
                });
                recorder.send((slot, frame, result)).unwrap();
            }
        });
        let mut times = Random::new(seed * 8 + 4);
        scope.spawn(move || {
            for (slot, frame, parsed) in recorded {
                // A frame whose parse went well may still not be submitted: a reference failed, or a flush drops it.
                let submitted = parsed.0 && times.below(8) != 0;
                if submitted {
                    times.pause(3000);
                }
                decoder.give_back(slot, frame, parsed, submitted);
                // Behind the last frame nobody wants the slot any more.
                let _ = free.send(slot);
            }
        });
        if one_in_parse {
            pools.recording_waits(true);
        }
        let mut slots: Vec<usize> = (0..SLOTS).collect();
        for frame in 1..=40 {
            if frame == stop_before {
                pools.stop();
                break;
            }
            if random.below(16) == 0 {
                // A flush: the frames in parse fail, and all frames come back.
                pools.set_flushing(true);
                while slots.len() < SLOTS {
                    slots.push(freed.recv().unwrap());
                }
                pools.set_flushing(false);
            }
            let slot = slots.pop().unwrap_or_else(|| freed.recv().unwrap());
            let cells = 1 + random.below(STREAM_CELLS);
            let count = if random.below(24) == 0 { cells } else { 1 + random.below(3.min(cells)) };
            let uses = [0; KINDS].map(|_| random.below(3) != 0);
            let bytes = if random.below(24) == 0 { cells * BYTES_A_CHUNK } else { 0 };
            let retire = |kind, place| ledger.retire(kind, place);
            pools.make_room(cells, count, bytes, || decoder.make_second_set(), retire);
            let set = pools.begin(slot, cells);
            assert!(set == 0 || decoder.made.load(Ordering::SeqCst), "the second set is not there");
            began = set;
            if random.below(24) == 0 {
                // The set-up of the frame fails behind that: no tile of it is parsed.
                decoder.give_back(slot, frame, (false, [Place { set, grown: false }; KINDS]), false);
                slots.push(slot);
                continue;
            }
            let left = Arc::new((AtomicUsize::new(count), AtomicBool::new(false)));
            let (parsed, result) = channel();
            for tile in 0..count {
                let cells = cells * (tile + 1) / count - cells * tile / count;
                let tile = Tile { slot, set, frame, cells, uses, left: left.clone(), parsed: parsed.clone() };
                to_parse.send(tile).unwrap();
            }
            if one_in_parse {
                to_gpu.send((slot, frame, result.recv().unwrap())).unwrap();
            } else {
                to_record.send((slot, frame, result)).unwrap();
            }
        }
        drop((to_parse, to_record, to_gpu));
    });
    // Every chunk is free, and the buffers no frame can come to use any more have gone, and only those.
    assert!(ledger.owners.iter().all(|owner| owner.load(Ordering::SeqCst) == 0));
    assert!(ledger.users.iter().all(|users| users.load(Ordering::SeqCst) == 0));
    let (set, state) = (pools.stats().set, pools.state());
    assert!(began <= set);
    assert!(state.sets.iter().flat_map(|set| &set.chunks).all(|chunks| chunks.free_count == chunks.total));
    let grown = [0, 1].map(|set| state.sets[set].grown);
    for (own, kind) in [0, 1].into_iter().flat_map(|own| Kind::ALL.map(|kind| (own, kind))) {
        let has_grown = grown[own] & (1 << kind as usize) != 0;
        let is_left = own < set;
        let retired = |grown| ledger.is_retired(kind, Place { set: own, grown });
        assert_eq!(
            (retired(false), retired(true)),
            (has_grown || is_left, has_grown && is_left),
            "set {own}, {kind:?}"
        );
    }
    Outcome { set, grown, stopped: stop_before <= 40 }
}

#[test]
fn random_streams_never_share_a_chunk_nor_lose_a_buffer_in_use() {
    const STREAMS: u64 = 48;
    let (done, results) = channel();
    // Some at a time, so that threads also stop in the middle of things.
    for first in 0..4 {
        let done = done.clone();
        thread::spawn(move || {
            (first..STREAMS).step_by(4).for_each(|seed| done.send(random_stream(seed)).unwrap());
        });
    }
    drop(done);
    // A stream that hangs, or a thread that ended with an error, sends nothing.
    let streams: Vec<Outcome> = (0..STREAMS)
        .map(|_| results.recv_timeout(Duration::from_secs(60)).expect("a stream did not come to its end"))
        .collect();
    // They come to what the test is for.
    let count = |is: fn(&Outcome) -> bool| streams.iter().filter(|stream| is(stream)).count();
    assert!(count(|stream| stream.set == 1) >= 12, "{streams:?}");
    assert!(count(|stream| stream.grown[0] != 0) >= 4, "{streams:?}");
    assert!(count(|stream| stream.grown[1] != 0) >= 2, "{streams:?}");
    assert!(count(|stream| stream.stopped) >= 4, "{streams:?}");
}
