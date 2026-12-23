//! THROWAWAY: what the threads of the decoder do, by section: wall time and processor time (cycles).
use std::cell::Cell;
use std::fmt::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

pub const NAMES: [&str; 44] = [
    "W wait", "W look", "W lock", "W notify", "W init", "W initcdf", "W parse", "W rowend", "W finish", "W empty",
    "W exit", "W idlelists", "W idle0", "-", "-", "-", "S wait", "S queue", "S finish", "S load", "S bind", "S prep",
    "S front", "S idct", "S pred", "S lf", "S image", "S fused", "S cdeflr", "S borders", "S copy", "S commit",
    "S item", "S unref", "S sef", "-", "C wait", "C fence", "C perf", "C release", "C notify", "C callback", "C item", "-",
];
pub const N: usize = NAMES.len();
static WALL: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static USED: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static COUNT: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static START: OnceLock<(Instant, u64)> = OnceLock::new();

thread_local! {
    static NOW: Cell<(usize, u64, u64)> = const { Cell::new((usize::MAX, 0, 0)) };
}

#[cfg(windows)]
fn cycles() -> u64 {
    use std::ffi::c_void;
    type Query = unsafe extern "system" fn(isize, *mut u64) -> i32;
    unsafe extern "system" {
        fn GetModuleHandleA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }
    static QUERY: OnceLock<Option<Query>> = OnceLock::new();
    let query = QUERY.get_or_init(|| unsafe {
        let module = GetModuleHandleA(b"kernelbase.dll\0".as_ptr());
        let f = GetProcAddress(module, b"QueryThreadCycleTime\0".as_ptr());
        (!f.is_null()).then(|| std::mem::transmute::<*mut c_void, Query>(f))
    });
    let mut c = 0;
    if let Some(query) = query {
        // The pseudo handle of the calling thread.
        unsafe { query(-2, &mut c) };
    }
    c
}

#[cfg(not(windows))]
fn cycles() -> u64 {
    0
}

fn tsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

fn change(to: usize) -> usize {
    NOW.with(|now| {
        let (old, wall, used) = now.get();
        let (w, u) = (tsc(), cycles());
        if old < N {
            WALL[old].fetch_add(w.wrapping_sub(wall), Relaxed);
            USED[old].fetch_add(u.wrapping_sub(used), Relaxed);
        }
        now.set((to, w, u));
        old
    })
}

/// The thread is one that is watched, and begins with this section.
pub fn start(section: usize) {
    START.get_or_init(|| (Instant::now(), tsc()));
    change(section);
}

/// The next section of the thread begins; returns the one that ended.
pub fn enter(section: usize) -> usize {
    if NOW.with(|now| now.get().0) >= N {
        return usize::MAX;
    }
    COUNT[section].fetch_add(1, Relaxed);
    change(section)
}

/// Back in a section that was left with `enter`.
pub fn back(section: usize) {
    if section < N {
        change(section);
    }
}

/// The sums since the last call.
pub fn text() -> Vec<String> {
    let Some(&(start, first)) = START.get() else { return Vec::new() };
    let per_ms = (tsc().wrapping_sub(first)) as f64 / (start.elapsed().as_secs_f64() * 1000.0);
    let mut lines = Vec::new();
    for i in 0..N {
        let (wall, used, count) = (WALL[i].swap(0, Relaxed), USED[i].swap(0, Relaxed), COUNT[i].swap(0, Relaxed));
        if count != 0 || wall != 0 {
            let mut line = String::new();
            let _ = write!(
                line,
                "PROBE {:<12} n {:>8} wall {:>10.2} ms used {:>10.2} ms",
                NAMES[i],
                count,
                wall as f64 / per_ms,
                used as f64 / per_ms
            );
            lines.push(line);
        }
    }
    lines
}
