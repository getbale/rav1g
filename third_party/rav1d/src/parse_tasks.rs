//! rav1g: the worker threads of the parser and the queue of what they do.
//!
//! Upstream's scheduler (`thread_task.rs`, not copied) has thirteen kinds of tasks for two passes
//! over a frame, the second of them the reconstruction with its filters, and hands every superblock
//! row on from task to task. The parse is one pass, and three kinds of work are left ([`Work`]): a
//! frame is set up, it gets the CDFs it loads and its tiles are set up, and a tile is parsed. A
//! tile stays on its thread until it is through or has to wait for the rows of a reference, so a
//! frame of one tile goes through the queue a few times and not at every row, and a thread is woken
//! when there is something for it to do and at no other time.
//!
//! One lock guards the queue. Two values decide what is ready in it and go up without the lock: the
//! rows of a frame that are parsed (`Rav1dThreadPicture::progress`; a later frame projects the
//! motion vectors of them, AV1 7.9, and reads their segment ids, 5.11.21) and the CDFs a frame has
//! saved (`CdfThreadContext::progress`; AV1 7.20). Whoever raises one takes the lock behind it and
//! wakes the threads for what is ready now ([`Workers::wake`]). The rows go up often, so there it
//! asks before whether a tile waits at all ([`Workers::tiles_waiting`]).

use std::collections::VecDeque;
use std::ffi::c_int;
use std::mem;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{fence, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::cdf::{rav1d_cdf_thread_update, CdfThreadContext};
use crate::decode::{
    rav1d_decode_frame_exit, rav1d_decode_frame_init, rav1d_decode_frame_init_cdf,
    rav1d_decode_tile_sbrow,
};
use crate::error::{Rav1dError, Rav1dResult};
use crate::include::dav1d::headers::Rav1dFrameHeader;
use crate::internal::{Rav1dContext, Rav1dFrameContext, Rav1dFrameData, Rav1dTaskContext};
use crate::parse::ParseError;
use crate::refmvs::RefMvsFrame;

#[cfg(test)]
mod tests;

/// `Rav1dThreadPicture::progress` of a frame that is parsed. Below the two: the luma rows that are.
pub(crate) const FRAME_PARSED: u32 = u32::MAX;
/// `Rav1dThreadPicture::progress` of a frame whose parse has failed.
pub(crate) const FRAME_ERROR: u32 = u32::MAX - 1;

/// `CdfThreadContext::progress` of CDFs that can be loaded; 0: they are not saved yet.
pub(crate) const CDFS_SAVED: u32 = 1;
/// `CdfThreadContext::progress` of a frame that failed.
pub(crate) const CDFS_FAILED: u32 = u32::MAX;

/// A tile that has to wait for a reference waits until this many superblock rows more than the next
/// one needs are parsed. The two frames go down side by side then, and without it the tile would
/// wait, and its thread sleep and be woken, at every row.
const ROWS_AHEAD: c_int = 2;

/// The references of a frame that its parse has to look at, bits of the reference types (LAST_FRAME
/// is bit 0). A slot that several types name has the bit of the first.
#[derive(Default)]
pub(crate) struct EntropyReferences {
    /// Those that fail the frame when they have failed: all slots.
    check: u8,
    /// Those whose rows the parse reads.
    wait: u8,
}

impl EntropyReferences {
    pub(crate) fn for_frame(
        header: &Rav1dFrameHeader,
        rf: &RefMvsFrame,
        has_prev_segmap: bool,
    ) -> Self {
        let mut wait_slots = 0u8;
        // The parser keeps a previous map when a block can read it. It comes from the
        // primary reference, including when that reference itself inherited the map.
        if has_prev_segmap {
            wait_slots |= 1 << header.refidx[header.primary_ref_frame as usize];
        }
        if header.use_ref_frame_mvs != 0 {
            for n in 0..rf.n_mfmvs as usize {
                // Both implementations of load_tmvs skip projections beyond the order hint range.
                if rf.mfmv_ref2cur[n] != i32::MIN {
                    wait_slots |= 1 << header.refidx[rf.mfmv_ref[n] as usize];
                }
            }
        }

        let mut seen = 0u8;
        let mut refs = Self::default();
        for (n, &slot) in header.refidx.iter().enumerate() {
            let slot_bit = 1 << slot;
            if seen & slot_bit == 0 {
                seen |= slot_bit;
                refs.check |= 1 << n;
                if wait_slots & slot_bit != 0 {
                    refs.wait |= 1 << n;
                }
            }
        }
        refs
    }
}

/// What a tile waits for: `rows` luma rows of another frame, or the end of that frame's parse.
struct Rows {
    progress: Arc<AtomicU32>,
    rows: u32,
}

/// A tile that is not through and that no thread has.
struct TileWork {
    /// Its number in the frame.
    index: usize,
    /// The superblock row it goes on with, counted from the top of the frame.
    sby: c_int,
    waits_for: Option<Rows>,
}

impl TileWork {
    fn ready(&self) -> bool {
        self.waits_for
            .as_ref()
            .is_none_or(|wait| wait.progress.load(Ordering::SeqCst) >= wait.rows)
    }
}

/// What comes before the tiles of a frame.
enum Step {
    SetUp,
    /// The frame is set up and waits for the CDFs it loads.
    LoadCdfs(CdfThreadContext),
}

impl Step {
    fn ready(&self) -> bool {
        match self {
            Self::SetUp => true,
            Self::LoadCdfs(cdfs) => cdfs
                .progress()
                .is_none_or(|saved| saved.load(Ordering::SeqCst) != 0),
        }
    }
}

/// What is to do in the frame of a frame context (`Rav1dContext::fc`).
#[derive(Default)]
struct FrameWork {
    step: Option<Step>,
    /// In the order of their rows, and the tiles of a row from left to right.
    tiles: VecDeque<TileWork>,
    /// The tiles that are not through: those above and those the threads have.
    unfinished: usize,
}

/// A piece of work a thread takes out of the queue, with the number of its frame context.
enum Work {
    SetUp(usize),
    LoadCdfs(usize),
    Tile(usize, TileWork),
}

/// The part of [`Workers`] that its lock guards.
pub(crate) struct Queue {
    frames: Box<[FrameWork]>,
    /// The frame context of the frame that was sent last. They are used in turn, so the oldest
    /// frame is in the one behind it.
    last: usize,
    /// The threads that wait for work, and those of them that are woken and have not come back yet.
    waiting: usize,
    woken: usize,
    /// The threads that a panic has ended.
    ended: usize,
    close: bool,
}

impl Queue {
    /// The frame contexts from the oldest frame to the one that was sent last.
    fn oldest_first(&self) -> impl Iterator<Item = usize> {
        let (n, last) = (self.frames.len(), self.last);
        (1..=n).map(move |behind| (last + behind) % n)
    }

    /// The threads that wait and that nobody has woken.
    fn free(&self) -> usize {
        self.waiting - self.woken
    }

    /// The pieces of work that are ready; stops counting at `most`.
    fn ready(&self, most: usize) -> usize {
        let steps = self.frames.iter().filter_map(|frame| frame.step.as_ref());
        let tiles = self.frames.iter().flat_map(|frame| &frame.tiles);
        let ready = steps.map(Step::ready).chain(tiles.map(TileWork::ready));
        ready.filter(|&ready| ready).take(most).count()
    }
}

/// The worker threads of a parser with more than one thread, and their queue.
pub(crate) struct Workers {
    queue: Mutex<Queue>,
    /// The threads without work wait here.
    work: Condvar,
    /// A flush waits here until all of them do.
    all_wait: Condvar,
    /// The tiles of the queue with [`TileWork::waits_for`]. Raised before the tile's thread looks
    /// at the rows for the last time, read behind the rows that went up: one of the two sees the
    /// other.
    tiles_waiting: AtomicUsize,
    /// [`Queue::free`], for the thread of a tile that has work of the sink for one of them.
    free: AtomicUsize,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Workers {
    /// For `frames` frames in parse. The threads come with [`Self::start`].
    pub(crate) fn new(frames: usize) -> Self {
        Self {
            queue: Mutex::new(Queue {
                frames: (0..frames).map(|_| FrameWork::default()).collect(),
                last: 0,
                waiting: 0,
                woken: 0,
                ended: 0,
                close: false,
            }),
            work: Condvar::new(),
            all_wait: Condvar::new(),
            tiles_waiting: AtomicUsize::new(0),
            free: AtomicUsize::new(0),
            threads: Mutex::default(),
        }
    }

    /// Starts the threads of a context. When the system does not give them all, those it gave end
    /// again.
    pub(crate) fn start(c: &Arc<Rav1dContext>) -> Rav1dResult {
        for n in 0..c.n_threads {
            let context = Arc::clone(c);
            let thread = thread::Builder::new()
                // Don't set stack size like `dav1d` does.
                // See <https://github.com/memorysafety/rav1d/issues/889>.
                .name(format!("rav1d-worker-{n}"))
                .spawn(move || run_worker(&context));
            match thread {
                Ok(thread) => c.workers.threads.lock().push(thread),
                Err(_) => {
                    c.workers.stop();
                    return Err(Rav1dError::OutOfMemory);
                }
            }
        }
        Ok(())
    }

    /// The threads end, and the call returns when they have. They are in no frame
    /// ([`Self::drop_frames`]).
    pub(crate) fn stop(&self) {
        let mut queue = self.queue.lock();
        queue.close = true;
        queue.woken = queue.waiting;
        self.work.notify_all();
        drop(queue);
        for thread in mem::take(&mut *self.threads.lock()) {
            // Its panic, if it had one, was caught ([`run_worker`]).
            let _ = thread.join();
        }
    }

    /// For a flush, with `Rav1dContext::flush` set: returns when every thread has left the frame it
    /// was in and waits, none of them woken, and empties the queue.
    pub(crate) fn drop_frames(&self) {
        let threads = self.threads.lock().len();
        let mut queue = self.queue.lock();
        while queue.free() + queue.ended < threads {
            self.all_wait.wait(&mut queue);
        }
        queue.frames.fill_with(FrameWork::default);
        self.tiles_waiting.store(0, Ordering::SeqCst);
    }

    /// The lock of the queue. The end of a frame is told with it
    /// (`Rav1dFrameContextTaskThread::cond`).
    pub(crate) fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock()
    }

    /// The next piece of work that is ready. A frame is set up before anything else, since that
    /// gives the other threads work, and what is older comes first.
    fn take(&self, queue: &mut Queue) -> Option<Work> {
        for n in queue.oldest_first() {
            let step = &mut queue.frames[n].step;
            if step.as_ref().is_some_and(Step::ready) {
                return Some(match step.take()? {
                    Step::SetUp => Work::SetUp(n),
                    Step::LoadCdfs(_) => Work::LoadCdfs(n),
                });
            }
        }
        for n in queue.oldest_first() {
            let tiles = &mut queue.frames[n].tiles;
            if let Some(at) = tiles.iter().position(TileWork::ready) {
                let mut tile = tiles.remove(at)?;
                self.waits_no_longer(&mut tile);
                return Some(Work::Tile(n, tile));
            }
        }
        None
    }

    /// A tile goes back into the queue.
    fn put(&self, queue: &mut Queue, frame: usize, tile: TileWork) {
        if tile.waits_for.is_some() {
            self.tiles_waiting.fetch_add(1, Ordering::SeqCst);
        }
        let tiles = &mut queue.frames[frame].tiles;
        let place = (tile.sby, tile.index);
        let at = tiles.partition_point(|other| (other.sby, other.index) < place);
        tiles.insert(at, tile);
    }

    fn waits_no_longer(&self, tile: &mut TileWork) {
        if tile.waits_for.take().is_some() {
            self.tiles_waiting.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Wakes threads that wait, as many as there are pieces of work ready and `more`, less those
    /// that are woken already.
    fn wake(&self, queue: &mut Queue, more: usize) {
        let free = queue.free();
        if free == 0 {
            return;
        }
        let ready = queue.ready(queue.waiting) + more;
        let wanted = ready.saturating_sub(queue.woken).min(free);
        for _ in 0..wanted {
            self.work.notify_one();
        }
        queue.woken += wanted;
        self.free.store(queue.free(), Ordering::SeqCst);
    }

    /// The calling thread has nothing to do until it is woken. (`parking_lot` wakes a thread for a
    /// notification and at no other time, so the count of those that are woken holds.)
    fn wait(&self, queue: &mut MutexGuard<'_, Queue>) {
        queue.waiting += 1;
        self.free.store(queue.free(), Ordering::SeqCst);
        self.all_wait.notify_one();
        self.work.wait(queue);
        queue.waiting -= 1;
        queue.woken = queue.woken.saturating_sub(1);
    }
}

/// More than one frame in parse: a frame is set up and parsed by the threads, and the call returns
/// at once.
pub(crate) fn send_frame(c: &Rav1dContext, fc: &Rav1dFrameContext) {
    let mut queue = c.workers.lock();
    queue.last = fc.index;
    queue.frames[fc.index].step = Some(Step::SetUp);
    c.workers.wake(&mut queue, 0);
}

/// One frame in parse, which is set up: the threads parse its tiles, and the call returns when they
/// are through, for its thread to end the frame. When one of them has ended with a panic
/// (`Rav1dContext::broken`) it returns at once, and the others may still be in the frame.
pub(crate) fn parse_tiles(c: &Rav1dContext, fc: &Rav1dFrameContext) -> Rav1dResult {
    let mut queue = c.workers.lock();
    queue_tiles(&mut queue, fc);
    c.workers.wake(&mut queue, 0);
    while queue.frames[fc.index].unfinished != 0 && !c.broken.load(Ordering::SeqCst) {
        fc.task_thread.cond.wait(&mut queue);
    }
    tiles_result(fc)
}

/// How the parse of the tiles of a frame has ended.
fn tiles_result(fc: &Rav1dFrameContext) -> Rav1dResult {
    if fc.task_thread.failed.load(Ordering::SeqCst) {
        Err(Rav1dError::InvalidArgument)
    } else {
        Ok(())
    }
}

fn queue_tiles(queue: &mut Queue, fc: &Rav1dFrameContext) {
    let f = fc.data.try_read().unwrap();
    let work = &mut queue.frames[fc.index];
    work.unfinished = f.ts.len();
    // The tiles are numbered row by row, which is the order of the queue.
    work.tiles
        .extend(f.ts.iter().enumerate().map(|(index, ts)| TileWork {
            index,
            sby: ts.tiling.row_start >> f.sb_shift,
            waits_for: None,
        }));
}

/// A panic has ended a worker thread or the call that sends the data, and a frame it worked on
/// never ends. The context is good for `rav1d_close` only: the thread that sends data stops waiting
/// for a frame and gets an error, the workers take no more work, and the sink is told, whose own
/// waits may be for that frame. With the lock of the queue.
pub(crate) fn rav1d_context_broken(c: &Rav1dContext, _queue: &Queue) {
    c.broken.store(true, Ordering::SeqCst);
    for fc in c.fc.iter() {
        fc.task_thread.cond.notify_all();
    }
    c.sink.broken();
}

/// A worker thread, with its panics caught. A panic is a bug of the parser or of the sink, not a
/// damaged stream; whoever waits for the frame the thread worked on would wait for ever.
fn run_worker(c: &Rav1dContext) {
    if catch_unwind(AssertUnwindSafe(|| worker(c))).is_ok() {
        return;
    }
    // The lock was released when the panic unwound the thread, if it had it.
    let mut queue = c.workers.lock();
    queue.ended += 1;
    c.workers.all_wait.notify_one();
    rav1d_context_broken(c, &queue);
}

fn worker(c: &Rav1dContext) {
    let workers = &c.workers;
    let mut t = Rav1dTaskContext::new();
    let mut ask_sink = true;
    let mut queue = workers.lock();
    while !queue.close {
        if c.flush.load(Ordering::SeqCst) || c.broken.load(Ordering::SeqCst) {
            workers.wait(&mut queue);
            continue;
        }
        if let Some(work) = workers.take(&mut queue) {
            workers.wake(&mut queue, 0);
            drop(queue);
            queue = match work {
                Work::SetUp(frame) => set_up_frame(c, &c.fc[frame]),
                Work::LoadCdfs(frame) => load_cdfs(c, &c.fc[frame]),
                Work::Tile(frame, tile) => parse_tile(c, &mut t, &c.fc[frame], tile),
            };
            ask_sink = true;
            continue;
        }
        // The sink may have work for a thread without any (`ParseSink::idle_work`). The thread says
        // that it waits before it asks: a tile's thread that has some behind the question finds it
        // and wakes it.
        if ask_sink {
            workers.free.store(queue.free() + 1, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if c.sink.idle_work_pending() {
                workers.free.store(queue.free(), Ordering::SeqCst);
                drop(queue);
                ask_sink = c.sink.idle_work();
                queue = workers.lock();
                continue;
            }
        }
        workers.wait(&mut queue);
        ask_sink = true;
    }
}

/// [`Step::SetUp`].
fn set_up_frame<'c>(c: &'c Rav1dContext, fc: &Rav1dFrameContext) -> MutexGuard<'c, Queue> {
    let start = fc.task_thread.stats.init_start();
    let res = rav1d_decode_frame_init(c, fc);
    fc.task_thread.stats.init_done(start);
    if res.is_err() {
        let f = fc.data.try_read().unwrap();
        f.parse_failure.record(ParseError::Memory, None);
    }
    let mut queue = c.workers.lock();
    match res {
        Ok(()) => {
            let cdfs = CdfThreadContext::clone(&fc.in_cdf());
            queue.frames[fc.index].step = Some(Step::LoadCdfs(cdfs));
        }
        Err(_) => end_frame(c, fc, &queue, res),
    }
    queue
}

/// [`Step::LoadCdfs`]: the CDFs are there, and the tiles can be set up.
fn load_cdfs<'c>(c: &'c Rav1dContext, fc: &Rav1dFrameContext) -> MutexGuard<'c, Queue> {
    let start = fc.task_thread.stats.cdf_start();
    let res = {
        let mut f = fc.data.try_write().unwrap();
        let cdfs = fc.in_cdf();
        let saved = cdfs.progress().map(|saved| saved.load(Ordering::SeqCst));
        if saved == Some(CDFS_FAILED) {
            f.parse_failure.record(ParseError::Cdf, None);
            Err(Rav1dError::InvalidArgument)
        } else {
            rav1d_decode_frame_init_cdf(c, fc, &mut f, &cdfs)
        }
    };
    fc.task_thread.stats.cdf_done(start);
    let mut queue = c.workers.lock();
    match res {
        Ok(()) => queue_tiles(&mut queue, fc),
        Err(_) => end_frame(c, fc, &queue, res),
    }
    queue
}

/// Why a thread stops with a tile ([`parse_rows`]).
enum Stop {
    /// It is through, or its frame has failed.
    End,
    /// It goes back into the queue.
    Queue,
    /// The parser is flushed. The flush ends the frame; nothing more is done in it.
    Flush,
}

fn parse_tile<'c>(
    c: &'c Rav1dContext,
    t: &mut Rav1dTaskContext,
    fc: &Rav1dFrameContext,
    mut tile: TileWork,
) -> MutexGuard<'c, Queue> {
    let f = fc.data.try_read().unwrap();

    // The time of the parse, for the sink.
    let ticks = c.sink.ticks();
    let start = fc.task_thread.stats.tile_start();
    let stop = parse_rows(c, t, fc, &f, &mut tile);
    fc.task_thread.stats.tile_end(start);
    c.sink.tile_time(f.sink_frame, ticks);

    match stop {
        Stop::Flush => c.workers.lock(),
        Stop::Queue => {
            let mut queue = c.workers.lock();
            // The thread the frame fails on lets the tiles of the queue go with the lock
            // ([`fail_frame`]): this one came too late for it, or it is let go there.
            if fc.task_thread.failed.load(Ordering::SeqCst) {
                tile.waits_for = None;
            }
            c.workers.put(&mut queue, fc.index, tile);
            queue
        }
        Stop::End => {
            save_cdfs(c, fc, &f, tile.index);
            // The CDFs are out, and what waited for them may have started. The sink finishes the
            // tile (`ParseSink::tile_finish`) without the lock; the frame ends behind it.
            c.sink.tile_finish(f.sink_frame, tile.index);
            drop(f);
            let mut queue = c.workers.lock();
            let work = &mut queue.frames[fc.index];
            work.unfinished -= 1;
            if work.unfinished == 0 {
                if c.fc.len() > 1 {
                    end_frame(c, fc, &queue, tiles_result(fc));
                } else {
                    // The thread in `parse_tiles` ends it.
                    fc.task_thread.cond.notify_one();
                }
            }
            queue
        }
    }
}

/// Parses a tile from its next superblock row on, as far as it goes without waiting.
fn parse_rows(
    c: &Rav1dContext,
    t: &mut Rav1dTaskContext,
    fc: &Rav1dFrameContext,
    f: &Rav1dFrameData,
    tile: &mut TileWork,
) -> Stop {
    let workers = &c.workers;
    let row_end = f.ts[tile.index].tiling.row_end;
    t.ts = tile.index;
    loop {
        if c.flush.load(Ordering::SeqCst) {
            return Stop::Flush;
        }
        if fc.task_thread.failed.load(Ordering::SeqCst) {
            return Stop::End;
        }
        match missing_rows(f, tile.sby) {
            Ok(None) => {}
            Ok(rows) => {
                fc.task_thread.stats.blocked_by_refs();
                tile.waits_for = rows;
                return Stop::Queue;
            }
            Err(()) => {
                fail_frame(c, fc, f);
                return Stop::End;
            }
        }
        t.b.y = tile.sby << f.sb_shift;
        if rav1d_decode_tile_sbrow(c, t, f).is_err() {
            if c.flush.load(Ordering::SeqCst) {
                return Stop::Flush;
            }
            fail_frame(c, fc, f);
            return Stop::End;
        }
        tile.sby += 1;

        // What the row has for the other threads: the tiles of later frames that waited for it, and
        // work of the sink for a thread that has none.
        let rows = publish_rows(f, tile) && workers.tiles_waiting.load(Ordering::SeqCst) != 0;
        let sink = c.sink.idle_work_pending() && {
            fence(Ordering::SeqCst);
            workers.free.load(Ordering::SeqCst) != 0
        };
        if rows || sink {
            workers.wake(&mut workers.lock(), sink.into());
        }

        if tile.sby << f.sb_shift >= row_end {
            return Stop::End;
        }
        if !c.parse_tile_keeps_thread {
            return Stop::Queue;
        }
    }
}

/// The rows of a reference that superblock row `sby` of a frame reads and that are not parsed yet.
/// `Err`: a reference has failed, and so does the frame. (The host looks at the references again in
/// decoding order before it records the frame, also at those that fail when this frame is parsed.)
fn missing_rows(f: &Rav1dFrameData, sby: c_int) -> Result<Option<Rows>, ()> {
    let mut missing = None;
    let mut refs = f.entropy_refs.check;
    while refs != 0 {
        let n = refs.trailing_zeros() as usize;
        refs &= refs - 1;
        let progress = f.refp[n].progress.as_ref().unwrap();
        let parsed = progress.load(Ordering::SeqCst);
        if parsed == FRAME_ERROR {
            f.parse_failure.record(ParseError::Reference(n as u8), None);
            return Err(());
        }
        let luma_rows = |sb_rows: c_int| (sb_rows << (f.sb_shift + 2)) as u32;
        if f.entropy_refs.wait & (1 << n) != 0 && parsed < luma_rows(sby + 1) && missing.is_none() {
            missing = Some(Rows {
                progress: Arc::clone(progress),
                rows: luma_rows(sby + 1 + ROWS_AHEAD),
            });
        }
    }
    Ok(missing)
}

/// A tile is parsed down to its superblock row `tile.sby`. Returns whether the rows of the frame
/// that are parsed, those that are in every tile, went up with it.
fn publish_rows(f: &Rav1dFrameData, tile: &TileWork) -> bool {
    let Some(progress) = &f.sr_cur.progress else {
        return false;
    };
    // This tile's rows first, then those of the others: of two threads that do so at the same time
    // one sees both.
    f.ts[tile.index].progress.store(tile.sby, Ordering::SeqCst);
    let before = progress.load(Ordering::SeqCst);
    if before >= FRAME_ERROR {
        return false;
    }
    let tiling = &f.frame_hdr().tiling;
    let rows_before = (before >> (f.sb_shift + 2)) as c_int;
    let rows = rows_parsed(
        &tiling.row_start_sb[1..=tiling.rows as usize],
        tiling.cols as usize,
        rows_before,
        |tile| f.ts[tile].progress.load(Ordering::SeqCst),
    );
    let rows = if rows >= f.sbh {
        FRAME_PARSED
    } else {
        (rows << (f.sb_shift + 2)) as u32
    };
    rows > before && progress.fetch_max(rows, Ordering::SeqCst) < rows
}

/// The superblock rows from the top of a frame that are parsed in every tile: `row_ends` is where
/// each row of tiles ends, `parsed` how far a tile is, both from the top of the frame, and `before`
/// a number of rows that are known to be.
fn rows_parsed(
    row_ends: &[u16],
    cols: usize,
    before: c_int,
    parsed: impl Fn(usize) -> c_int,
) -> c_int {
    let mut rows = before;
    for (tile_row, &end) in row_ends.iter().enumerate() {
        let end = c_int::from(end);
        if end <= rows {
            continue;
        }
        let tiles = tile_row * cols..(tile_row + 1) * cols;
        rows = tiles.map(&parsed).min().unwrap_or(end);
        if rows < end {
            break;
        }
    }
    rows
}

/// The tile whose CDFs the frame saves (`context_update_tile_id`, AV1 5.9.15) is through, or the
/// frame has failed: the frames that load them can go on.
fn save_cdfs(c: &Rav1dContext, fc: &Rav1dFrameContext, f: &Rav1dFrameData, tile: usize) {
    let frame_hdr = f.frame_hdr();
    if frame_hdr.refresh_context == 0
        || !fc.task_thread.update_set.get()
        || frame_hdr.tiling.update as usize != tile
    {
        return;
    }
    let failed = fc.task_thread.failed.load(Ordering::SeqCst);
    if !failed {
        rav1d_cdf_thread_update(
            frame_hdr,
            &mut f.out_cdf.cdf_write(),
            &f.ts[tile].context.try_lock().unwrap().cdf,
        );
    }
    if let Some(progress) = f.out_cdf.progress() {
        progress.store(
            if failed { CDFS_FAILED } else { CDFS_SAVED },
            Ordering::SeqCst,
        );
        c.workers.wake(&mut c.workers.lock(), 0);
    }
}

/// The parse of a frame fails, for the reason that is recorded: its tiles end where they are, those
/// that wait for a reference too, and the frames that refer to it fail.
fn fail_frame(c: &Rav1dContext, fc: &Rav1dFrameContext, f: &Rav1dFrameData) {
    fc.task_thread.failed.store(true, Ordering::SeqCst);
    if let Some(progress) = &f.sr_cur.progress {
        progress.store(FRAME_ERROR, Ordering::SeqCst);
    }
    let mut queue = c.workers.lock();
    for tile in &mut queue.frames[fc.index].tiles {
        c.workers.waits_no_longer(tile);
    }
    c.workers.wake(&mut queue, 0);
}

/// More than one frame in parse: the parse of a frame has ended, or it did not start. With the lock
/// of the queue, which its thread goes on with: it takes and wakes the threads for what waited for
/// this frame.
fn end_frame(c: &Rav1dContext, fc: &Rav1dFrameContext, _queue: &Queue, res: Rav1dResult) {
    if let Some(progress) = &fc.data.try_read().unwrap().sr_cur.progress {
        progress.store(
            if res.is_ok() {
                FRAME_PARSED
            } else {
                FRAME_ERROR
            },
            Ordering::SeqCst,
        );
    }
    let _ = rav1d_decode_frame_exit(c, fc, res);
    fc.task_thread.cond.notify_all();
}
