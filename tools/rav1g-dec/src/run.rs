// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! One task, as the player's `AV1Decoder::DecodeOne` and warp_decoder's `RunTask` do it: the decoder's
//! settings, the output of the decoder, the hash of every output frame, the result line.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use rav1g::StreamInfo;
use rav1g::switches::{self, PerfFrame, Poison};
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;

use crate::args::{self, EXIT_ERROR, EXIT_MISMATCH, EXIT_PASS, Task};
use crate::device::{Device, hex32};
use crate::library::{Choices, Colour, Library, Picture, Sink, Spec, TaskDecoder};
use crate::md5::Md5;
use crate::pool::{ImageMode, OutputPool, Rented, Request};
use crate::say;
use crate::shim;

/// -intrasteptime, -intrastepmin: the lines of a timed frame (docs/test-player.md, "Intra step timing"),
/// the same as the test player writes. A frame line, then one line per step:
///   STEPTIME frame name=<task> no=<frame number> show=<0|1> intra=<0|1> bd=<8|10> tiles=<n> steps=<n>
///     gpu_ms=<first to last timestamp>
///   STEPTIME step no=<frame number> i=<step> us=<GPU time> groups=<n> disp=<1|2> lists=<10 counts>
///     y=<11 counts> c=<11 counts> fdiag=<n>
/// lists: the records of the main shader's lists by block area (64x64 ... 4x4) and of filter intra; y and
/// c: the transform blocks of luma and chroma by kind (DC, V/H, zone 1, zone 2, zone 3, smooth, Paeth,
/// CFL, filter intra, intra block copy, inter-intra; AV1_INTRA_KIND_* of dx/av1_perf.h).
pub fn step_lines(name: &str, frame: &switches::IntraSteps, steps: &[switches::IntraStep]) -> Vec<String> {
    let join = |values: &[i32]| values.iter().map(i32::to_string).collect::<Vec<_>>().join(",");
    let mut lines = Vec::with_capacity(steps.len() + 1);
    lines.push(format!(
        "STEPTIME frame name={} no={} show={} intra={} bd={} tiles={} steps={} gpu_ms={:.3}",
        name,
        frame.frame_number,
        frame.show_frame,
        frame.intra_frame,
        frame.bit_depth,
        frame.tile_count,
        frame.step_count,
        frame.gpu_ms
    ));
    for (i, step) in steps.iter().enumerate() {
        lines.push(format!(
            "STEPTIME step no={} i={} us={:.1} groups={} disp={} lists={} y={} c={} fdiag={}",
            frame.frame_number,
            i,
            step.gpu_ms * 1000.0,
            step.groups,
            step.dispatches,
            join(&step.lists),
            join(&step.blocks[0]),
            join(&step.blocks[1]),
            step.filter_diagonals
        ));
    }
    lines
}

/// What a task collects, from the decoder's threads.
struct State {
    frames: i32,
    /// One per output frame when per-frame hashes are needed.
    md5: Vec<String>,
    stream_check: Option<(Md5, String)>,
    /// The reference, when there is one.
    reference: Vec<String>,
    have_ref: bool,
    matched: i32,
    first_bad: i32,
    mismatch_lines: i32,
    wrong_saved: i32,
    /// Of the first output frame.
    width: u32,
    height: u32,
    bit_depth: u32,
    size_changes: i32,
    /// The colour of the last output frame; `None` in front of the first frame of a decoder.
    colour: Option<Colour>,
    /// The source peak of the display pass of the last output frame, by the same rule.
    display_peak: Option<f32>,
    pool_error: String,
    /// The value of the output fence of the last frame.
    fence_value: u64,
    /// The user data of the frame before (`picture`).
    user_data: u64,
    out_file: Option<BufWriter<File>>,
    io_error: String,
}

pub struct Run {
    task: Task,
    pool: OutputPool,
    state: Mutex<State>,
    // What the watchdog reads without the lock of the state (the task may hold it): kept in step under it.
    frames: AtomicI32,
    matched: AtomicI32,
    first_bad: AtomicI32,
    ref_frames: AtomicI32,
    width: AtomicU32,
    height: AtomicU32,
    bit_depth: AtomicU32,
    /// -gputime: the records of the decoder's completion thread, as the player keeps them.
    perf: shim::Perf,
    perf_start: Mutex<Instant>,
    /// -sharedfence: the output fence of the task's decoder as opened through its shared handle.
    shared_fence: Mutex<Option<ID3D12Fence>>,
    /// -flushrefuse, -refuse: the output refuses every image while this is set, and counts them.
    refuse: AtomicBool,
    refused: AtomicU32,
    /// -flush: the user data of the last temporal unit the decoder got before the last flush. A frame
    /// that comes out behind the flush with this or a smaller one was dropped by it: a fault.
    flush_mark: AtomicU64,
}

impl Run {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The result line of a task that ran too long, from the watchdog.
    pub fn timeout_line(&self, name: &str, timeout_s: i32, elapsed_s: f64) {
        let detail = format!(
            "no result after {} s; frames out so far are counted, {} output images rented",
            timeout_s,
            self.pool.rented()
        );
        result_line(
            name,
            "timeout",
            self.frames.load(Ordering::Relaxed),
            self.matched.load(Ordering::Relaxed),
            self.first_bad.load(Ordering::Relaxed),
            self.ref_frames.load(Ordering::Relaxed),
            elapsed_s * 1000.0,
            0.0,
            self.width.load(Ordering::Relaxed),
            self.height.load(Ordering::Relaxed),
            self.bit_depth.load(Ordering::Relaxed),
            &detail,
        );
    }
}

/// The task that is running, for the watchdog: what it prints must name it.
pub struct Current {
    pub name: String,
    pub run: Arc<Run>,
    pub start: Instant,
    pub timeout_s: i32,
}

pub static CURRENT: Mutex<Option<Current>> = Mutex::new(None);

struct ClearCurrent;

impl Drop for ClearCurrent {
    fn drop(&mut self) {
        *CURRENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

fn ms_since(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

#[allow(clippy::too_many_arguments)]
fn result_line(
    name: &str,
    status: &str,
    frames: i32,
    matched: i32,
    first_bad: i32,
    ref_frames: i32,
    decode_ms: f64,
    create_ms: f64,
    width: u32,
    height: u32,
    bit_depth: u32,
    detail: &str,
) {
    let clean: String = detail.chars().map(|c| if c == '"' || c == '\r' || c == '\n' { '\'' } else { c }).collect();
    say!(
        "RESULT stream={} status={} frames={} matched={} first_bad={} ref_frames={} decode_ms={:.0} create_ms={:.0} \
         size={}x{} bitdepth={} detail=\"{}\"",
        name,
        status,
        frames,
        matched,
        first_bad,
        ref_frames,
        decode_ms,
        create_ms,
        width,
        height,
        bit_depth,
        clean
    );
}

/// The visible samples of a frame, in the order they are hashed: luma rows, then U, then V; one byte a
/// sample for 8-bit, two bytes (low byte first) above that. A monochrome frame is luma only, or, with
/// -aom_md5, luma and two chroma planes of the mid grey value, which is what aomdec writes for --i420 and
/// so what AOM's .md5 files of monochrome streams hash. False for a frame whose image has no mapped
/// buffer.
///
/// A semi-planar frame (-output p010) is hashed as the same samples: the 10 bits of a sample are taken
/// out of the high bits of its 16, and the plane of U and V is taken apart into the rows of U and then
/// those of V. So its md5 is that of the planes, whatever the image was.
fn for_each_row(frame: &Picture<'_>, aom_md5: bool, mut sink: impl FnMut(&[u8])) -> bool {
    let bytes: usize = if frame.bit_depth == 8 { 1 } else { 2 };
    if frame.semi_planar {
        let (Some(luma), Some(chroma)) = (&frame.planes[0], &frame.planes[1]) else {
            return false;
        };
        let mut line = vec![0u8; luma.width as usize * bytes];
        // The samples of a row from `first` on, every `step`th.
        let mut rows = |plane: &rav1g::Plane<'_>, first: usize, step: usize, sink: &mut dyn FnMut(&[u8])| {
            for row in 0..plane.height as usize {
                let data = &plane.data[row * plane.stride..];
                for x in 0..plane.width as usize {
                    let at = (first + x * step) * bytes;
                    if bytes == 1 {
                        line[x] = data[at];
                    } else {
                        let sample = u16::from_le_bytes([data[at], data[at + 1]]) >> 6;
                        line[2 * x..2 * x + 2].copy_from_slice(&sample.to_le_bytes());
                    }
                }
                sink(&line[..plane.width as usize * bytes]);
            }
        };
        rows(luma, 0, 1, &mut sink);
        if !frame.monochrome || aom_md5 {
            // The chroma plane of a monochrome frame has the middle value, which is what aomdec writes.
            rows(chroma, 0, 2, &mut sink);
            rows(chroma, 1, 2, &mut sink);
        }
        return true;
    }
    let mut rows = |plane: &rav1g::Plane<'_>| {
        let row_bytes = plane.width as usize * bytes;
        for row in 0..plane.height as usize {
            sink(&plane.data[row * plane.stride..][..row_bytes]);
        }
    };
    let Some(luma) = &frame.planes[0] else {
        return false;
    };
    rows(luma);
    if !frame.monochrome {
        for plane in &frame.planes[1..3] {
            let Some(plane) = plane else {
                return false;
            };
            rows(plane);
        }
    } else if aom_md5 {
        let width_c = (frame.width as usize).div_ceil(2);
        let height_c = (frame.height as usize).div_ceil(2);
        let value: u32 = 1 << (frame.bit_depth - 1);
        let mut grey = vec![0u8; width_c * bytes];
        for x in 0..width_c {
            if bytes == 1 {
                grey[x] = value as u8;
            } else {
                grey[2 * x] = (value & 0xff) as u8;
                grey[2 * x + 1] = (value >> 8) as u8;
            }
        }
        for _ in 0..2 * height_c {
            sink(&grey);
        }
    }
    true
}

/// What a semi-planar image has besides the samples that are hashed: the low six bits of a 10-bit
/// sample are zero, the column behind an odd width and the row behind an odd height repeat the last
/// ones, and the chroma plane of a monochrome frame has the middle value. `None` when all of it holds.
fn semi_planar_fault(frame: &Picture<'_>) -> Option<String> {
    let (luma, chroma) = (frame.planes[0].as_ref()?, frame.planes[1].as_ref()?);
    let bytes: usize = if frame.bit_depth == 8 { 1 } else { 2 };
    let sample = |plane: &rav1g::Plane<'_>, x: usize, y: usize| {
        let at = y * plane.stride + x * bytes;
        if bytes == 1 { u16::from(plane.data[at]) } else { u16::from_le_bytes([plane.data[at], plane.data[at + 1]]) }
    };
    let (width, height) = (luma.width as usize, luma.height as usize);
    let (full_width, full_height) = (width.next_multiple_of(2), height.next_multiple_of(2));
    for y in 0..full_height {
        for x in 0..full_width {
            let value = sample(luma, x, y);
            if bytes == 2 && value & 63 != 0 {
                return Some(format!("luma sample {x},{y} is {value:#06x}: its low six bits are not zero"));
            }
            let from = sample(luma, x.min(width - 1), y.min(height - 1));
            if value != from {
                return Some(format!(
                    "luma sample {x},{y} behind the frame is {value:#x}, the frame's last is {from:#x}"
                ));
            }
        }
    }
    let neutral = if bytes == 1 { 128 } else { 512 << 6 };
    for y in 0..chroma.height as usize {
        for x in 0..2 * chroma.width as usize {
            let value = sample(chroma, x, y);
            if bytes == 2 && value & 63 != 0 {
                return Some(format!("chroma sample {x},{y} is {value:#06x}: its low six bits are not zero"));
            }
            if frame.monochrome && value != neutral {
                return Some(format!("chroma sample {x},{y} of a monochrome frame is {value:#x}, not {neutral:#x}"));
            }
        }
    }
    None
}

/// Writes a frame as it is hashed. False on a write error.
fn write_frame(frame: &Picture<'_>, aom_md5: bool, file: &mut impl Write) -> bool {
    let mut ok = true;
    let complete = for_each_row(frame, aom_md5, |row| {
        if ok && file.write_all(row).is_err() {
            ok = false;
        }
    });
    ok && complete
}

/// The output of the task's decoders: readback buffers of the pool, and every frame hashed where it
/// arrives, on the decoder's completion thread.
impl Sink for Run {
    fn read_texture(&self, token: usize) -> Option<*const u8> {
        match self.pool.read_texture(token) {
            Ok(mem) => Some(mem),
            Err(why) => {
                let mut state = self.state();
                if state.io_error.is_empty() {
                    state.io_error = why;
                }
                None
            }
        }
    }

    fn rent(&self, request: &Request) -> Option<Rented> {
        if self.refuse.load(Ordering::Acquire) {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        match self.pool.rent(request) {
            Ok(buffer) => Some(buffer),
            Err(why) => {
                let mut state = self.state();
                if state.pool_error.is_empty() {
                    state.pool_error = why;
                }
                None
            }
        }
    }

    fn give_back(&self, token: usize) {
        self.pool.give_back(token);
    }

    /// -gputime: one record per command list of the decoder, from its GPU completion thread.
    fn perf_frame(&self, frame: &PerfFrame) {
        self.perf.add_frame(frame);
    }

    /// A frame whose GPU work is complete.
    fn picture(&self, frame: &Picture<'_>) {
        let run = self;
        let task = &run.task;
        if task.gputime {
            let start = *run.perf_start.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            run.perf.add_output(ms_since(start));
        }
        // What the image and the fence of the frame have to be, besides the samples.
        let mut fault = None;
        if frame.semi_planar != task.output.is_semi_planar() {
            fault = Some("the frame is not in the kind of image the task asked for".to_string());
        } else if frame.semi_planar {
            fault = semi_planar_fault(frame).map(|fault| format!("semi-planar image: {fault}"));
        }
        let mut fence_value = 0;
        if fault.is_none() {
            fault = match &frame.fence {
                None => Some("the frame came without the output fence".to_string()),
                Some((fence, value)) => {
                    fence_value = *value;
                    // SAFETY: a plain call on a live fence.
                    let completed = unsafe { fence.GetCompletedValue() };
                    let mut shared = run.shared_fence.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if task.shared_fence && shared.is_none() {
                        match run.pool.open_shared_fence(fence) {
                            Ok(opened) => {
                                say!("FENCE {}: the output fence was opened through a shared handle", task.name);
                                *shared = Some(opened);
                            }
                            Err(why) => fault = Some(why),
                        }
                    }
                    // SAFETY: as above.
                    let opened = shared.as_ref().map(|fence| unsafe { fence.GetCompletedValue() });
                    if fault.is_some() {
                        fault.take()
                    } else if completed < *value {
                        Some(format!("the output fence is at {completed}, the frame has the value {value}"))
                    } else if opened.is_some_and(|opened| opened < *value) {
                        Some(format!("the opened output fence is at {opened:?}, the frame has the value {value}"))
                    } else {
                        None
                    }
                }
            };
        }
        {
            let mut state = run.state();
            let n = state.frames;
            let mut frame_hash = (state.stream_check.is_none() || !task.save_md5.is_empty()).then(Md5::new);
            let complete = for_each_row(frame, task.aom_md5, |row| {
                if let Some(hash) = &mut frame_hash {
                    hash.update(row);
                }
                if let Some((hash, _)) = &mut state.stream_check {
                    hash.update(row);
                }
            });
            let md5 = frame_hash.map(Md5::finish_hex);
            if fault.is_none() && !complete {
                fault = Some("the frame has no planes to read".to_string());
            }
            if fault.is_none() && fence_value <= state.fence_value {
                fault = Some(format!(
                    "the fence value {fence_value} is not above the {} of the frame before",
                    state.fence_value
                ));
            }
            state.fence_value = fence_value;
            // The user data is the number of the frame's temporal unit: above that of the frame before,
            // as every unit has one frame that is output (the same with -alllayers for the frames of the
            // spatial layers of one unit). A value the frame did not get from its own unit is a fault.
            let user_data_ok = frame.user_data != 0
                && (frame.user_data > state.user_data || (task.all_layers && frame.user_data == state.user_data));
            if fault.is_none() && !user_data_ok {
                fault = Some(format!(
                    "the user data {} is not above the {} of the frame before",
                    frame.user_data, state.user_data
                ));
            }
            state.user_data = frame.user_data;
            let mark = run.flush_mark.load(Ordering::Acquire);
            if fault.is_none() && frame.user_data <= mark {
                fault = Some(format!(
                    "the frame of temporal unit {} came out behind a flush, which dropped the units up to {mark}",
                    frame.user_data
                ));
            }
            if let Some(fault) = fault
                && state.io_error.is_empty()
            {
                state.io_error = format!("frame {n}: {fault}");
            }
            if n == 0 {
                state.width = frame.width;
                state.height = frame.height;
                state.bit_depth = frame.bit_depth;
                run.width.store(frame.width, Ordering::Relaxed);
                run.height.store(frame.height, Ordering::Relaxed);
                run.bit_depth.store(frame.bit_depth, Ordering::Relaxed);
            } else if frame.width != state.width || frame.height != state.height {
                // Counted against the size of the first frame; the md5 of a frame is always over its own size.
                state.size_changes += 1;
            }
            // What the stream says about its colour: once per decoder, which is once per sequence the
            // program made a decoder for, and whenever a frame says something else than the frame before.
            if state.colour != Some(frame.colour) {
                state.colour = Some(frame.colour);
                say!("COLOUR {} frame {}: {}", task.name, n, frame.colour.text());
            }
            // The display pass's source peak (Frame::display_source_peak_nits), when there is a tone map: by
            // the same rule.
            if frame.display_peak > 0.0 && state.display_peak != Some(frame.display_peak) {
                state.display_peak = Some(frame.display_peak);
                say!("DISPLAY {} frame {}: source peak {} nits", task.name, n, frame.display_peak);
            }
            let mut wrong = false;
            if state.have_ref
                && let Some(md5) = &md5
            {
                let expected = state.reference.get(n as usize).cloned();
                if expected.as_deref() == Some(md5.as_str()) {
                    state.matched += 1;
                    run.matched.store(state.matched, Ordering::Relaxed);
                } else {
                    wrong = true;
                    if state.first_bad < 0 {
                        state.first_bad = n;
                        run.first_bad.store(n, Ordering::Relaxed);
                    }
                    if state.mismatch_lines < 16 {
                        say!(
                            "MISMATCH frame {} ({}x{} {}-bit{}): expected {}, got {}",
                            n,
                            frame.width,
                            frame.height,
                            frame.bit_depth,
                            if frame.monochrome { " monochrome" } else { "" },
                            expected.as_deref().unwrap_or("no frame (the reference has ended)"),
                            md5
                        );
                    } else if state.mismatch_lines == 16 {
                        say!("MISMATCH ... further frames are not listed");
                    }
                    state.mismatch_lines += 1;
                }
            }
            if let Some(md5) = md5 {
                state.md5.push(md5);
            }
            state.frames += 1;
            run.frames.store(state.frames, Ordering::Relaxed);
            if state.io_error.is_empty()
                && let Some(file) = state.out_file.as_mut()
                && !write_frame(frame, task.aom_md5, file)
            {
                state.io_error = "write error".to_string();
            }
            if wrong
                && !task.save_wrong_yuv.is_empty()
                && (task.wrong_limit < 0 || state.wrong_saved < task.wrong_limit)
            {
                state.wrong_saved += 1;
                let path = format!("{}/{}_{}.yuv", task.save_wrong_yuv, task.name, n);
                let written = File::create(&path).is_ok_and(|file| {
                    let mut file = BufWriter::new(file);
                    write_frame(frame, task.aom_md5, &mut file) && file.flush().is_ok()
                });
                if !written {
                    say!("cannot write {}", path);
                }
            }
        }
    }
}

/// Reads a reference md5 file: the first 32 characters of every line that starts with 32 hex digits.
fn read_reference(path: &str) -> Option<Vec<String>> {
    let bytes = std::fs::read(path).ok()?;
    let mut out = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        if line.len() < 32 || !line[..32].iter().all(u8::is_ascii_hexdigit) {
            continue;
        }
        out.push(String::from_utf8_lossy(&line[..32]).to_ascii_lowercase());
    }
    Some(out)
}

/// A single MD5, optionally followed by the file name (as in md5sum output).
fn read_stream_reference(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let hash = lines.next()?.split_whitespace().next()?;
    if hash.len() != 32 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) || lines.next().is_some() {
        return None;
    }
    Some(hash.to_ascii_lowercase())
}

/// One line with the memory of the process and of the machine: the tasks of a list run in one process, and
/// a D3D12 device that runs out of memory is removed.
fn memory_line(when: &str) {
    use windows::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let rust_heap_bytes = switches::heap_bytes();
    let mut pmc =
        PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: both structures are valid and carry their size.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut pmc).cast::<PROCESS_MEMORY_COUNTERS>(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
        .as_bool()
            && GlobalMemoryStatusEx(&mut status).is_ok()
    };
    if !ok {
        say!("PROCESS {}: Rust heap {} bytes", when, rust_heap_bytes);
        return;
    }
    let mib = 1024.0 * 1024.0;
    say!(
        "PROCESS {}: private {:.0} MiB (peak page file use {:.0} MiB), working set {:.0} MiB; machine: {:.0} MiB of \
         {:.0} MiB physical memory free, {:.0} MiB of {:.0} MiB commit limit free; Rust heap {} bytes",
        when,
        pmc.PrivateUsage as f64 / mib,
        pmc.PeakPagefileUsage as f64 / mib,
        pmc.WorkingSetSize as f64 / mib,
        status.ullAvailPhys as f64 / mib,
        status.ullTotalPhys as f64 / mib,
        status.ullAvailPageFile as f64 / mib,
        status.ullTotalPageFile as f64 / mib,
        rust_heap_bytes
    );
}

/// -memstate: one line with the memory of the process and the video memory of the adapter, in bytes, for
/// `testing/conformance/memory_check.py`. `at`: "before" a task, "decoded" (the frames of the task are out,
/// its decoder and its output images still exist), "released" (nothing of the task exists any more).
///
/// The released state is read when it has settled: the system takes the memory of released D3D12 buffers
/// back shortly after the release, not in it, so the numbers are read again every 20 ms until the private
/// bytes have not gone down by 64 KiB for 100 ms, for 2 s at most. `settle_ms` says how long that took.
pub fn memory_state(dev: &Device, name: &str, at: &str) {
    use windows::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let read = || {
        let mut pmc =
            PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
        // SAFETY: the structure is valid and carries its size.
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut pmc).cast::<PROCESS_MEMORY_COUNTERS>(),
                size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            )
            .as_bool()
        };
        ok.then_some(pmc)
    };
    let Some(mut pmc) = read() else {
        return;
    };
    let mut settle_ms = 0;
    if at == "released" {
        let mut steady_ms = 0;
        while steady_ms < 100 && settle_ms < 2000 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            settle_ms += 20;
            let Some(next) = read() else {
                break;
            };
            // The commit charge: the private bytes, where the system reports them (wine does not).
            let went_down = next.PagefileUsage + (64 << 10) <= pmc.PagefileUsage;
            steady_ms = if went_down { 0 } else { steady_ms + 20 };
            pmc = next;
        }
    }
    let (local, non_local) = match dev.video_memory_usage() {
        Some((local, non_local)) => (local as i64, non_local as i64),
        None => (-1, -1),
    };
    say!(
        "MEMSTATE stream={} at={} private={} commit={} working_set={} dxgi_local={} dxgi_non_local={} settle_ms={}",
        name,
        at,
        pmc.PrivateUsage,
        pmc.PagefileUsage,
        pmc.WorkingSetSize,
        local,
        non_local,
        settle_ms
    );
}

/// The size the decoder is created for: the stream's largest frame size, rounded up to 128 as the decoder
/// does, and 8-bit buffers for an 8-bit stream; 4096x2176 10-bit with -nofitsize or for a larger stream.
/// A decoder that follows another one of the task (a new sequence that did not fit) is at least as large
/// as that one, so a stream that goes back and forth between two sizes gets one decoder.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct DecoderSize {
    width: u32,
    height: u32,
    bit_depth: u32,
}

impl DecoderSize {
    fn grow_for(&mut self, nofitsize: bool, info: &StreamInfo) {
        let mut width = args::DECODER_WIDTH;
        let mut height = args::DECODER_HEIGHT;
        let mut bit_depth = args::DECODER_BITDEPTH;
        if !nofitsize {
            let fit_width = info.width.wrapping_add(127) & !127;
            let fit_height = info.height.wrapping_add(127) & !127;
            if info.width != 0
                && info.height != 0
                && fit_width <= args::DECODER_WIDTH
                && fit_height <= args::DECODER_HEIGHT
            {
                width = fit_width;
                height = fit_height;
            }
            if info.bit_depth == 8 {
                bit_depth = 8;
            }
        }
        self.width = self.width.max(width);
        self.height = self.height.max(height);
        self.bit_depth = self.bit_depth.max(bit_depth);
    }
}

/// -flush: the flushes due before the decoder gets the temporal unit `unit` (from 0, the first it gets;
/// `past_end`: the stream has ended, and every flush left is due), each behind a drain with -flushdrain
/// and with the images refused from its start to its return with -flushrefuse. `user_data`: that of the
/// last unit the decoder got. A 'FLUSH' line for each. Err: what failed.
fn flushes_due(
    run: &Run,
    decoder: &mut TaskDecoder<Run>,
    next: &mut usize,
    unit: usize,
    past_end: bool,
    user_data: u64,
) -> Result<(), String> {
    let task = &run.task;
    while let Some(&at) = task.flush.get(*next) {
        if !past_end && at as usize != unit {
            break;
        }
        *next += 1;
        let refused_before = run.refused.load(Ordering::Relaxed);
        if task.flush_refuse {
            run.refuse.store(true, Ordering::Release);
        }
        // With -flushdrain: the frames in flight come out first, as an application that drains before
        // it flushes has them; their errors (images refused, frames of before) are part of the seek.
        let mut drain_errors = 0;
        if task.flush_drain {
            while let Err(error) = decoder.drain() {
                drain_errors += 1;
                if drain_errors > 64 {
                    return Err(format!(
                        "the drain before the flush at temporal unit {unit} does not end: {}",
                        error.text
                    ));
                }
            }
        }
        let out_before = run.frames.load(Ordering::Relaxed);
        let start = Instant::now();
        let flushed = decoder.flush();
        let flush_ms = ms_since(start);
        run.refuse.store(false, Ordering::Release);
        // Nothing of before reaches the output any more: a frame of a unit up to this one is a fault.
        run.flush_mark.store(user_data, Ordering::Release);
        flushed.map_err(|error| format!("the flush before temporal unit {unit} failed: {error}"))?;
        let out = run.frames.load(Ordering::Relaxed);
        say!(
            "FLUSH stream={} before temporal unit {}: {} frames out before it ({} of them during the flush), {:.3} ms{}{}",
            task.name,
            unit,
            out,
            out - out_before,
            flush_ms,
            if task.flush_drain { format!(", behind a drain with {drain_errors} errors") } else { String::new() },
            if task.flush_refuse {
                format!(", {} images refused", run.refused.load(Ordering::Relaxed) - refused_before)
            } else {
                String::new()
            }
        );
    }
    Ok(())
}

/// Creates the decoder for `size`; `info` is the sequence it is for. The error says what failed.
fn create_decoder(
    run: &Arc<Run>,
    library: &Library,
    size: DecoderSize,
    info: &StreamInfo,
    create_ms: &mut f64,
) -> Result<TaskDecoder<Run>, String> {
    let task = &run.task;
    let create_start = Instant::now();
    let spec = Spec {
        width: size.width,
        height: size.height,
        bit_depth: size.bit_depth,
        threads: task.threads as u32,
        parse_frames: task.parse_frames as u32,
        slots: task.slots as u32,
        low_memory: task.lowmem_parts as u32,
        // The layers of a stream that has them: one frame per temporal unit unless -alllayers, operating
        // point 0 unless -oppoint.
        operating_point: task.oppoint as u32,
        all_layers: task.all_layers,
        parser_options: task.parser_options,
        // -budget: a budget callback that answers with the number of the flag.
        budget: (task.budget_mib >= 0).then_some((task.budget_mib << 20) as u64),
        headroom: (task.headroom_mib.max(0) << 20) as u64,
        semi_planar: task.output.is_semi_planar(),
        shared_fence: task.shared_fence,
        display: rav1g::Display {
            width: task.displaypass.0.max(0) as u32,
            height: task.displaypass.1.max(0) as u32,
            transform: rav1g::DisplayTransform::from_number(task.displaytransform),
            source_peak_nits: task.displaypeak,
            target_white_nits: task.displaywhite,
            max_cll_nits: task.displaymaxcll,
            mastering_max_nits: task.displaymasteringmax,
            depth: task.displaydepth,
            dither: match task.displaydither {
                1 => rav1g::Dither::Off,
                2 => rav1g::Dither::Ordered,
                _ => rav1g::Dither::Auto,
            },
            ..Default::default()
        },
        stream: Some(*info),
    };
    // The colour description of the sequence header the decoder is created for, and the first frame of
    // the decoder says what it carries.
    say!("COLOUR {} sequence: {}", task.name, Colour::of_sequence(&info.color, library.is_c()).description());
    run.state().colour = None;
    run.state().display_peak = None;
    // A decoder has an output fence of its own, whose values start again.
    run.state().fence_value = 0;
    *run.shared_fence.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    let (device_size, host_size) = library.memory_requirements(&spec);
    say!(
        "TASK {}: stream {}x{} {}-bit, decoder {}x{} {}-bit ({}), slots {}, low memory parts {}, CDEF {}, intra {}{}, \
         loop restoration {}, clears {}, threads {}, output pool {}; device buffers {:.1} MiB, host memory {:.1} MiB",
        task.name,
        info.width,
        info.height,
        info.bit_depth,
        size.width,
        size.height,
        size.bit_depth,
        if task.nofitsize { "-nofitsize" } else { "fit to the stream" },
        task.slots,
        if task.lowmem_parts == crate::args::LOWMEM_DEFAULT {
            String::from("default")
        } else {
            task.lowmem_parts.to_string()
        },
        "cdef_filter_v3",
        "frame-wide wavefront",
        " (optimized main)",
        "loop_restoration / loop_restoration_wiener",
        "none needed",
        task.threads,
        task.queue_size,
        device_size as f64 / (1024.0 * 1024.0),
        host_size as f64 / (1024.0 * 1024.0)
    );
    let mut decoder = library.create(&spec, run)?;
    *create_ms += ms_since(create_start);
    // What the decoder made of the task: the library resolves a 0, and its budget guard may have
    // created the decoder with one frame in parse where more were asked for.
    let (threads, parse_frames, slots, device_bytes) = decoder.configuration();
    say!(
        "CONFIGURATION {}: threads {} (asked {}), frames in parse {} (asked {}), slots {} (asked {}); device \
         buffers {:.1} MiB",
        task.name,
        threads,
        task.threads,
        parse_frames,
        task.parse_frames,
        slots,
        task.slots,
        device_bytes as f64 / (1024.0 * 1024.0)
    );
    if !task.refuse.is_empty() && parse_frames > 1 {
        return Err(format!(
            "-refuse needs a decoder with one frame in parse (-parseframes 1): this one has {parse_frames} and asks for \
             the images on its own thread, not in the decode calls"
        ));
    }
    Ok(decoder)
}

/// One task. Returns the exit code of the task.
pub fn run_task(task: &Task, dev: &Device, library: &Library, memstate: bool) -> i32 {
    say!("BEGIN stream={}", task.name);
    memory_line("before the task");
    let run = Arc::new(Run {
        task: task.clone(),
        pool: OutputPool::new(&dev.device, &dev.queue, task.queue_size, task.output),
        shared_fence: Mutex::new(None),
        state: Mutex::new(State {
            frames: 0,
            md5: Vec::new(),
            stream_check: None,
            reference: Vec::new(),
            have_ref: false,
            matched: 0,
            first_bad: -1,
            mismatch_lines: 0,
            wrong_saved: 0,
            width: 0,
            height: 0,
            bit_depth: 0,
            size_changes: 0,
            colour: None,
            display_peak: None,
            pool_error: String::new(),
            fence_value: 0,
            user_data: 0,
            out_file: None,
            io_error: String::new(),
        }),
        frames: AtomicI32::new(0),
        matched: AtomicI32::new(0),
        first_bad: AtomicI32::new(-1),
        ref_frames: AtomicI32::new(0),
        width: AtomicU32::new(0),
        height: AtomicU32::new(0),
        bit_depth: AtomicU32::new(0),
        perf: shim::Perf::new(),
        perf_start: Mutex::new(Instant::now()),
        refuse: AtomicBool::new(false),
        refused: AtomicU32::new(0),
        flush_mark: AtomicU64::new(0),
    });
    *CURRENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(Current { name: task.name.clone(), run: run.clone(), start: Instant::now(), timeout_s: task.timeout_s });
    let _clear_current = ClearCurrent;

    let mut create_ms = 0.0f64;
    let mut decode_ms = 0.0f64;
    let fail = |detail: &str, bitstream: bool, decode_ms: f64, create_ms: f64| -> i32 {
        // SAFETY: a plain call on the live device, before a decoder exists.
        if bitstream && unsafe { dev.device.GetDeviceRemovedReason() }.is_ok() {
            say!("BITSTREAM_ERROR stream={}", task.name);
        }
        let state = run.state();
        result_line(
            &task.name,
            "error",
            state.frames,
            state.matched,
            state.first_bad,
            if state.have_ref { state.reference.len() as i32 } else { 0 },
            decode_ms,
            create_ms,
            state.width,
            state.height,
            state.bit_depth,
            detail,
        );
        EXIT_ERROR
    };

    if !task.check.is_empty() {
        let Some(reference) = read_reference(&task.check) else {
            return fail(&format!("cannot read the reference {}", task.check), false, decode_ms, create_ms);
        };
        if reference.is_empty() {
            return fail(&format!("no md5 lines in the reference {}", task.check), false, decode_ms, create_ms);
        }
        run.ref_frames.store(reference.len() as i32, Ordering::Relaxed);
        let mut state = run.state();
        state.reference = reference;
        state.have_ref = true;
    }

    if !task.check_stream.is_empty() {
        let Some(reference) = read_stream_reference(&task.check_stream) else {
            return fail(&format!("expected one MD5 line in {}", task.check_stream), false, decode_ms, create_ms);
        };
        run.state().stream_check = Some((Md5::new(), reference));
    }

    let mut reader = match shim::Reader::open(&task.input, task.annexb) {
        Ok(reader) => reader,
        Err(error) => return fail(&error.to_string(), error.is_bitstream(), decode_ms, create_ms),
    };

    // The first key frame is looked for before the decoder exists: its sequence header says how large the
    // frames of the stream are and how many bits a sample has. With -anystart the first sequence header,
    // and the temporal units in front of it are kept for the decoder.
    let mut skipped = 0;
    let mut early: Vec<Vec<u8>> = Vec::new();
    let si = loop {
        match reader.next() {
            Ok(true) => {}
            Ok(false) => return fail("end of the stream before a key frame", true, decode_ms, create_ms),
            Err(error) => return fail(&error.to_string(), error.is_bitstream(), decode_ms, create_ms),
        }
        match library.peek(reader.data()) {
            Some(si) if si.is_key_frame || (task.any_start && si.bit_depth != 0) => break si,
            Some(_) if task.any_start => early.push(reader.data().to_vec()),
            Some(_) => skipped += 1,
            None if task.any_start => early.push(reader.data().to_vec()),
            None => {
                return fail(
                    &format!("no sequence header could be read from temporal unit {skipped}"),
                    true,
                    decode_ms,
                    create_ms,
                );
            }
        }
    };
    let mut size = DecoderSize::default();
    size.grow_for(task.nofitsize, &si);

    if !task.out_yuv.is_empty() {
        match File::create(&task.out_yuv) {
            Ok(file) => run.state().out_file = Some(BufWriter::new(file)),
            Err(_) => return fail(&format!("cannot write {}", task.out_yuv), false, decode_ms, create_ms),
        }
    }

    // -poisonmi, -poisonbuf: the decoder fills these buffers when it creates them, so this switch is set before
    // the decoder exists (also the one a new sequence creates later in the task). With -poisonbuf it also
    // fills the constants of a stage whenever it hands them out (ComputeCommandBuffer::Alloc).
    // The task has no decoder yet and the one of the task before is destroyed: no frame is in flight.
    library.set_poison(task.poison);
    // -memstats: set while no frame is in flight; the decoder writes its lines when it has drained.
    library.set_memory_stats(if task.memstats { 1 + u32::from(task.progress) } else { 0 });
    if task.poison == Poison::ModeInfo {
        say!("POISON {}: the mode info pool (-poisonmi) filled with 0xA5 when the decoder creates it", task.name);
    } else if task.poison != Poison::Off {
        say!(
            "POISON {}: every buffer the CPU writes for the shaders (-poisonbuf) filled with 0xA5 when the decoder \
             creates it, the constants of a stage again before the stage writes them",
            task.name
        );
    }

    // -dumpstages: the writer outlives the decoder's completion thread, which the drain below joins.
    let stage_dumps = shim::Dumps::new();
    crate::library::set_budget_short(-1);
    let mut decoder = match create_decoder(&run, library, size, &si, &mut create_ms) {
        Ok(decoder) => Some(decoder),
        Err(create_error) => return fail(&create_error, false, decode_ms, create_ms),
    };
    // -budgetshort counts the questions behind the creation.
    crate::library::set_budget_short(task.budget_short);

    // Process-wide switches, set while no frame is in flight, as the player does at the start of a task.
    // -gputime, -gputimedetail, -gputimeisolate: the timing run of the player.
    *run.perf_start.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    // No frame is in flight: the decoder has decoded nothing yet. The callbacks are taken out again below,
    // after the drain.
    // SAFETY: the Run lives to the end of this function, and the timing is switched off below, behind
    // the drain.
    unsafe { library.set_perf(task.gputime.then_some(&run), task.gputime_detail as u32) };
    // -intrasteptime, -intrastepmin: the lines of the timed frames, from the completion thread; printed
    // behind the drain.
    let step_frames: Arc<Mutex<(usize, Vec<String>)>> = Arc::new(Mutex::new((0, Vec::new())));
    let step_timing = !task.step_frames.is_empty() || task.step_min >= 0;
    if step_timing {
        let lines = step_frames.clone();
        let name = task.name.clone();
        switches::set_intra_step_timing(
            Some(Arc::new(move |frame, steps| {
                let mut lines = lines.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                lines.0 += 1;
                lines.1.extend(step_lines(&name, frame, steps));
            })),
            task.step_min,
            &task.step_frames,
        );
    } else {
        switches::set_intra_step_timing(None, -1, &[]);
    }
    if task.gputime {
        say!(
            "GPUTIME {}: timing run{}; on WARP the times are those of a CPU rasterizer",
            task.name,
            match task.gputime_detail {
                2 => ", inter breakdown with a UAV barrier and a timestamp behind every dispatch (-gputimeisolate)",
                1 => ", inter breakdown (-gputimedetail)",
                _ => "",
            }
        );
    }
    library.set_choices(&Choices {
        skip_film_grain: task.skip_film_grain,
        display_fixed_peak: task.displayfixedpeak,
        display_bilinear_chroma: task.displaybilinearchroma,
    });
    if task.displaypass.0 > 0 {
        say!(
            "Display pass: {}x{} (Rav1gSettings::display{}), peak {} white {} MaxCLL {} mastering {} depth {} \
             transform {} dither {}; source peak {}, input chroma {}",
            task.displaypass.0,
            task.displaypass.1,
            if library.is_c() { "" } else { ", Rust: Settings::display" },
            task.displaypeak,
            task.displaywhite,
            task.displaymaxcll,
            task.displaymasteringmax,
            task.displaydepth,
            task.displaytransform,
            task.displaydither,
            if task.displayfixedpeak { "configured (-displayfixedpeak)" } else { "from the HDR metadata (default)" },
            if task.displaybilinearchroma { "bilinear (-displaybilinearchroma)" } else { "Catmull-Rom (default)" }
        );
    }
    say!("Front of the frame: two steps (default)");
    if task.output == ImageMode::Texture {
        say!("Direct NV12/P010 output: fused into last postfilter stage (default)");
        say!("Direct NV12/P010 film grain shader: film_grain_filter_sp_tex_v2 (default)");
    }
    say!("Film grain templates: CPU, uploaded with the random offsets");
    say!("8-bit filter intra shader: intra_filter_prefetch (default)");
    say!("Intra wavefront: angle-specific with prefetching and single-edge dependencies");
    say!(
        "PARSER {}: the parse pass of rav1d reads the bitstream, switches {} (-parseopt)",
        task.name,
        task.parser_options.words()
    );
    if task.parser_options.gpu_cdef_lists || task.parser_options.gpu_grid {
        say!("CDEF lists shader: cdef_lists_v2 (default)");
    }
    say!("Inter shaders: inter_main_v2, inter_compound_v2 (default)");
    if !task.dump_frames.is_empty() {
        stage_dumps.start(&task.dumpdir, &task.name);
        // SAFETY: the writer lives to the end of this function, and the dumps are switched off below,
        // behind the drain.
        unsafe { library.set_stage_dump(Some(&stage_dumps), &task.dump_frames) };
    } else {
        // SAFETY: nothing to outlive.
        unsafe { library.set_stage_dump(None, &[]) };
    }

    let mut decode_error = String::new();
    let mut bitstream_error = false;
    // -continue_on_error: the decode calls that failed, and the temporal units decoded behind the first.
    let mut decode_errors = 0;
    let mut units_after_error = 0;
    let mut units = 0;
    let mut limit = task.limit;
    let mut decoders = 1;
    let decode_start = Instant::now();
    // The number of the temporal unit, from 1, as the user data of the decode call: the frames have to
    // bring it back, in order (`picture`).
    let mut unit_number: u64 = 0;
    // -flush: the next flush of the list.
    let mut next_flush = 0;
    // -refuse: the images of these units' decode calls are refused.
    let refuse_unit = |unit: usize| task.refuse.binary_search(&(unit as i32)).is_ok();
    // -anystart: the temporal units in front of the first sequence header; the decoder has nothing to
    // decode them with and skips their frames.
    for unit in &early {
        if let (Some(current), true) = (decoder.as_mut(), decode_error.is_empty())
            && let Err(error) = flushes_due(&run, current, &mut next_flush, units as usize, false, unit_number)
        {
            decode_error = error;
        }
        unit_number += 1;
        units += 1;
        if let (Some(current), true) = (decoder.as_mut(), decode_error.is_empty())
            && let Err(error) = {
                run.refuse.store(refuse_unit(units as usize - 1), Ordering::Release);
                let decoded = current.decode(unit, unit_number);
                run.refuse.store(false, Ordering::Release);
                decoded
            }
        {
            bitstream_error = true;
            decode_error = format!(
                "decode error at temporal unit {} (before the first sequence header): {}",
                unit_number - 1,
                error.detail
            );
        }
    }
    if !decode_error.is_empty() {
        limit = 0;
    }
    while limit != 0 {
        limit = limit.wrapping_sub(1);
        let Some(current) = decoder.as_mut() else {
            break;
        };
        if let Err(error) = flushes_due(&run, current, &mut next_flush, units as usize, false, unit_number) {
            decode_error = error;
            break;
        }
        unit_number += 1;
        let call_start = Instant::now();
        run.refuse.store(refuse_unit(units as usize), Ordering::Release);
        let mut result = current.decode(reader.data(), unit_number);
        run.refuse.store(false, Ordering::Release);
        if task.gputime {
            run.perf.add_decode_call(ms_since(call_start));
        }
        if let Err(error) = &result
            && error.needs_reconfigure
        {
            // A new sequence whose frames are larger, or have more bits, than the decoder was created for
            // (`ErrorCode::NeedsReconfigure`). Nothing of this temporal unit was decoded. The frames of the sequence
            // before are drained, the decoder is replaced by one for the new sequence, sized from this
            // temporal unit as the first one was from the first, and the temporal unit is passed again.
            let why = error.detail.clone();
            let unit = skipped + units;
            let new_si = match library.peek(reader.data()) {
                Some(new_si) if new_si.is_key_frame => new_si,
                _ => {
                    bitstream_error = true;
                    decode_error = format!(
                        "temporal unit {unit} needs another decoder ({why}) and does not start a sequence with a key \
                         frame"
                    );
                    break;
                }
            };
            let old_size = size;
            size.grow_for(task.nofitsize, &new_si);
            if size == old_size {
                bitstream_error = true;
                decode_error = format!(
                    "temporal unit {unit} needs a larger decoder ({why}) than this program creates{}",
                    if task.nofitsize { " with -nofitsize" } else { "" }
                );
                break;
            }
            if let Some(mut old) = decoder.take() {
                // With more than one frame in parse, frames of the sequence before may still fail.
                while let Err(error) = old.drain() {
                    if !task.continue_on_error {
                        bitstream_error = error.bitstream;
                        decode_error = format!(
                            "decoding failed in a frame before temporal unit {}: {}",
                            skipped + units,
                            error.text
                        );
                        break;
                    }
                    decode_errors += 1;
                    say!(
                        "CONTINUE {}: decode error {} in a frame before temporal unit {}: {}; the task goes on \
                         with a new decoder",
                        task.name,
                        decode_errors,
                        skipped + units,
                        error.text
                    );
                }
                if !decode_error.is_empty() {
                    break;
                }
            }
            // -dumpstages: the drain has handed over the dumps of the sequence before; the frame numbers of
            // the new decoder start at 0 again, and its dumps go to files of their own.
            stage_dumps.next_sequence();
            let replacement = match create_decoder(&run, library, size, &new_si, &mut create_ms) {
                Ok(replacement) => decoder.insert(replacement),
                Err(create_error) => {
                    // Nothing to drain or destroy below.
                    decode_error = format!(
                        "temporal unit {unit}, new decoder for the sequence of {}x{}: {create_error}",
                        new_si.width, new_si.height
                    );
                    break;
                }
            };
            decoders += 1;
            say!(
                "RECONFIGURE {}: temporal unit {} starts a sequence of {}x{} {}-bit frames ({}); new decoder {}x{} \
                 {}-bit",
                task.name,
                unit,
                new_si.width,
                new_si.height,
                new_si.bit_depth,
                why,
                size.width,
                size.height,
                size.bit_depth
            );
            result = replacement.decode(reader.data(), unit_number);
        }
        match result {
            Err(error) if task.continue_on_error => {
                // What an application does with a damaged temporal unit: it gives the decoder the next
                // one. The decoder has taken back what the failed frame held (its pipeline slot, its
                // output image); the frames that depend on it fail as well, up to the next key frame.
                decode_errors += 1;
                say!(
                    "CONTINUE {}: decode error {} at temporal unit {}: {}; the task goes on in the same decoder",
                    task.name,
                    decode_errors,
                    skipped + units,
                    error.text
                );
            }
            Err(error) => {
                bitstream_error = error.bitstream;
                decode_error = format!("decoding failed on temporal unit {}: {}", skipped + units, error.text);
                break;
            }
            Ok(()) if decode_errors != 0 => units_after_error += 1,
            Ok(()) => {}
        }
        units += 1;
        if limit == 0 {
            break;
        }
        match reader.next() {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                bitstream_error = error.is_bitstream();
                decode_error = format!("reading temporal unit {}: {error}", skipped + units);
                break;
            }
        }
    }
    // -flush: the flushes behind the last unit.
    if let (Some(current), true) = (decoder.as_mut(), decode_error.is_empty())
        && let Err(error) = flushes_due(&run, current, &mut next_flush, units as usize, true, unit_number)
    {
        decode_error = error;
    }
    // Drain: joins the decoder's GPU completion thread, so every frame that was submitted has been handed
    // over.
    if let Some(decoder) = decoder.as_mut() {
        // With more than one frame in parse, a frame that was still in parse when its decode call
        // returned may have failed: the drain says so, one error a call.
        while let Err(error) = decoder.drain() {
            decode_errors += 1;
            if task.continue_on_error {
                say!(
                    "CONTINUE {}: decode error {} in a frame that was in parse at the end of the stream: {}",
                    task.name,
                    decode_errors,
                    error.text
                );
            } else if decode_error.is_empty() || (bitstream_error && !error.bitstream) {
                bitstream_error = error.bitstream;
                decode_error = format!("decoding failed in a frame that was in parse at the end: {}", error.text);
            }
        }
    }
    decode_ms = ms_since(decode_start);
    drop(reader);
    if memstate {
        memory_state(dev, &task.name, "decoded");
    }
    drop(decoder);
    // -gputime: the completion thread is joined, so the records are complete. The summary of the player,
    // and with -progress its per-frame lines. No decoder exists, so no frame is in flight.
    // SAFETY: nothing to outlive.
    unsafe {
        library.set_stage_dump(None, &[]);
        library.set_perf::<Run>(None, 0);
    }
    if step_timing {
        switches::set_intra_step_timing(None, -1, &[]);
        let (frames, lines) = std::mem::take(&mut *step_frames.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        let steps = lines.len() - frames;
        for line in lines {
            say!("{}", line);
        }
        say!(
            "STEPTIME {}: {} frames timed, {} steps (frames {}, more than {} steps)",
            task.name,
            frames,
            steps,
            if task.intrasteptime.is_empty() { "-" } else { &task.intrasteptime },
            task.step_min
        );
    }
    if task.gputime {
        for line in run.perf.lines(task.progress) {
            say!("GPUTIME {}", line);
        }
    }
    let mut dump_error = String::new();
    if !task.dump_frames.is_empty() {
        for line in stage_dumps.take_lines() {
            say!("{}", line);
        }
        say!(
            "DUMPSTAGES {}: {} dumps, {:.1} MiB, of frames {} in {}",
            task.name,
            stage_dumps.count(),
            stage_dumps.bytes() as f64 / (1024.0 * 1024.0),
            task.dumpstages,
            task.dumpdir
        );
        dump_error = stage_dumps.error();
    }

    // SAFETY: a plain call on a valid device.
    let removed = unsafe { dev.device.GetDeviceRemovedReason() };
    memory_line("after the task");
    let mut state = run.state();
    if let Some(mut file) = state.out_file.take()
        && file.flush().is_err()
    {
        state.io_error = "write error".to_string();
    }
    let frames = state.frames;
    if !task.save_md5.is_empty() {
        // The player's format: "<md5>   <n>" and a line end of CR LF.
        let mut text = String::with_capacity(state.md5.len() * 44);
        for (i, md5) in state.md5.iter().enumerate() {
            text.push_str(&format!("{md5}   {i}\r\n"));
        }
        if std::fs::write(&task.save_md5, text).is_err() && state.io_error.is_empty() {
            state.io_error = format!("cannot write {}", task.save_md5);
        }
    }
    if !dump_error.is_empty() && state.io_error.is_empty() {
        state.io_error = dump_error;
    }
    // -flush, -refuse: every image the decoder took came back (a frame, or unused), also those of the
    // frames a flush dropped on the GPU.
    let rented = run.pool.rented();
    if (!task.flush.is_empty() || !task.refuse.is_empty()) && rented != 0 && state.io_error.is_empty() {
        state.io_error = format!("{rented} output images did not come back from the decoder");
    }
    if !state.pool_error.is_empty() && !decode_error.is_empty() {
        decode_error = format!("{decode_error} ({})", state.pool_error);
    }
    if let Err(error) = &removed {
        if !decode_error.is_empty() {
            decode_error.push_str("; ");
        }
        decode_error.push_str(&format!("the D3D12 device was removed, reason {}", hex32(error.code())));
    }
    let ref_frames = if state.have_ref { state.reference.len() as i32 } else { 0 };
    let mut sizes = format!(
        "{} temporal units in, {} frames out{}{}",
        units,
        frames,
        if state.size_changes != 0 { ", frame size changes within the stream" } else { "" },
        if decoders > 1 { ", a new decoder for a larger sequence" } else { "" }
    );
    if task.continue_on_error {
        say!(
            "CONTINUE {}: {} decode errors, {} temporal units decoded behind the first, {} frames out",
            task.name,
            decode_errors,
            units_after_error,
            frames
        );
        if decode_errors != 0 {
            sizes.push_str(&format!(
                "; {decode_errors} decode errors, {units_after_error} temporal units decoded behind the first \
                 (-continue_on_error)"
            ));
        }
    }
    let (width, height, bit_depth) = (state.width, state.height, state.bit_depth);
    if !decode_error.is_empty() {
        if bitstream_error && removed.is_ok() && state.pool_error.is_empty() && state.io_error.is_empty() {
            say!("BITSTREAM_ERROR stream={}", task.name);
        }
        result_line(
            &task.name,
            "error",
            frames,
            state.matched,
            state.first_bad,
            ref_frames,
            decode_ms,
            create_ms,
            width,
            height,
            bit_depth,
            &format!("{decode_error}; {sizes}"),
        );
        return EXIT_ERROR;
    }
    if !state.io_error.is_empty() {
        result_line(
            &task.name,
            "error",
            frames,
            state.matched,
            state.first_bad,
            ref_frames,
            decode_ms,
            create_ms,
            width,
            height,
            bit_depth,
            &state.io_error,
        );
        return EXIT_ERROR;
    }
    if let Some((hash, reference)) = state.stream_check.take() {
        let actual = hash.finish_hex();
        say!("STREAM_MD5 stream={} expected={reference} actual={actual}", task.name);
        let pass = actual == reference;
        result_line(
            &task.name,
            if pass { "pass" } else { "mismatch" },
            frames,
            0,
            -1,
            0,
            decode_ms,
            create_ms,
            width,
            height,
            bit_depth,
            &sizes,
        );
        return if pass { EXIT_PASS } else { EXIT_MISMATCH };
    }
    if !state.have_ref {
        result_line(&task.name, "nocheck", frames, 0, -1, 0, decode_ms, create_ms, width, height, bit_depth, &sizes);
        return EXIT_PASS;
    }
    // The frame count is part of the comparison. A task with -limit decodes a part of the stream, so its
    // reference may go on; a stream that is decoded whole must give exactly the frames of the reference.
    let mut detail = sizes;
    let mut count_ok = frames <= ref_frames && frames > 0;
    if task.limit < 0 && frames != ref_frames {
        count_ok = false;
    }
    if !count_ok {
        detail.push_str(&format!("; the reference has {ref_frames} frames"));
        if state.first_bad < 0 {
            state.first_bad = frames.min(ref_frames);
        }
    }
    let pass = count_ok && state.matched == frames;
    result_line(
        &task.name,
        if pass { "pass" } else { "mismatch" },
        frames,
        state.matched,
        state.first_bad,
        ref_frames,
        decode_ms,
        create_ms,
        width,
        height,
        bit_depth,
        &detail,
    );
    if pass { EXIT_PASS } else { EXIT_MISMATCH }
}
