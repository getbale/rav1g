// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! When the pipeline states of a device are compiled, on which thread, and who waits for them
//! (`compute.rs` has the states; docs/integration.md, "Preparing the pipeline states").
//!
//! A state is compiled once, by one thread, and is then ready for good (or failed for good). There are
//! four priorities. Helpers take Needed and Batch, and one background thread takes any, highest first.
//! Only Needed runs above normal on workers. The rest runs at the lowest priority so the application's
//! UI can use the four shared cores. A decoder, frame or dispatch also compiles its own Needed states.
//! The device wait leaves the work to the workers unless none can take it. Once a decoder starts, the
//! background thread finishes the batch (Rest) after states the stream may need later (Background).
//!
//! Every thread of the schedule exits when there is nothing left for it: no thread waits idle while
//! decoders run. Threads are started again by the next request.

#[cfg(all(windows, feature = "d3d12"))]
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{JoinHandle, ThreadId};
use std::time::Instant;
#[cfg(all(windows, feature = "d3d12"))]
use windows::Win32::Foundation::HANDLE;
#[cfg(all(windows, feature = "d3d12"))]
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_LOWEST,
};

use super::log::log;
use super::thread::{lock, spawn_thread};

/// Who waits for a state.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Priority {
    /// Prepared states left after a decoder starts.
    Rest,
    /// Nobody yet: a state a decoder may need later.
    Background,
    /// The states the device prepares at its creation.
    Batch,
    /// A creation, a frame or a dispatch.
    Needed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Idle,
    Queued(Priority),
    Compiling(Option<ThreadId>), // None for a waiter.
    Ready,
    Failed(i32),
}

/// A request that is logged when its states are complete.
struct Request {
    label: String,
    /// The states that were not ready when it was made.
    slots: Vec<usize>,
    left: usize,
    begin: Instant,
    threads: usize,
    failed: i32,
}

/// What the log of a complete request has.
pub(crate) struct Report {
    pub label: String,
    /// The states that were not ready when it was made, and the microseconds each took to compile.
    pub slots: Vec<usize>,
    pub micros: Vec<u64>,
    /// From the request to the end of its last state.
    pub wall_micros: u64,
    pub threads: usize,
    /// The codes of the states that failed, or'ed; 0 when every state was created.
    pub failed: i32,
}

struct State {
    slots: Vec<Slot>,
    micros: Vec<u64>,
    /// The helper threads of the Needed and Batch states that are running, and the background thread.
    urgent_workers: usize,
    background_worker: bool,
    handles: Vec<JoinHandle<()>>,
    closing: bool,
    requests: Vec<Request>,
}

/// Compiles a state: its pipeline into its slot of the library. `Err` is the code of the failure.
pub(crate) type Compile = dyn Fn(usize) -> Result<(), i32> + Send + Sync;
/// Writes the line of a complete request.
pub(crate) type ReportFn = dyn Fn(&Report) + Send + Sync;

/// The schedule of the states of one library.
pub(crate) struct Scheduler {
    state: Mutex<State>,
    changed: Condvar,
    /// The device's threads (`pipeline_threads`, at most 6).
    threads: usize,
    compile: Box<Compile>,
    report: Box<ReportFn>,
}

fn raise(worker: &JoinHandle<()>) {
    #[cfg(all(windows, feature = "d3d12"))]
    // SAFETY: the join handle owns this thread handle throughout the call.
    let _ = unsafe { SetThreadPriority(HANDLE(worker.as_raw_handle()), THREAD_PRIORITY_ABOVE_NORMAL) };
    #[cfg(not(all(windows, feature = "d3d12")))]
    let _ = worker;
}

impl Scheduler {
    /// A schedule of `count` states, none of them compiled, with `threads` threads for the batch.
    pub(crate) fn new(count: usize, threads: usize, compile: Box<Compile>, report: Box<ReportFn>) -> Arc<Scheduler> {
        Arc::new(Scheduler {
            state: Mutex::new(State {
                slots: vec![Slot::Idle; count],
                micros: vec![0; count],
                urgent_workers: 0,
                background_worker: false,
                handles: Vec::new(),
                closing: false,
                requests: Vec::new(),
            }),
            changed: Condvar::new(),
            threads,
            compile,
            report,
        })
    }

    /// Queues the states `slots` at `priority` (a state that is queued lower is raised to it) and starts
    /// the threads for them: the device's threads for the batch, one fewer for needed states (the waiter
    /// is the other), one background thread. With `label`, the request is logged when its states are
    /// complete. Returns the states that were not ready.
    pub(crate) fn queue(self: &Arc<Self>, slots: &[usize], priority: Priority, label: Option<&str>) -> Vec<usize> {
        let mut state = lock(&self.state);
        let pending = Self::enqueue(&mut state, slots, priority);
        if let Some(label) = label
            && !pending.is_empty()
        {
            let threads = match priority {
                Priority::Rest | Priority::Background => 1,
                Priority::Batch => self.threads,
                Priority::Needed => self.threads.max(1),
            };
            let failed = Self::failures(&state, slots);
            state.requests.push(Request {
                label: label.to_string(),
                slots: pending.clone(),
                left: pending.len(),
                begin: Instant::now(),
                threads,
                failed,
            });
        }
        let cap = if priority == Priority::Needed { self.threads.saturating_sub(1) } else { self.threads };
        self.start_workers(&mut state, cap);
        pending
    }

    /// Waits until every state of `slots` is ready or failed; the calling thread compiles those of them
    /// that no thread has begun. The code of the states that failed, or'ed, or 0.
    pub(crate) fn wait(self: &Arc<Self>, slots: &[usize], label: Option<&str>) -> i32 {
        let pending = self.queue(slots, Priority::Needed, label);
        let mut state = lock(&self.state);
        loop {
            if let Some(&slot) = pending.iter().find(|&&slot| matches!(state.slots[slot], Slot::Queued(_) | Slot::Idle))
            {
                state.slots[slot] = Slot::Compiling(None);
                drop(state);
                self.run(slot);
                state = lock(&self.state);
                continue;
            }
            if pending.iter().all(|&slot| matches!(state.slots[slot], Slot::Ready | Slot::Failed(_))) {
                return Self::failures(&state, slots);
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Leave the batch to the background thread, unless it could not start.
    pub(crate) fn defer_batch(self: &Arc<Self>) {
        let mut state = lock(&self.state);
        if !state.slots.contains(&Slot::Queued(Priority::Batch)) {
            return;
        }
        self.start_background(&mut state);
        if state.background_worker {
            for slot in &mut state.slots {
                if *slot == Slot::Queued(Priority::Batch) {
                    *slot = Slot::Queued(Priority::Rest);
                }
            }
        }
    }

    pub(crate) fn unfinished(&self) -> usize {
        lock(&self.state).slots.iter().filter(|s| matches!(s, Slot::Queued(_) | Slot::Compiling(_))).count()
    }

    /// Wait for the device batch without promoting it. Only take work that has no worker even after
    /// retrying a failed spawn. A background worker can take any state, helpers only Batch and Needed.
    pub(crate) fn wait_plain(self: &Arc<Self>, slots: &[usize]) -> i32 {
        let mut state = lock(&self.state);
        loop {
            let mut done = true;
            let mut fallback = None;
            for &slot in slots {
                let priority = match state.slots[slot] {
                    Slot::Ready | Slot::Failed(_) => continue,
                    Slot::Compiling(_) => {
                        done = false;
                        continue;
                    }
                    Slot::Idle => {
                        state.slots[slot] = Slot::Queued(Priority::Batch);
                        Priority::Batch
                    }
                    Slot::Queued(p) => p,
                };
                done = false;
                let covered = |s: &State| s.background_worker || (priority >= Priority::Batch && s.urgent_workers > 0);
                if !covered(&state) {
                    self.start_workers(&mut state, self.threads);
                    if !covered(&state) {
                        fallback = Some(slot);
                        break;
                    }
                }
            }
            if done {
                return Self::failures(&state, slots);
            }
            if let Some(slot) = fallback {
                state.slots[slot] = Slot::Compiling(None);
                drop(state);
                self.run(slot);
                state = lock(&self.state);
            } else {
                state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    /// The state is ready.
    #[cfg(test)]
    pub(crate) fn is_ready(&self, slot: usize) -> bool {
        lock(&self.state).slots[slot] == Slot::Ready
    }

    /// Stops the schedule: nothing queued is compiled any more, and the threads are joined (a state that
    /// is being compiled is finished first). For the release of the library.
    pub(crate) fn close(&self) {
        let handles = {
            let mut state = lock(&self.state);
            state.closing = true;
            for slot in &mut state.slots {
                if matches!(slot, Slot::Queued(_)) {
                    *slot = Slot::Idle;
                }
            }
            for worker in &state.handles {
                raise(worker);
            }
            std::mem::take(&mut state.handles)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn failures(state: &State, slots: &[usize]) -> i32 {
        slots
            .iter()
            .fold(0, |codes, &slot| if let Slot::Failed(code) = state.slots[slot] { codes | code } else { codes })
    }

    fn enqueue(state: &mut State, slots: &[usize], priority: Priority) -> Vec<usize> {
        let mut pending = Vec::new();
        for &slot in slots {
            match state.slots[slot] {
                Slot::Idle => state.slots[slot] = Slot::Queued(priority),
                Slot::Queued(queued) => state.slots[slot] = Slot::Queued(queued.max(priority)),
                Slot::Compiling(Some(id)) if priority == Priority::Needed => {
                    if let Some(worker) = state.handles.iter().find(|h| h.thread().id() == id) {
                        raise(worker);
                    }
                }
                Slot::Compiling(_) => {}
                Slot::Ready | Slot::Failed(_) => continue,
            }
            if !pending.contains(&slot) {
                pending.push(slot);
            }
        }
        pending
    }

    /// Starts helper threads for the queued Batch and Needed states, up to `cap` running, and the
    /// background thread when there are background states and it does not run.
    fn start_workers(self: &Arc<Self>, state: &mut MutexGuard<'_, State>, cap: usize) {
        if state.closing {
            return;
        }
        // The handles of the threads that have exited.
        let mut index = 0;
        while index < state.handles.len() {
            if state.handles[index].is_finished() {
                let _ = state.handles.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        let urgent = state.slots.iter().filter(|slot| matches!(slot, Slot::Queued(p) if *p >= Priority::Batch)).count();
        while state.urgent_workers < cap.min(urgent) {
            let scheduler = self.clone();
            match spawn_thread("rav1g-pipelines", move || scheduler.work(true)) {
                Ok(handle) => {
                    state.urgent_workers += 1;
                    state.handles.push(handle);
                }
                Err(error) => {
                    // Whoever waits compiles what is left (`wait`, `wait_plain`).
                    log(true, &format!("MEMORY FAILED pipeline worker thread: {error}"));
                    break;
                }
            }
        }
        let background = state.slots.iter().any(|s| matches!(s, Slot::Queued(p) if *p < Priority::Batch));
        if background {
            self.start_background(state);
        }
    }

    fn start_background(self: &Arc<Self>, state: &mut State) {
        if !state.closing && !state.background_worker {
            let scheduler = self.clone();
            match spawn_thread("rav1g-pipelines-idle", move || scheduler.work(false)) {
                Ok(handle) => {
                    state.background_worker = true;
                    state.handles.push(handle);
                }
                // The states stay queued: a frame that needs one compiles it then.
                Err(error) => log(true, &format!("MEMORY FAILED pipeline background thread: {error}")),
            }
        }
    }

    /// A thread of the schedule: takes the queued state of the highest priority until none is left (a
    /// helper takes only Batch and Needed states, the background thread any).
    fn work(self: Arc<Self>, urgent: bool) {
        let id = std::thread::current().id();
        loop {
            let mut state = lock(&self.state);
            let next = if state.closing { None } else { Self::next(&state, urgent) };
            let Some((slot, taken)) = next else {
                if urgent {
                    state.urgent_workers -= 1;
                } else {
                    state.background_worker = false;
                }
                return;
            };
            // A waiter can raise this worker while it compiles. Reset even between two batch states,
            // under the same lock as the raise, so it applies to exactly the intended state.
            state.slots[slot] = Slot::Compiling(Some(id));
            #[cfg(not(all(windows, feature = "d3d12")))]
            let _ = taken;
            #[cfg(all(windows, feature = "d3d12"))]
            {
                let level = if taken == Priority::Needed { THREAD_PRIORITY_ABOVE_NORMAL } else { THREAD_PRIORITY_LOWEST };
                // SAFETY: the pseudo handle of this thread.
                let _ = unsafe { SetThreadPriority(GetCurrentThread(), level) };
            }
            drop(state);
            self.run(slot);
        }
    }

    fn next(state: &State, urgent: bool) -> Option<(usize, Priority)> {
        let lowest = if urgent { Priority::Batch } else { Priority::Rest };
        let mut best: Option<(usize, Priority)> = None;
        for (slot, entry) in state.slots.iter().enumerate() {
            if let Slot::Queued(priority) = *entry
                && priority >= lowest
                && best.is_none_or(|(_, other)| priority > other)
            {
                best = Some((slot, priority));
            }
        }
        best
    }

    /// Compiles a state this thread has taken (it is `Compiling`), and logs the requests it completes.
    fn run(&self, slot: usize) {
        let start = Instant::now();
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.compile)(slot))) {
            Ok(result) => result,
            Err(_) => {
                log(true, &format!("MEMORY FAILED compute pipeline state {slot} panicked during compilation"));
                Err(-2147467259i32) // E_FAIL (0x80004005)
            }
        };
        let micros = start.elapsed().as_micros() as u64;
        let mut reports = Vec::new();
        {
            let mut state = lock(&self.state);
            state.micros[slot] = micros;
            state.slots[slot] = match result {
                Ok(()) => Slot::Ready,
                Err(code) => Slot::Failed(code),
            };
            let mut index = 0;
            while index < state.requests.len() {
                let request = &mut state.requests[index];
                if request.slots.contains(&slot) {
                    request.left -= 1;
                    if let Err(code) = result {
                        request.failed |= code;
                    }
                }
                if request.left == 0 {
                    let request = state.requests.swap_remove(index);
                    let micros = request.slots.iter().map(|&slot| state.micros[slot]).collect();
                    reports.push(Report {
                        label: request.label,
                        slots: request.slots,
                        micros,
                        wall_micros: request.begin.elapsed().as_micros() as u64,
                        threads: request.threads,
                        failed: request.failed,
                    });
                } else {
                    index += 1;
                }
            }
        }
        for report in &reports {
            (self.report)(report);
        }
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::super::thread::spawn_test;
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use windows::Win32::System::Threading::GetThreadPriority;

    const TIMEOUT: Duration = Duration::from_secs(5);

    struct Started {
        slot: usize,
        thread: ThreadId,
        level: i32,
        release: mpsc::Sender<()>,
        after: mpsc::Receiver<i32>,
    }

    impl Started {
        fn finish(self) -> i32 {
            self.release.send(()).unwrap();
            self.after.recv_timeout(TIMEOUT).unwrap()
        }
    }

    fn gated(threads: usize) -> (Arc<Scheduler>, mpsc::Receiver<Started>) {
        let (tx, rx) = mpsc::channel();
        let compile = Box::new(move |slot| {
            // SAFETY: the pseudo handle of the compiling thread.
            let priority = || unsafe { GetThreadPriority(GetCurrentThread()) };
            let (release, gate) = mpsc::channel();
            let (done, after) = mpsc::channel();
            tx.send(Started { slot, thread: std::thread::current().id(), level: priority(), release, after }).unwrap();
            gate.recv_timeout(TIMEOUT).unwrap();
            done.send(priority()).unwrap();
            Ok(())
        });
        (Scheduler::new(6, threads, compile, Box::new(|_| {})), rx)
    }

    fn until(mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < TIMEOUT);
            std::thread::yield_now();
        }
    }

    /// On a helper (Batch) and on the background thread (the lower two).
    #[test]
    fn raise_in_flight_ends_with_the_state() {
        for priority in [Priority::Batch, Priority::Background, Priority::Rest] {
            let (s, rx) = gated(1);
            s.queue(&[0, 1], priority, None);
            let first = rx.recv_timeout(TIMEOUT).unwrap();
            let worker = first.thread;
            assert_eq!((first.slot, first.level), (0, THREAD_PRIORITY_LOWEST.0));
            s.queue(&[0], Priority::Needed, None);
            assert_eq!(first.finish(), THREAD_PRIORITY_ABOVE_NORMAL.0, "{priority:?}");
            let next = rx.recv_timeout(TIMEOUT).unwrap();
            assert_eq!((next.thread, next.slot, next.level), (worker, 1, THREAD_PRIORITY_LOWEST.0), "{priority:?}");
            next.finish();
            s.close();
        }
    }

    #[test]
    fn needed_helper_runs_above_normal() {
        let (s, rx) = gated(2);
        s.queue(&[0], Priority::Needed, None);
        let state = rx.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(state.level, THREAD_PRIORITY_ABOVE_NORMAL.0);
        state.finish();
        s.close();
    }

    #[test]
    fn needed_wait_leaves_unrelated_batch_states_unfinished() {
        let (s, rx) = gated(1);
        s.queue(&[0, 1, 2, 3], Priority::Batch, None);
        let first = rx.recv_timeout(TIMEOUT).unwrap();
        let scheduler = s.clone();
        let waiter = std::thread::spawn(move || scheduler.wait(&[2, 3], None));
        for slot in [2, 3] {
            let state = rx.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(state.slot, slot);
            state.finish();
        }
        assert_eq!(waiter.join().unwrap(), 0);
        assert_eq!(s.unfinished(), 2);
        first.finish();
        rx.recv_timeout(TIMEOUT).unwrap().finish();
        s.close();
        assert_eq!(s.unfinished(), 0);
    }

    #[test]
    fn plain_wait_leaves_the_batch_to_the_worker() {
        let (s, rx) = gated(1);
        s.queue(&[0, 1], Priority::Batch, None);
        let first = rx.recv_timeout(TIMEOUT).unwrap();
        let worker = first.thread;
        let scheduler = s.clone();
        let waiter = std::thread::spawn(move || scheduler.wait_plain(&[0, 1, 2]));
        // Slot 2 starts idle. Once queued we know the waiter has examined the whole batch.
        until(|| lock(&s.state).slots[2] != Slot::Idle);
        assert_eq!(first.finish(), THREAD_PRIORITY_LOWEST.0);
        for slot in [1, 2] {
            let state = rx.recv_timeout(TIMEOUT).unwrap();
            assert_eq!((state.slot, state.thread, state.level), (slot, worker, THREAD_PRIORITY_LOWEST.0));
            state.finish();
        }
        assert_eq!(waiter.join().unwrap(), 0);
        s.close();
    }

    /// A decoder is created while the application waits for the device's states.
    #[test]
    fn plain_wait_follows_the_batch_to_the_background_thread() {
        let (s, rx) = gated(1);
        s.queue(&[0, 1], Priority::Batch, None);
        let first = rx.recv_timeout(TIMEOUT).unwrap();
        let helper = first.thread;
        let scheduler = s.clone();
        let waiter = std::thread::spawn(move || scheduler.wait_plain(&[0, 1, 2]));
        // Slot 2 starts idle. Once queued we know the waiter has examined the whole batch.
        until(|| lock(&s.state).slots[2] != Slot::Idle);
        s.defer_batch();
        first.finish();
        until(|| lock(&s.state).urgent_workers == 0);
        for slot in [1, 2] {
            let state = rx.recv_timeout(TIMEOUT).unwrap();
            assert_eq!((state.slot, state.level), (slot, THREAD_PRIORITY_LOWEST.0));
            assert!(state.thread != helper && state.thread != waiter.thread().id());
            state.finish();
        }
        assert_eq!(waiter.join().unwrap(), 0);
        s.close();
    }

    #[test]
    fn plain_wait_without_workers_compiles_even_idle_states() {
        for (threads, priority) in [(0, Priority::Batch), (3, Priority::Batch), (3, Priority::Background)] {
            let f = fixture(3, threads, None, &[1]);
            spawn_test::FAIL.set(threads != 0);
            f.scheduler.queue(&[0, 1], priority, None);
            assert_eq!(f.scheduler.wait_plain(&[0, 1, 2]), -5);
            spawn_test::FAIL.set(false);
            assert!(f.compiled.iter().all(|n| n.load(Ordering::SeqCst) == 1));
            f.scheduler.close();
        }
    }

    #[test]
    fn deferred_batch_has_one_worker_and_yields_to_background() {
        let (s, rx) = gated(2);
        s.queue(&[0, 1, 2, 3, 4, 5], Priority::Batch, None);
        let a = rx.recv_timeout(TIMEOUT).unwrap();
        let b = rx.recv_timeout(TIMEOUT).unwrap();
        s.defer_batch();
        let first = rx.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(first.slot, 2);
        let worker = first.thread;
        s.queue(&[5], Priority::Background, None);
        a.finish();
        b.finish();
        until(|| lock(&s.state).urgent_workers == 0);
        assert_eq!(s.unfinished(), 4);
        first.finish();
        for slot in [5, 3, 4] {
            let next = rx.recv_timeout(TIMEOUT).unwrap();
            assert_eq!((next.slot, next.thread, next.level), (slot, worker, THREAD_PRIORITY_LOWEST.0));
            next.finish();
        }
        assert_eq!(s.wait_plain(&[0, 1, 2, 3, 4, 5]), 0);
        s.close();
    }

    #[test]
    fn failed_background_spawn_keeps_batch_workers_eligible() {
        let (s, rx) = gated(1);
        s.queue(&[0, 1], Priority::Batch, None);
        let first = rx.recv_timeout(TIMEOUT).unwrap();
        spawn_test::FAIL.set(true);
        s.defer_batch();
        spawn_test::FAIL.set(false);
        assert_eq!(lock(&s.state).slots[1], Slot::Queued(Priority::Batch));
        first.finish();
        rx.recv_timeout(TIMEOUT).unwrap().finish();
        assert_eq!(s.wait_plain(&[0, 1]), 0);
        s.close();
    }

    #[test]
    fn close_raises_running_workers() {
        let (s, rx) = gated(1);
        s.queue(&[0], Priority::Batch, None);
        let first = rx.recv_timeout(TIMEOUT).unwrap();
        let scheduler = s.clone();
        let closer = std::thread::spawn(move || scheduler.close());
        until(|| lock(&s.state).closing);
        assert_eq!(first.finish(), THREAD_PRIORITY_ABOVE_NORMAL.0);
        closer.join().unwrap();
    }

    /// A schedule whose compile of a state takes until the test releases it (`gate`), or fails for the
    /// states of `fail`; `compiled` counts the compiles of each state, `reports` the logged requests.
    struct Fixture {
        scheduler: Arc<Scheduler>,
        compiled: Arc<Vec<AtomicUsize>>,
        reports: Arc<Mutex<Vec<(String, usize, i32)>>>,
    }

    fn fixture(count: usize, threads: usize, gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>, fail: &[usize]) -> Fixture {
        let compiled: Arc<Vec<AtomicUsize>> = Arc::new((0..count).map(|_| AtomicUsize::new(0)).collect());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let fail = fail.to_vec();
        let counts = compiled.clone();
        let compile: Box<Compile> = Box::new(move |slot| {
            if let Some(gate) = &gate {
                let _ = gate.lock().unwrap().recv();
            }
            counts[slot].fetch_add(1, Ordering::SeqCst);
            if fail.contains(&slot) { Err(-5) } else { Ok(()) }
        });
        let logged = reports.clone();
        let report: Box<ReportFn> = Box::new(move |report: &Report| {
            logged.lock().unwrap().push((report.label.clone(), report.slots.len(), report.failed));
        });
        Fixture { scheduler: Scheduler::new(count, threads, compile, report), compiled, reports }
    }

    #[test]
    fn a_batch_is_compiled_on_threads_once_and_logged() {
        let f = fixture(10, 4, None, &[]);
        let all: Vec<usize> = (0..10).collect();
        assert_eq!(f.scheduler.queue(&all, Priority::Batch, Some("batch")).len(), 10);
        assert_eq!(f.scheduler.wait(&all, None), 0);
        assert!(all.iter().all(|&slot| f.scheduler.is_ready(slot)));
        assert!(f.compiled.iter().all(|count| count.load(Ordering::SeqCst) == 1));
        // A second request for ready states compiles nothing and logs nothing.
        assert!(f.scheduler.queue(&all, Priority::Needed, Some("again")).is_empty());
        f.scheduler.close();
        assert_eq!(*f.reports.lock().unwrap(), vec![("batch".to_string(), 10, 0)]);
    }

    #[test]
    fn without_threads_the_waiter_compiles_everything() {
        let f = fixture(6, 0, None, &[]);
        let all: Vec<usize> = (0..6).collect();
        f.scheduler.queue(&all, Priority::Batch, None);
        assert_eq!(lock(&f.scheduler.state).urgent_workers, 0, "no thread for a device without threads");
        assert_eq!(f.scheduler.wait(&all, Some("creation")), 0);
        assert!(f.compiled.iter().all(|count| count.load(Ordering::SeqCst) == 1));
        assert_eq!(f.reports.lock().unwrap().len(), 1);
        f.scheduler.close();
    }

    #[test]
    fn a_failed_state_fails_every_waiter_and_stays_failed() {
        let f = fixture(4, 2, None, &[2]);
        assert_eq!(f.scheduler.wait(&[0, 1, 2], Some("first")), -5);
        assert_eq!(f.scheduler.wait(&[2, 3], None), -5, "a later waiter gets the failure too");
        assert_eq!(f.scheduler.wait(&[0, 3], None), 0);
        assert_eq!(f.compiled[2].load(Ordering::SeqCst), 1, "a failed state is not compiled again");
        f.scheduler.close();
        assert_eq!(f.reports.lock().unwrap()[0], ("first".to_string(), 3, -5));
    }

    /// Two threads wait for a state a worker compiles (two decoders created at once on one device): neither
    /// returns while the compile runs, and the state is compiled once.
    #[test]
    fn two_waiters_wait_for_the_state_a_worker_compiles() {
        let (release, gate) = mpsc::channel::<()>();
        let f = fixture(1, 1, Some(Arc::new(Mutex::new(gate))), &[]);
        f.scheduler.queue(&[0], Priority::Batch, None);
        // The worker has taken the state by now and waits at the gate.
        std::thread::sleep(Duration::from_millis(100));
        let wait = |returned: Arc<AtomicBool>| {
            let scheduler = f.scheduler.clone();
            std::thread::spawn(move || {
                let code = scheduler.wait(&[0], None);
                returned.store(true, Ordering::SeqCst);
                code
            })
        };
        let (first_returned, second_returned) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let first = wait(first_returned.clone());
        let second = wait(second_returned.clone());
        std::thread::sleep(Duration::from_millis(200));
        assert!(!first_returned.load(Ordering::SeqCst), "the first waiter returned while the state was compiled");
        assert!(!second_returned.load(Ordering::SeqCst), "the second waiter returned while the state was compiled");
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(second.join().unwrap(), 0);
        assert_eq!(f.compiled[0].load(Ordering::SeqCst), 1);
        f.scheduler.close();
    }

    /// A waiter does not wait behind the background thread: it compiles the queued states it needs
    /// itself, and the background thread compiles the rest.
    #[test]
    fn a_waiter_takes_its_states_from_the_background_queue() {
        let (release, gate) = mpsc::channel::<()>();
        let f = fixture(3, 1, Some(Arc::new(Mutex::new(gate))), &[]);
        f.scheduler.queue(&[0, 1, 2], Priority::Background, Some("later"));
        std::thread::sleep(Duration::from_millis(100));
        // The background thread is in the compile of state 0; the waiter takes state 2 itself (a helper
        // may take it as well: the device has a thread), and passes the gate once.
        let scheduler = f.scheduler.clone();
        let waiter = std::thread::spawn(move || scheduler.wait(&[2], None));
        for _ in 0..3 {
            release.send(()).unwrap();
        }
        assert_eq!(waiter.join().unwrap(), 0);
        f.scheduler.wait(&[0, 1, 2], None);
        assert!(f.compiled.iter().all(|count| count.load(Ordering::SeqCst) == 1));
        f.scheduler.close();
        assert_eq!(*f.reports.lock().unwrap(), vec![("later".to_string(), 3, 0)]);
    }

    #[test]
    fn the_threads_exit_when_nothing_is_left() {
        let f = fixture(8, 4, None, &[]);
        let all: Vec<usize> = (0..8).collect();
        f.scheduler.queue(&all[..4], Priority::Batch, None);
        f.scheduler.queue(&all[4..], Priority::Background, None);
        f.scheduler.wait(&all, None);
        for _ in 0..100 {
            let state = lock(&f.scheduler.state);
            if state.urgent_workers == 0 && !state.background_worker {
                break;
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = lock(&f.scheduler.state);
        assert_eq!((state.urgent_workers, state.background_worker), (0, false));
        drop(state);
        f.scheduler.close();
    }

    #[test]
    fn a_closed_schedule_compiles_nothing_queued() {
        let (release, gate) = mpsc::channel::<()>();
        let f = fixture(4, 1, Some(Arc::new(Mutex::new(gate))), &[]);
        f.scheduler.queue(&[0, 1, 2, 3], Priority::Batch, None);
        std::thread::sleep(Duration::from_millis(100));
        let scheduler = f.scheduler.clone();
        let closer = std::thread::spawn(move || scheduler.close());
        std::thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
        closer.join().unwrap();
        let compiled: usize = f.compiled.iter().map(|count| count.load(Ordering::SeqCst)).sum();
        assert_eq!(compiled, 1, "only the state that was being compiled is finished");
    }

    #[test]
    fn a_panicking_compile_fails_the_slot_instead_of_hanging() {
        let compile = Box::new(|slot: usize| -> Result<(), i32> {
            if slot == 1 {
                panic!("simulated shader validation failure");
            }
            Ok(())
        });
        let scheduler = Scheduler::new(3, 2, compile, Box::new(|_| {}));
        scheduler.queue(&[0, 1, 2], Priority::Batch, Some("batch"));
        let waiter = {
            let scheduler = scheduler.clone();
            std::thread::spawn(move || scheduler.wait(&[0, 1, 2], None))
        };
        let code = waiter.join().expect("waiter should not panic");
        assert_ne!(code, 0, "panicking compile must report a non-zero failure code");
        scheduler.close();
    }
}
