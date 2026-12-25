// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! IVF AV1 decoder and profiler on the `wgpu` backend.
//!
//! Default mode prints per-frame YUV MD5s (`wgpu_decode <file.ivf>`).
//! Pass `--bench` to skip MD5s and print per-stage CPU and GPU timing breakdowns.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rav1g::switches::{self, PerfFrame};
use rav1g::sys;
use rav1g::{Decoder, Device, DeviceSettings, Frame, ImageRequest, Output, OutputImage, Prepare, Settings};

struct Md5 {
    state: [u32; 4],
    count: u64,
    buf: [u8; 64],
}

impl Md5 {
    fn new() -> Self {
        Self { state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476], count: 0, buf: [0; 64] }
    }

    fn transform(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
            5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
            4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
            0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
            0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
            0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
            0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
            0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
            0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
        ];
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes(block[i * 4..(i + 1) * 4].try_into().unwrap());
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]).rotate_left(S[i]));
            a = temp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }

    fn update(&mut self, data: &[u8]) {
        let mut idx = (self.count % 64) as usize;
        self.count += data.len() as u64;
        let mut pos = 0;
        if idx > 0 && idx + data.len() >= 64 {
            let take = 64 - idx;
            self.buf[idx..64].copy_from_slice(&data[..take]);
            let block = self.buf;
            self.transform(&block);
            pos = take;
            idx = 0;
        }
        while pos + 64 <= data.len() {
            let block: [u8; 64] = data[pos..pos + 64].try_into().unwrap();
            self.transform(&block);
            pos += 64;
        }
        let rem = data.len() - pos;
        if rem > 0 {
            self.buf[idx..idx + rem].copy_from_slice(&data[pos..]);
        }
    }

    fn finish(mut self) -> [u8; 16] {
        let bits = self.count * 8;
        let pad = if (self.count % 64) < 56 { 56 - (self.count % 64) } else { 120 - (self.count % 64) } as usize;
        let mut padding = [0u8; 64];
        padding[0] = 0x80;
        self.update(&padding[..pad]);
        self.update(&bits.to_le_bytes());
        let mut out = [0u8; 16];
        for (i, w) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

struct PooledOutput {
    device: Device,
    bench: bool,
    gpu_only: bool,
    frame_index: Mutex<usize>,
    pool: Mutex<Vec<(usize, OutputImage)>>,
}

impl Output for PooledOutput {
    fn image(&self, request: &ImageRequest) -> Option<OutputImage> {
        {
            let mut pool = self.pool.lock().unwrap();
            if let Some(pos) = pool.iter().position(|(sz, _)| *sz == request.buffer_size) {
                return Some(pool.swap_remove(pos).1);
            }
        }
        if self.gpu_only {
            OutputImage::gpu_buffer(&self.device, request.buffer_size, request.buffer_size).ok()
        } else {
            OutputImage::cpu_buffer(&self.device, request.buffer_size, request.buffer_size).ok()
        }
    }

    fn unused(&self, image: OutputImage) {
        let sz = image.token;
        self.pool.lock().unwrap().push((sz, image));
    }

    fn frame(&self, frame: Frame) {
        let mut idx = self.frame_index.lock().unwrap();
        let current = *idx;
        *idx += 1;
        drop(idx);

        if !self.bench && !self.gpu_only {
            let mut md5 = Md5::new();
            let bps = if frame.bit_depth > 8 { 2 } else { 1 };
            let planes = if frame.monochrome { 1 } else { 3 };
            for p in 0..planes {
                if let Some(plane) = frame.plane(p) {
                    let row_bytes = plane.width as usize * bps;
                    for row in 0..plane.height as usize {
                        let start = row * plane.stride;
                        md5.update(&plane.data[start..start + row_bytes]);
                    }
                }
            }
            let digest = md5.finish();
            let mut hex = String::with_capacity(32);
            for b in digest {
                use std::fmt::Write;
                let _ = write!(hex, "{b:02x}");
            }
            println!("{current} {}x{} {}bit md5={hex}", frame.width, frame.height, frame.bit_depth);
        }

        let sz = frame.image.token;
        self.pool.lock().unwrap().push((sz, frame.image));
    }
}

struct PerfTotals {
    frames: usize,
    gpu_valid_frames: usize,
    cpu_ms: [f64; sys::AV1_PERF_CPU_COUNT as usize],
    gpu_stage_ms: [f64; sys::AV1_PERF_GPU_STAGE_COUNT as usize],
    gpu_stage_hits: [u64; sys::AV1_PERF_GPU_STAGE_COUNT as usize],
    gpu_sum_ms: f64,
    gpu_span_ms: f64,
    gpu_gap_ms: f64,
    gpu_gap_count: usize,
    inter_frames: usize,
    inter_ms: [f64; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
    inter_dispatches: [u64; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
    inter_groups: [u64; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
    inter_pixels: [u64; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
}

impl Default for PerfTotals {
    fn default() -> Self {
        Self {
            frames: 0,
            gpu_valid_frames: 0,
            cpu_ms: [0.0; sys::AV1_PERF_CPU_COUNT as usize],
            gpu_stage_ms: [0.0; sys::AV1_PERF_GPU_STAGE_COUNT as usize],
            gpu_stage_hits: [0; sys::AV1_PERF_GPU_STAGE_COUNT as usize],
            gpu_sum_ms: 0.0,
            gpu_span_ms: 0.0,
            gpu_gap_ms: 0.0,
            gpu_gap_count: 0,
            inter_frames: 0,
            inter_ms: [0.0; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
            inter_dispatches: [0; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
            inter_groups: [0; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
            inter_pixels: [0; sys::AV1_PERF_INTER_SECTION_COUNT as usize],
        }
    }
}

impl PerfTotals {
    fn add(&mut self, f: &PerfFrame) {
        self.frames += 1;
        for (dst, &src) in self.cpu_ms.iter_mut().zip(f.cpu_ms.iter()) {
            *dst += src;
        }
        if f.gpu_valid != 0 {
            self.gpu_valid_frames += 1;
            for i in 0..self.gpu_stage_ms.len() {
                self.gpu_stage_ms[i] += f.gpu_stage_ms[i];
                self.gpu_stage_hits[i] += f.gpu_stage_hits[i] as u64;
            }
            self.gpu_sum_ms += f.gpu_sum_ms;
            self.gpu_span_ms += f.gpu_span_ms;
            if f.gpu_gap_ms >= 0.0 {
                self.gpu_gap_ms += f.gpu_gap_ms;
                self.gpu_gap_count += 1;
            }
        }
        if !f.inter.is_null() {
            // SAFETY: `f.inter` is valid for the duration of the perf callback.
            let d = unsafe { &*f.inter };
            if d.has_inter != 0 {
                self.inter_frames += 1;
                for i in 0..self.inter_ms.len() {
                    let s = &d.sections[i];
                    self.inter_ms[i] += s.ms;
                    self.inter_dispatches[i] += s.dispatches as u64;
                    self.inter_groups[i] += s.groups as u64;
                    self.inter_pixels[i] += s.pixels as u64;
                }
            }
        }
    }
}

fn read_ivf(bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
    if bytes.len() < 32 || &bytes[0..4] != b"DKIF" {
        return Err("not an IVF file".into());
    }
    let header_len = u16::from_le_bytes(bytes[6..8].try_into().unwrap()) as usize;
    let mut pos = header_len;
    let mut frames = Vec::new();
    while pos + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 12;
        if pos + size > bytes.len() {
            return Err("truncated IVF frame".into());
        }
        frames.push(&bytes[pos..pos + size]);
        pos += size;
    }
    Ok(frames)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<String> = None;
    let mut bench = false;
    let mut inter_detail = false;
    let mut gpu_only = false;
    let mut lazy_pipelines = false;
    let mut no_timestamps = false;
    let mut pipeline_cache: Option<std::path::PathBuf> = None;
    let mut threads: u32 = 1;
    let mut frames_in_parse: u32 = 1;
    let mut pipeline_threads: u32 = 4;
    let mut max_frames: Option<usize> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bench" => bench = true,
            "--inter-detail" => {
                bench = true;
                inter_detail = true;
            }
            "--gpu-only" => gpu_only = true,
            "--lazy-pipelines" => lazy_pipelines = true,
            "--no-timestamps" => no_timestamps = true,
            "--pipeline-cache" => {
                pipeline_cache = Some(std::path::PathBuf::from(
                    args.next().ok_or("--pipeline-cache requires a path")?,
                ));
            }
            "--threads" => threads = args.next().ok_or("--threads requires a value")?.parse()?,
            "--frames-in-parse" => frames_in_parse = args.next().ok_or("--frames-in-parse requires a value")?.parse()?,
            "--pipeline-threads" => {
                pipeline_threads = args.next().ok_or("--pipeline-threads requires a value")?.parse()?
            }
            "--max-frames" => max_frames = Some(args.next().ok_or("--max-frames requires a value")?.parse()?),
            "-h" | "--help" => {
                eprintln!(
                    "usage: wgpu_decode [options] <file.ivf>\n\
                     options:\n\
                       --bench               skip MD5s and print CPU/GPU timing breakdown\n\
                       --gpu-only            keep output in GPU buffer (no CPU readback)\n\
                       --lazy-pipelines      compile pipelines on first dispatch instead of upfront\n\
                       --pipeline-cache PATH load/save wgpu PipelineCache blob at PATH\n\
                       --threads N           parse tile threads (default 1)\n\
                       --frames-in-parse N   frames in parse (default 1)\n\
                       --pipeline-threads N  upfront pipeline compile threads (default 4)\n\
                       --max-frames N        stop after N IVF temporal units"
                );
                return Ok(());
            }
            other if !other.starts_with('-') && path.is_none() => path = Some(other.to_string()),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    let path = path.ok_or("usage: wgpu_decode [options] <file.ivf>")?;
    let data = fs::read(&path)?;
    let mut units = read_ivf(&data)?;
    if units.is_empty() {
        return Err("no frames in IVF".into());
    }
    if let Some(limit) = max_frames {
        units.truncate(limit);
    }

    let totals = Arc::new(Mutex::new(PerfTotals::default()));
    if bench {
        let totals_cb = Arc::clone(&totals);
        switches::set_perf_callback(Some(Arc::new(move |frame: &PerfFrame| {
            totals_cb.lock().unwrap().add(frame);
        })));
        if inter_detail {
            switches::set_perf_detail(1);
        }
    }

    rav1g::wgpu_set_lazy_pipelines(lazy_pipelines);
    if no_timestamps {
        rav1g::wgpu_set_timestamps(false);
    }
    if let Some(cache_path) = &pipeline_cache {
        rav1g::wgpu_set_pipeline_cache_path(Some(cache_path.clone()));
    }

    let info = rav1g::peek_stream_info(units[0])?;
    let t_init = Instant::now();
    let prepare = if info.bit_depth == 8 {
        Prepare::ONLY | Prepare::BIT_DEPTH_8
    } else {
        Prepare::ONLY | Prepare::BIT_DEPTH_10
    };
    let device = Device::new_with(&DeviceSettings { pipeline_threads, prepare })?;
    let dev_init_ms = t_init.elapsed().as_secs_f64() * 1000.0;
    let init_pipelines = rav1g::wgpu_stats_snapshot().pipelines_created;

    let settings = Settings {
        width: info.width,
        height: info.height,
        bit_depth: if info.bit_depth == 8 { 8 } else { 10 },
        threads,
        frames_in_parse,
        ..Settings::default()
    };
    let output = Arc::new(PooledOutput {
        device: device.clone(),
        bench,
        gpu_only,
        frame_index: Mutex::new(0),
        pool: Mutex::new(Vec::new()),
    });
    let t_dec_init = Instant::now();
    let mut decoder = Decoder::new(&device, &settings, output.clone())?;
    let dec_init_ms = t_dec_init.elapsed().as_secs_f64() * 1000.0;
    let dec_pipelines = rav1g::wgpu_stats_snapshot().pipelines_created;

    rav1g::wgpu_stats_reset();
    let t_decode = Instant::now();
    for (i, unit) in units.iter().enumerate() {
        decoder.decode(unit, i as u64)?;
    }
    decoder.drain()?;
    let decode_s = t_decode.elapsed().as_secs_f64();

    let saved_cache_bytes = pipeline_cache
        .as_deref()
        .and_then(|p| rav1g::wgpu_save_pipeline_cache(&device, p).ok());

    let stats = rav1g::wgpu_stats_snapshot();
    if bench {
        if inter_detail {
            switches::set_perf_detail(0);
        }
        switches::set_perf_callback(None);
        let out_frames = *output.frame_index.lock().unwrap();
        let perf = totals.lock().unwrap();
        let n = perf.frames.max(1) as f64;
        let fps = if decode_s > 0.0 { out_frames as f64 / decode_s } else { 0.0 };

        println!("adapter: {}", rav1g::wgpu_adapter_summary());
        println!(
            "config: {}x{} {}bit threads={} fip={} gpu_only={} lazy={} pthreads={}",
            info.width,
            info.height,
            settings.bit_depth,
            threads,
            frames_in_parse,
            gpu_only,
            lazy_pipelines,
            pipeline_threads,
        );
        let cache_note = match saved_cache_bytes {
            Some(sz) if sz > 0 => format!(", cache_saved={:.1} KiB", sz as f64 / 1024.0),
            _ => String::new(),
        };
        println!(
            "init: device={:.1} ms decoder={:.1} ms total={:.1} ms (pipelines dev={} dec={} end={}, lazy_compile={:.1} ms{cache_note})",
            dev_init_ms,
            dec_init_ms,
            dev_init_ms + dec_init_ms,
            init_pipelines,
            dec_pipelines,
            stats.pipelines_created,
            stats.pipeline_compile_ns as f64 / 1e6,
        );
        println!(
            "decode: {} output frames ({} submissions) in {:.3} s => {:.2} fps ({:.2} ms/frame)",
            out_frames,
            perf.frames,
            decode_s,
            fps,
            if out_frames > 0 { decode_s * 1000.0 / out_frames as f64 } else { 0.0 },
        );

        let upload_ms = stats.upload_ns as f64 / 1e6 / n;
        let encode_ms = stats.encode_ns.saturating_sub(stats.pipeline_compile_ns) as f64 / 1e6 / n;
        let enc_inline_ms = stats.encode_inline_ns as f64 / 1e6 / n;
        let enc_prep_ms = stats.encode_prep_ns as f64 / 1e6 / n;
        let enc_pass_ms = stats.encode_pass_ns.saturating_sub(stats.pipeline_compile_ns) as f64 / 1e6 / n;
        let enc_finish_ms = stats.encode_finish_ns as f64 / 1e6 / n;
        let enc_submit_ms = stats.encode_submit_ns as f64 / 1e6 / n;
        let poll_ms = stats.poll_ns as f64 / 1e6 / n;
        let readback_ms = stats.readback_ns as f64 / 1e6 / n;
        let upload_mb = stats.upload_bytes as f64 / (1024.0 * 1024.0) / n;
        let readback_mb = stats.readback_bytes as f64 / (1024.0 * 1024.0) / n;
        println!(
            "wgpu/sub: upload={:.2} ms ({:.2} MiB, {:.1} calls) encode={:.2} ms [inline={:.2} prep={:.2} pass={:.2} finish={:.2} submit={:.2}] (bg_new={}) poll={:.2} ms \
             readback={:.2} ms ({:.2} MiB) passes={:.1} dispatches={:.1}",
            upload_ms,
            upload_mb,
            stats.upload_calls as f64 / n,
            encode_ms,
            enc_inline_ms,
            enc_prep_ms,
            enc_pass_ms,
            enc_finish_ms,
            enc_submit_ms,
            stats.bind_groups_created,
            poll_ms,
            readback_ms,
            readback_mb,
            stats.passes as f64 / n,
            stats.dispatches as f64 / n,
        );

        let cpu = |id: i32| perf.cpu_ms[id as usize] / n;
        println!(
            "cpu/sub (ms): entropy_wall={:.2} entropy_sum={:.2} setup={:.2} record={:.2} submit={:.2} \
             frame={:.2} fence_wait={:.2} gpu_lat={:.2} wait_slot={:.2} wait_fb={:.2} notify={:.2}",
            cpu(sys::AV1_PERF_CPU_ENTROPY_WALL),
            cpu(sys::AV1_PERF_CPU_ENTROPY_SUM),
            cpu(sys::AV1_PERF_CPU_SETUP),
            cpu(sys::AV1_PERF_CPU_RECORD),
            cpu(sys::AV1_PERF_CPU_SUBMIT),
            cpu(sys::AV1_PERF_CPU_FRAME),
            cpu(sys::AV1_PERF_CPU_FENCE_WAIT),
            cpu(sys::AV1_PERF_CPU_GPU_LATENCY),
            cpu(sys::AV1_PERF_CPU_WAIT_SLOT),
            cpu(sys::AV1_PERF_CPU_WAIT_FB),
            cpu(sys::AV1_PERF_CPU_NOTIFY),
        );

        if perf.gpu_valid_frames > 0 {
            let gn = perf.gpu_valid_frames as f64;
            let stages: [(&str, i32); 14] = [
                ("gen_blocks", sys::AV1_PERF_GPU_GEN_BLOCKS),
                ("idct", sys::AV1_PERF_GPU_IDCT),
                ("inter", sys::AV1_PERF_GPU_INTER),
                ("recon", sys::AV1_PERF_GPU_RECON),
                ("intra", sys::AV1_PERF_GPU_INTRA),
                ("lf_vert", sys::AV1_PERF_GPU_LF_VERT),
                ("lf_horz", sys::AV1_PERF_GPU_LF_HORZ),
                ("cdef", sys::AV1_PERF_GPU_CDEF),
                ("superres", sys::AV1_PERF_GPU_SUPERRES),
                ("lr", sys::AV1_PERF_GPU_LOOP_REST),
                ("borders", sys::AV1_PERF_GPU_EXT_BORDERS),
                ("grain", sys::AV1_PERF_GPU_FILM_GRAIN),
                ("copy_plane", sys::AV1_PERF_GPU_COPY_PLANE),
                ("out_copy", sys::AV1_PERF_GPU_OUTPUT_COPY),
            ];
            let mut parts = Vec::new();
            for (name, id) in stages {
                let ms = perf.gpu_stage_ms[id as usize] / gn;
                if ms >= 0.005 || perf.gpu_stage_hits[id as usize] > 0 {
                    parts.push(format!("{name}={ms:.2}"));
                }
            }
            let gap = if perf.gpu_gap_count > 0 {
                perf.gpu_gap_ms / perf.gpu_gap_count as f64
            } else {
                0.0
            };
            println!(
                "gpu/sub (ms, {}/{} valid): sum={:.2} span={:.2} gap={:.2} | {}",
                perf.gpu_valid_frames,
                perf.frames,
                perf.gpu_sum_ms / gn,
                perf.gpu_span_ms / gn,
                gap,
                parts.join(" "),
            );
            if perf.inter_frames > 0 {
                let in_n = perf.inter_frames as f64;
                let sections: [(&str, i32); 14] = [
                    ("warp", sys::AV1_PERF_INTER_WARP),
                    ("single", sys::AV1_PERF_INTER_SINGLE),
                    ("comp_avg", sys::AV1_PERF_INTER_COMP_AVG),
                    ("comp_diff_y", sys::AV1_PERF_INTER_COMP_DIFF_Y),
                    ("comp_masked", sys::AV1_PERF_INTER_COMP_MASKED),
                    ("comp_warp", sys::AV1_PERF_INTER_COMP_WARP),
                    ("chroma_2x2", sys::AV1_PERF_INTER_CHROMA_2X2),
                    ("sync0", sys::AV1_PERF_INTER_SYNC0),
                    ("comp_diff_uv", sys::AV1_PERF_INTER_COMP_DIFF_UV),
                    ("comp_warp_diff_uv", sys::AV1_PERF_INTER_COMP_WARP_DIFF_UV),
                    ("obmc_above", sys::AV1_PERF_INTER_OBMC_ABOVE),
                    ("sync1", sys::AV1_PERF_INTER_SYNC1),
                    ("obmc_left", sys::AV1_PERF_INTER_OBMC_LEFT),
                    ("sync2", sys::AV1_PERF_INTER_SYNC2),
                ];
                println!("inter detail ({} inter frames, ms/inter-frame):", perf.inter_frames);
                for (name, id) in sections {
                    let idx = id as usize;
                    let ms = perf.inter_ms[idx] / in_n;
                    let disp = perf.inter_dispatches[idx] as f64 / in_n;
                    let grp = perf.inter_groups[idx] as f64 / in_n;
                    let mpix = perf.inter_pixels[idx] as f64 / in_n / 1e6;
                    if ms >= 0.005 || perf.inter_dispatches[idx] > 0 {
                        println!("  {name:<18} {ms:6.2} ms | disp={disp:5.1} grp={grp:7.1} mpix={mpix:5.2}");
                    }
                }
            }
        } else {
            println!("gpu/sub: timestamps unavailable on this adapter");
        }
    }

    Ok(())
}
