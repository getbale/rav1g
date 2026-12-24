//! The tests of the queue: what is ready, in which order it is taken, how many threads are woken
//! for it. The threads themselves are tested by the parse of whole streams
//! (`crates/rav1g-parse/tests/threads.rs`, `rav1g-parse-check`).

use super::*;
use crate::cdf::rav1d_cdf_thread_alloc;

/// A tile that waits for nothing.
fn tile(index: usize, sby: c_int) -> TileWork {
    TileWork {
        index,
        sby,
        waits_for: None,
    }
}

/// A tile that waits until `rows` rows are parsed of the frame whose progress is `progress`.
fn blocked(index: usize, sby: c_int, progress: &Arc<AtomicU32>, rows: u32) -> TileWork {
    let progress = Arc::clone(progress);
    TileWork {
        waits_for: Some(Rows { progress, rows }),
        ..tile(index, sby)
    }
}

/// The work a thread gets next, in words.
fn next(workers: &Workers, queue: &mut Queue) -> String {
    match workers.take(queue) {
        Some(Work::SetUp(frame)) => format!("set up {frame}"),
        Some(Work::LoadCdfs(frame)) => format!("CDFs {frame}"),
        Some(Work::Tile(frame, tile)) => {
            assert!(tile.waits_for.is_none());
            format!("frame {frame} tile {} row {}", tile.index, tile.sby)
        }
        None => "nothing".into(),
    }
}

#[test]
fn waits_follow_the_maps_the_parser_reads() {
    let mut header = Rav1dFrameHeader {
        refidx: [3, 6, 3, 1, 2, 6, 1],
        primary_ref_frame: 5,
        ..Default::default()
    };
    let rf = RefMvsFrame {
        n_mfmvs: 3,
        mfmv_ref: [2, 4, 6],
        mfmv_ref2cur: [1, i32::MIN, 3],
        ..Default::default()
    };

    let refs = EntropyReferences::for_frame(&header, &rf, false);
    assert_eq!(refs.check, 0b0011011);
    assert_eq!(refs.wait, 0);

    let refs = EntropyReferences::for_frame(&header, &rf, true);
    assert_eq!(refs.wait, 0b0000010);

    header.use_ref_frame_mvs = 1;
    let refs = EntropyReferences::for_frame(&header, &rf, true);
    assert_eq!(refs.wait, 0b0001011);
}

/// Frames are set up before a tile is parsed, and the oldest frame comes first: with the last frame
/// in context 0 that is the one in context 1.
#[test]
fn the_oldest_frame_comes_first() {
    let workers = Workers::new(3);
    let queue = &mut *workers.lock();
    queue.last = 0;
    queue.frames[0].step = Some(Step::SetUp);
    queue.frames[1].tiles.extend([tile(0, 0), tile(1, 0)]);
    queue.frames[2].step = Some(Step::SetUp);
    queue.frames[2].tiles.push_back(tile(0, 0));
    assert_eq!(next(&workers, queue), "set up 2");
    assert_eq!(next(&workers, queue), "set up 0");
    assert_eq!(next(&workers, queue), "frame 1 tile 0 row 0");
    // It goes on with the tile whose rows are the first of the frame.
    workers.put(queue, 1, tile(0, 1));
    assert_eq!(next(&workers, queue), "frame 1 tile 1 row 0");
    workers.put(queue, 1, tile(1, 1));
    assert_eq!(next(&workers, queue), "frame 1 tile 0 row 1");
    assert_eq!(next(&workers, queue), "frame 1 tile 1 row 1");
    assert_eq!(next(&workers, queue), "frame 2 tile 0 row 0");
    assert_eq!(next(&workers, queue), "nothing");
}

#[test]
fn a_frame_waits_for_the_cdfs_it_loads() {
    for saved in [CDFS_SAVED, CDFS_FAILED] {
        let workers = Workers::new(2);
        let queue = &mut *workers.lock();
        let cdfs = rav1d_cdf_thread_alloc(true).ok().unwrap();
        queue.frames[1].step = Some(Step::LoadCdfs(cdfs.clone()));
        assert_eq!(queue.ready(4), 0);
        assert_eq!(next(&workers, queue), "nothing");
        cdfs.progress().unwrap().store(saved, Ordering::SeqCst);
        assert_eq!(queue.ready(4), 1);
        assert_eq!(next(&workers, queue), "CDFs 1");
        assert_eq!(next(&workers, queue), "nothing");
        // CDFs that no frame saves (`load_cdfs` without a primary reference).
        queue.frames[1].step = Some(Step::LoadCdfs(CdfThreadContext::default()));
        assert_eq!(next(&workers, queue), "CDFs 1");
    }
}

/// A tile that waits is passed over until the rows are there, or the frame they are of has ended.
#[test]
fn a_tile_waits_for_the_rows_of_a_reference() {
    for (before, after) in [(0, 128), (127, 192), (64, FRAME_ERROR), (64, FRAME_PARSED)] {
        let workers = Workers::new(2);
        let queue = &mut *workers.lock();
        let progress = Arc::new(AtomicU32::new(before));
        workers.put(queue, 0, blocked(3, 1, &progress, 128));
        workers.put(queue, 0, tile(4, 1));
        assert_eq!(workers.tiles_waiting.load(Ordering::SeqCst), 1);
        assert_eq!(queue.ready(4), 1);
        assert_eq!(next(&workers, queue), "frame 0 tile 4 row 1");
        assert_eq!(next(&workers, queue), "nothing");
        assert_eq!(workers.tiles_waiting.load(Ordering::SeqCst), 1);
        progress.store(after, Ordering::SeqCst);
        assert_eq!(queue.ready(4), 1);
        assert_eq!(next(&workers, queue), "frame 0 tile 3 row 1");
        assert_eq!(workers.tiles_waiting.load(Ordering::SeqCst), 0);
    }
}

/// As many threads are woken as there is work for them, and none twice.
#[test]
fn a_thread_is_woken_for_each_piece_of_work() {
    let workers = Workers::new(2);
    let queue = &mut *workers.lock();
    let progress = Arc::new(AtomicU32::new(0));
    let woken = |queue: &Queue| (queue.woken, workers.free.load(Ordering::SeqCst));
    // The threads that wait are counted by the queue; here there are none to be woken.
    queue.waiting = 4;
    queue.frames[0].step = Some(Step::SetUp);
    workers.put(queue, 1, blocked(0, 0, &progress, 64));
    workers.wake(queue, 0);
    assert_eq!(woken(queue), (1, 3), "one piece of work is ready");
    workers.wake(queue, 0);
    assert_eq!(woken(queue), (1, 3), "its thread is on the way");
    workers.put(queue, 1, tile(1, 0));
    workers.wake(queue, 0);
    assert_eq!(woken(queue), (2, 2));
    workers.wake(queue, 1);
    assert_eq!(woken(queue), (3, 1), "and one for work of the sink");
    progress.store(64, Ordering::SeqCst);
    queue.frames[1].tiles.extend([tile(2, 0), tile(3, 0)]);
    workers.wake(queue, 0);
    assert_eq!(woken(queue), (4, 0), "there are no more threads than that");
}

/// A thread that is woken has not looked at the flush yet: it would go on with the sink's work behind it.
#[test]
fn a_flush_waits_for_the_threads_that_are_woken() {
    let workers = Arc::new(Workers::new(1));
    for _ in 0..3 {
        let of_thread = Arc::clone(&workers);
        workers.threads.lock().push(thread::spawn(move || {
            let mut queue = of_thread.lock();
            while !queue.close {
                of_thread.wait(&mut queue);
            }
        }));
    }
    for _ in 0..1000 {
        workers.drop_frames();
        let mut queue = workers.lock();
        assert_eq!((queue.waiting, queue.woken), (3, 0));
        workers.wake(&mut queue, 2);
    }
    workers.stop();
}

/// Two columns of tiles in two rows, which end at 3 and 5 superblock rows.
#[test]
fn the_rows_of_a_frame_are_those_that_every_tile_has() {
    let rows = |before, parsed: [c_int; 4]| rows_parsed(&[3, 5], 2, before, |tile| parsed[tile]);
    assert_eq!(rows(0, [0, 0, 3, 3]), 0);
    assert_eq!(rows(0, [2, 0, 3, 3]), 0);
    assert_eq!(rows(0, [2, 1, 3, 3]), 1);
    // The second row of tiles counts when the first is through.
    assert_eq!(rows(1, [3, 2, 5, 5]), 2);
    assert_eq!(rows(2, [3, 3, 3, 4]), 3);
    assert_eq!(rows(2, [3, 3, 4, 5]), 4);
    assert_eq!(rows(3, [3, 3, 5, 5]), 5);
}
