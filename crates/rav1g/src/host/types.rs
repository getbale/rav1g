// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The structs of the host: the decoder (`Av1Core`), a pipeline slot (`av1_frame_thread_data`), the shader
//! library, and the numbers of the block lists (`dx/types.h`, `dx/av1_compute.h`, `dx/av1_thread.h` of the
//! C++ host, whose names they keep).
//!
//! They are Rust's own: nothing outside this crate reads them. The entropy decoder holds the decoder as a
//! pointer it never looks behind (`struct Av1Core *` of `dx/av1_core.h`), so the decoder is an allocation
//! of this crate ([`Av1Core::new`]) with the queues, the locks and the counters as Rust types, and its
//! layout is whatever the compiler makes of it. What the entropy decoder shares with the host (the frame
//! buffer descriptions, the tile's cursors, the mode info) had the shape of C structs and is in
//! `rav1g_sys`: the records the shaders read with their layouts, the rest with the fields the host uses.
//!
//! A decoder starts zeroed except for the fields that are Rust values with a state of their own (the
//! queues, the pool of frame buffers, the locks, the vector of the tile counters): all zero is a valid
//! value of every other field, no interface, no buffer, a count of 0. What was a COM pointer in C++ is the
//! interface or the backend type that wraps it, or none.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

use std::ffi::{c_char, c_int, c_void};
use std::thread::JoinHandle;

use windows::Win32::Graphics::Direct3D12::{
    ID3D12CommandQueue, ID3D12Device, ID3D12PipelineState, ID3D12RootSignature,
};

use super::blocks::{WaveColumn, WaveEdges};
use super::memory::Allocator;
use super::pool::{KINDS, PoolChunks, Pools, SETS};
use super::thread::{FramePool, Queue};
use crate::gpu::{CommandAllocator, CommandList, Fence, PlaneViews, Readback, TimestampQueries};
use crate::sys::{
    HwFrameBuffer, HwOutputImage, aom_notify_frame_ready_cb_fn_t, av1_get_decoded_buffer_cb_fn_t,
    av1_perf_inter_blocks, av1_perf_inter_detail, av1_perf_inter_work, av1_release_decoded_buffer_cb_fn_t,
    av1_stage_dump_plane, av1_tile_data,
};

/// Who reads and writes a buffer (`MemoryType` of `dx/av1_memory.h`; [`crate::gpu::MemoryKind`]).
pub type MemoryType = c_int;
/// A buffer of the device, as the pointer a buffer descriptor keeps (`ID3D12Resource *`).
pub type ID3D12Resource = c_void;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GpuBufferObject {
    pub dev: *mut ID3D12Resource,
    pub host_ptr: *mut c_void,
    pub size: usize,
    pub max_size: usize,
    pub memtype: MemoryType,
    pub name: *const c_char,
    pub slot: c_int,
}

#[repr(C)]
pub struct dx_compute_context {
    pub device: Option<ID3D12Device>,
    pub queue: Option<ID3D12CommandQueue>,
    pub queue_direct: Option<ID3D12CommandQueue>,
    pub command_list: Option<CommandList>,
}

/// A pipeline of the shader library (`compute.rs`). The layout, the bytecode and where the slot is in its
/// library are set when the library is made; the pipeline state when it is compiled, which can be later
/// (docs/integration.md, "Preparing the pipeline states"): `ready` says it exists, and `core::pipeline`
/// waits for it when it does not yet.
#[repr(C)]
pub struct ComputeShader {
    pub pso: Option<ID3D12PipelineState>,
    pub signaturePtr: Option<ID3D12RootSignature>,
    pub bytecode: *const u8,
    pub size: usize,
    /// Set (release) behind `pso`; read (acquire) before it.
    pub ready: std::sync::atomic::AtomicBool,
    /// The place of the pipeline in its library, and the library.
    pub index: u32,
    pub library: *const c_void,
}

#[repr(C)]
pub struct bitdepth_dependent_shaders {
    pub inter_base: ComputeShader,
    pub inter_2x2: ComputeShader,
    pub inter_comp: ComputeShader,
    pub inter_comp_diff_y: ComputeShader,
    pub inter_comp_diff_uv: ComputeShader,
    pub inter_comp_masked: ComputeShader,
    pub inter_warp: ComputeShader,
    pub inter_obmc_above: ComputeShader,
    pub inter_obmc_left: ComputeShader,
    pub inter_warp_comp: ComputeShader,
    pub reconstruct_block: ComputeShader,
    pub inter_ext_borders: ComputeShader,
    pub loopfilter_v: ComputeShader,
    pub loopfilter_h: ComputeShader,
    pub inter_scale: ComputeShader,
    pub inter_scale_2x2: ComputeShader,
    pub inter_scale_comp: ComputeShader,
    pub inter_scale_comp_diff_y: ComputeShader,
    pub inter_scale_comp_diff_uv: ComputeShader,
    pub inter_scale_comp_masked: ComputeShader,
    pub inter_scale_obmc_above: ComputeShader,
    pub inter_scale_obmc_left: ComputeShader,
}

#[repr(C)]
pub struct compute_shader_lib {
    pub shader_idct: [ComputeShader; 20],
    pub shader_idct_sort: ComputeShader,
    pub shader_loop_rest: ComputeShader,
    pub shader_loop_rest_wiener: ComputeShader,
    pub shader_loop_rest_sp_tex: ComputeShader,
    pub shader_loop_rest_wiener_sp_tex: ComputeShader,
    pub shader_cdef_filter_v3: ComputeShader,
    pub shader_cdef_filter_v3_sp_tex: ComputeShader,
    pub shader_intra_main_prefetch_hbd: ComputeShader,
    pub shader_intra_main_single_edge: ComputeShader,
    pub shader_intra_main_single_edge_hbd: ComputeShader,
    pub shader_intra_main_prefetch: ComputeShader,
    pub shader_intra_filter_prefetch: ComputeShader,
    pub shader_intra_filter_prefetch_hbd: ComputeShader,
    pub shader_filmgrain_filter: ComputeShader,
    pub shader_copy_plane: ComputeShader,
    pub shader_copy_plane_10bit10x3: ComputeShader,
    // The semi-planar output (`output.rs`): into the staging area, and into the planes of a texture.
    pub shader_copy_plane_sp: ComputeShader,
    pub shader_copy_plane_sp_tex_v2: ComputeShader,
    // The display pass (`output.rs`, `display_pass.rs`, docs/stage-fusion.md): the frame into a display-size
    // P010 or NV12 texture, downscaled and tone-mapped; one pipeline a transfer mode (PQ, SDR, HLG), so
    // that each has the registers of its own path.
    pub shader_display_pass: [ComputeShader; 3],
    pub shader_filmgrain_filter_sp: ComputeShader,
    pub shader_filmgrain_filter_sp_tex_v2: ComputeShader,
    // The lists of CDEF from the mode info (`postfilter.rs`, `Av1Core::gpu_cdef_lists`).
    pub shader_cdef_lists: ComputeShader,
    pub shader_cdef_lists_v2: ComputeShader,
    // The mode info grid from the records (`gpu_grid.rs`): the grid of the slot in a decoder whose
    // parse writes none (`Av1Core::gpu_grid`).
    pub shader_mi_grid_build: ComputeShader,
    pub shader_fill_buffer: ComputeShader,
    pub shader_gen_pred_blocks: ComputeShader,
    pub shader_gen_lf_vert: ComputeShader,
    pub shader_gen_lf_hor: ComputeShader,
    pub shader_upscale: ComputeShader,
    pub shader_upscale_sp_tex: ComputeShader,
    pub shaders_8bit: bitdepth_dependent_shaders,
    pub shaders_hbd: bitdepth_dependent_shaders,
    pub sig_idct: Option<ID3D12RootSignature>,
    pub sig_copy_plane: Option<ID3D12RootSignature>,
    pub sig_idct_front: Option<ID3D12RootSignature>,
    pub sig_common0110: Option<ID3D12RootSignature>,
    pub sig_pred_blocks: Option<ID3D12RootSignature>,
    pub sig_intra_pred: Option<ID3D12RootSignature>,
    pub sig_inter_pred: Option<ID3D12RootSignature>,
    pub sig_lf: Option<ID3D12RootSignature>,
    pub sig_lf_gen: Option<ID3D12RootSignature>,
    pub sig_loop_rest: Option<ID3D12RootSignature>,
    pub sig_loop_rest_sp_tex: Option<ID3D12RootSignature>,
    pub sig_cdef_filter: Option<ID3D12RootSignature>,
    pub sig_cdef_filter_sp_tex: Option<ID3D12RootSignature>,
    pub sig_film_grain: Option<ID3D12RootSignature>,
    pub sig_upscale: Option<ID3D12RootSignature>,
    pub sig_upscale_sp_tex: Option<ID3D12RootSignature>,
    pub sig_copy_plane_sp: Option<ID3D12RootSignature>,
    pub sig_copy_plane_sp_tex: Option<ID3D12RootSignature>,
    pub sig_film_grain_tex: Option<ID3D12RootSignature>,
    pub sig_cdef_lists: Option<ID3D12RootSignature>,
    pub sig_mi_grid_build: Option<ID3D12RootSignature>,
    pub compliled_: c_int,
    pub threads: c_int,
    pub create_shader_errors: c_int,
}

#[repr(C)]
pub struct ComputeCommandBuffer {
    pub allocator: Option<CommandAllocator>,
    pub fence: Option<Fence>,
    pub event: *mut c_void,
    pub cb_alloc: *mut GpuBufferObject,
    pub cb_ptr: usize,
    pub fence_value: u32,
    /// The value the decoder's output fence has behind the command list of the frame.
    pub output_fence_value: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct av1_perf_accum {
    /// One counter per CPU timer (`AV1_PERF_CPU_*` of `dx/av1_perf.h`).
    pub ticks: [i64; crate::sys::AV1_PERF_CPU_COUNT as usize],
    pub memset_bytes: i64,
    pub t_frame_start: i64,
    pub t_record_start: i64,
    pub frame_number: c_int,
    pub show_frame: c_int,
    pub showable_frame: c_int,
    pub is_sef: c_int,
    pub intra_frame: c_int,
    pub used_sec_slot: c_int,
    pub intra_iters: c_int,
    pub intra_stats: [c_int; 4],
    /// The user data of the frame's temporal unit (`av1_perf_frame::user_data`), set at submit.
    pub user_data: u64,
    pub tile_count: c_int,
}

#[repr(C)]
pub struct av1_perf_td {
    pub query_heap: Option<TimestampQueries>,
    pub readback: Option<Readback>,
    pub gpu_failed: c_int,
    pub gpu_active: c_int,
    pub collect: c_int,
    pub mark_count: c_int,
    pub mark_stage: [u8; 1280],
    pub mark_sub: [u16; 1280],
    pub t_submit: i64,
    pub acc: av1_perf_accum,
    /// The inter breakdown of the slot's frame (-gputimedetail), from the first frame recorded with it.
    pub detail: Option<Box<av1_perf_inter_detail>>,
    pub detail_mode: c_int,
    pub detail_filled: c_int,
    /// How the frame's command list wrote its output image (`AV1_PERF_OUTPUT_*`), set by `copy_output`.
    pub output_path: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct av1_perf_inter_tile {
    pub work: [av1_perf_inter_work; 35],
    pub blocks: av1_perf_inter_blocks,
}

#[repr(C)]
pub struct av1_stage_dump_entry {
    pub readback: Option<Readback>,
    pub stage: *const c_char,
    pub layout: *mut c_char,
    pub kind: c_int,
    pub bytes_per_sample: c_int,
    pub bit_depth: c_int,
    pub size: usize,
    pub planes: [av1_stage_dump_plane; 3],
}

#[repr(C)]
pub struct av1_frame_thread_data {
    pub command_buffer: ComputeCommandBuffer,
    pub shaders: *mut bitdepth_dependent_shaders,
    pub mode_info_grid: *mut GpuBufferObject,
    pub loop_rest_types: *mut GpuBufferObject,
    pub loop_rest_wiener: *mut GpuBufferObject,
    pub cdef_indexes: *mut GpuBufferObject,
    /// The skip flag of every 8x8 block, only for a stage dump: null until the slot has a frame that is dumped
    /// (`postfilter::cdef_skips_for_dump`).
    pub cdef_skips: *mut GpuBufferObject,
    /// Packed 32-bit active masks per 64x32 CDEF v3 group (`cdef_lists_v2.hlsl`, `cdef_filter_v3.hlsl`).
    pub cdef_masks: *mut GpuBufferObject,
    /// The runs of the frame's records the pass that builds the grid reads (with `Av1Core::gpu_grid`);
    /// null otherwise.
    pub mi_runs: *mut GpuBufferObject,
    pub filmgrain_rand_offset: *mut GpuBufferObject,
    pub gen_mi_block_indexes: *mut GpuBufferObject,
    pub gen_block_map: *mut GpuBufferObject,
    pub palette_buffer: *mut GpuBufferObject,
    /// Not 0: the transform blocks of intra prediction go through the loops of `av1_mi_push_block` and
    /// `WaveEdges::legacy`, as for the intra step timing, instead of `intra_block_edges`; the lists are the
    /// same. The decoder leaves it 0 (its switch, `-intralistslegacy`, is retired); rav1g-parse-check sets it
    /// for its reference, which so holds the default against the loops.
    pub intra_push_loops: c_int,
    pub intra_stats: [c_int; 4],
    pub intra_iters: c_int,
    pub do_cdef: c_int,
    pub do_loop_rest: c_int,
    pub do_filmgrain: c_int,
    pub do_superres: c_int,
    pub is_hbd: c_int,
    pub output_frame: c_int,
    /// Direct semi-planar output fused into the last postfilter stage for the frame being recorded.
    pub fused_sp_active: c_int,
    pub fused_sp_pair: u32,
    pub fused_sp_luma_done: c_int,
    pub fused_sp_chroma_done: c_int,
    /// Why the frame's output takes the copy pass if it does (`AV1_PERF_OUTPUT_COPY_*`, for the timing
    /// run), set by `prepare_fused_output`.
    pub output_copy_reason: c_int,
    /// The CDEF lists of the frame were written in the merged front of its command list
    /// (`frame::record_front`), behind their barrier: `cdef_filter_run` does not write them again.
    pub cdef_lists_front: c_int,
    pub slot_index: c_int,
    pub frame_number: c_int,
    pub bitdepth: c_int,
    pub thread_count: c_int,
    pub tile_count: c_int,
    pub tile_data: *mut av1_tile_data,
    pub frame_buffer: *mut HwFrameBuffer,
    pub back_buffer0: *mut HwFrameBuffer,
    pub dst_frame_buffer: *mut HwFrameBuffer,
    pub refs: [*mut HwFrameBuffer; 8],
    /// The frame on the slot has no frame buffer yet: it takes it, and counts its references, when it
    /// is recorded (`Av1Core::late_frame_buffer`).
    pub late_buffers: c_int,
    /// The layout of the frame on the slot in a frame buffer that starts at 0, from its setup on: what
    /// the palette blocks of its tiles are written by.
    pub layout: HwFrameBuffer,
    pub output_only: c_int,
    /// The frames whose parse has written the mode info grid of the slot since its last clear: their
    /// width, height and row length in 4x4 units, and the bytes that clear covered. Every unit outside
    /// such a frame is still null. All 0: not known, the next frame clears the grid.
    pub kept_grid: [c_int; 3],
    pub kept_grid_bytes: usize,
    /// The edges of the intra wavefront of the frame's tiles, for the tile threads, which each write those
    /// of their tile and the columns of their tile in the rows above (`setup_tile`). The memory is `wave`'s.
    pub wave_tiles: *mut WaveEdges,
    /// The rows above (`blocks::WavePlane::above`), and those of `blocks::WaveEdges::legacy` with where
    /// their decoded units end.
    pub wave_columns: *mut WaveColumn,
    pub wave_above: *mut c_int,
    pub wave_above_end: *mut i64,
    /// The columns of luma a row of tiles has in the rows above; chroma has half of them behind those.
    pub wave_cols: usize,
    /// The stamp of the frame in the edges: the number of the frame on this slot, shifted left by 32
    /// (`blocks::LegacyWavePlane::stamp`).
    pub wave_stamp: i64,
    pub wave: WaveStore,
    pub scale_enable: c_int,
    pub scale_factors: [ScaleFactor; 8],
    pub gm_warp: [c_int; 8],
    pub perf_markers: [i64; 16],
    pub perf: av1_perf_td,
    /// The counters of the tile threads for the inter breakdown (-gputimedetail), one set per tile of
    /// the slot's frame, and the mode they are counted in (0: not counted). Each tile thread writes the
    /// counters of its tile (`setup_tile` hands them out); the thread that records the frame reads the
    /// vector when the tiles are done. They are the frame's, so they are in its slot.
    pub perf_inter_tiles: Vec<av1_perf_inter_tile>,
    pub perf_inter_mode: c_int,
    /// Intra step timing (`av1_set_intra_step_timing`): the tiles' counts by step, the slot's timestamps
    /// and the steps of its frame when the frame is timed.
    pub step_time: super::step_time::SlotSteps,
    /// A decoder with pools (`Av1Core::pools`): what each tile of the slot's frame has taken of them.
    /// The vector is sized at the frame's setup and not touched while the tiles of the frame are in
    /// parse; each tile's thread writes the element of its tile, through `tile_pieces`.
    pub pieces: Vec<TilePieces>,
    pub tile_pieces: *mut TilePieces,
    /// The block index list of each tile (`av1_tile_data::gen_indexes` points into it): what the blocks
    /// of the tile have in the lists of the stages, written by the thread that counts the tile's lists
    /// up to `av1_tile_data::gen_index_ptr` entries (its length is not kept current). It grows with the
    /// tile and keeps its memory for the next frame; the lists of the tiles go into the slot's buffer one
    /// behind the other when the frame is recorded. Not in `TilePieces`: the lists of a tile may be
    /// counted on another thread than the one that takes its pieces (`rav1g_parse::sink`). Sized like
    /// `pieces`.
    pub index_lists: Vec<Vec<u32>>,
    pub tile_index_lists: *mut Vec<u32>,
    /// The block map of each tile (`blocks::start_block_map`), of the same kind: memory of the tile's own, written by
    /// the thread that counts the tile's lists, that grows with the tile and goes into the slot's buffer
    /// (`gen_block_map`) when the frame is recorded.
    pub block_maps: Vec<Vec<c_int>>,
    pub tile_block_maps: *mut Vec<c_int>,
    /// The 64x64 luma areas of the slot's frame with a block that has residuals (`skip` 0, AV1 5.11.11),
    /// a byte each, `residual_cols` in a row: what the predictions read of the residual planes, and so
    /// what `transform::idct_front` clears. Each tile thread writes the bytes of its tile.
    pub residual_areas: Vec<u8>,
    pub tile_residual_areas: *mut u8,
    pub residual_cols: c_int,
    /// The contiguous backing of each pool for the recorded stages of this frame.
    pub parse_buffers: [*mut GpuBufferObject; KINDS],
    /// The set of pools the frame takes its pieces from (`Pools::begin`).
    pub pool_set: usize,
    pub dump_active: c_int,
    pub dump_count: c_int,
    pub dump_is_sef: c_int,
    pub dump_info: [c_char; 512],
    pub dumps: [av1_stage_dump_entry; 40],
}

/// Records of a tile that follow each other in a pool: the index of the first one, and how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub first: c_int,
    pub count: c_int,
}

/// What a tile of a frame has taken of the pools (`pool.rs`): the pieces its records are in, for the
/// stages that go through them, and the piece of each pool it is writing.
#[derive(Default)]
pub struct TilePieces {
    /// The tile's mode info records, piece by piece in the order they were written. The count of the
    /// last piece is set when the tile ends.
    pub mode_info: Vec<Run>,
    /// The same for its transform block records.
    pub txb: Vec<Run>,
    /// The piece the tile is writing, by `pool::Kind`: its first chunk and its chunks; none: 0 chunks.
    pub piece: [(usize, usize); KINDS],
    /// The tile's capacity in 64x64 areas and the chunks it has taken of each pool.
    pub cells: usize,
    pub chunks_taken: [usize; KINDS],
    /// The cells (64x64 areas) of the tile that are not parsed yet: what it can still need of a pool,
    /// in chunks.
    pub cells_left: c_int,
    /// Where the tile ends, in 4x4 units.
    pub col_end: c_int,
    pub row_end: c_int,
    /// The coefficient values of the pieces the tile has left behind, and where the run of pieces it
    /// is writing began (for the statistics of `mem_stats.rs`).
    pub coef_values: i64,
    pub coef_run: c_int,
    /// The first take of a pool that gave the tile nothing, and why (for the report of its frame).
    pub failure: Option<(super::pool::Kind, super::pool::TakeFailure)>,
}

/// The memory of the edges of the intra wavefront of the frames of a slot (`blocks::WaveEdges`). It grows
/// to what the largest frame of the slot needs and is never cleared: an entry that is read was written
/// by the frame that reads it.
pub struct WaveStore {
    /// The edges of each tile.
    pub tiles: Vec<WaveEdges>,
    /// The rows above the tiles: for every row of tiles the columns of luma, then those of chroma.
    pub columns: Vec<WaveColumn>,
    /// The rows above the tiles and where their decoded units end: for every row of tiles the columns of
    /// luma, then those of chroma.
    pub above: Vec<c_int>,
    pub above_end: Vec<i64>,
    /// The frames that had their wavefront here.
    pub frames: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GpuWorkItem {
    pub data: *mut av1_frame_thread_data,
    pub image: *mut HwOutputImage,
    /// `Av1Core::output_generation` when the item was queued: an image of an item of an earlier
    /// generation (a frame that was on the GPU when a flush ran) goes back unused.
    pub generation: u64,
}

impl av1_frame_thread_data {
    /// The block index list of `tile`, the tile `index` of the slot's frame (raster order), has room for
    /// `room` entries behind the ones the tile has written: the list is the tile's own memory
    /// (`index_lists`), which grows here, and `av1_tile_data::gen_indexes` follows it. `tile` is the
    /// record the block lists have (`rav1g_parse::sink`: a copy of the host's while they are counted).
    /// Without memory for them the thread panics, which ends the decoder with an error.
    ///
    /// # Safety
    /// The thread that counts the tile's block lists (the tile's thread, or the one that holds the claim
    /// of its lists), the tile being one of the tiles of the frame on this slot.
    pub(crate) unsafe fn index_list_room(&self, tile: &mut crate::sys::av1_tile_data, index: usize, room: usize) {
        // SAFETY: the caller's contract: the index list of the tile is that thread's.
        unsafe {
            let indexes = &mut *self.tile_index_lists.add(index);
            let written = tile.gen_index_ptr.max(0) as usize;
            if written + room > indexes.capacity() {
                indexes.set_len(written);
                assert!(indexes.try_reserve(room).is_ok(), "no memory for {room} more block indexes of a tile");
                tile.gen_indexes = indexes.as_mut_ptr();
            }
        }
    }
}

/// Work items: one per frame in flight (at most `FrameThreadDataCount`, each holds a slot) and one per
/// show_existing_frame copy in flight (at most `OutputThreadDataCount`, each holds an output context).
pub const GpuItemPoolSize: usize = (FrameThreadDataCount + 2 * OutputThreadDataCount) as usize;
/// The most frame buffers a decoder has: `RefFrameBufferCount` and one for each slot above two.
pub const FrameBufferPoolSize: usize = (RefFrameBufferCount + FrameThreadDataCount - FrameThreadDataDefault) as usize;

pub struct Av1Core {
    pub compute: dx_compute_context,
    /// The allocator, in an allocation of its own (the decoder keeps pointers to its buffer descriptors);
    /// null until the creation has made it.
    pub memory: *mut Allocator,
    pub shader_lib: *mut compute_shader_lib,
    pub cb_get_output_image: av1_get_decoded_buffer_cb_fn_t,
    pub cb_release_image: av1_release_decoded_buffer_cb_fn_t,
    pub cb_notify_frame_ready: aom_notify_frame_ready_cb_fn_t,
    pub image_alloc_priv: *mut c_void,
    pub restoration_info_alloc: [*mut c_void; 3],
    pub idct_blocks: *mut GpuBufferObject,
    /// The buffer with the residuals of the frame that is recorded, at its start: the pool below, whose first
    /// buffer is `back_buffer1` (`create::allocate_buffers`).
    pub idct_residuals: *mut GpuBufferObject,
    pub frame_buffer_pool: *mut GpuBufferObject,
    /// The scan orders of the transform sizes (`transform::fill_scans`).
    pub idct_scans: *mut GpuBufferObject,
    pub inter_mask_lut: *mut GpuBufferObject,
    pub inter_warp_filter: *mut GpuBufferObject,
    pub mode_info_pool: *mut GpuBufferObject,
    pub idct_coefs: *mut GpuBufferObject,
    /// The transform block records of all frames in flight.
    pub idct_blocks_pool: *mut GpuBufferObject,
    /// The pools of the mode info records, the coefficients and the transform block records
    /// (`pool.rs`; docs/phase2-rav1d.md, step 5). None only until the creation has made them.
    pub pools: Option<Box<Pools>>,
    /// The sizes of the set of pools the decoder is created with, and of the one it changes to when a stream keeps
    /// waiting for chunks, if it has one (`pool.rs`, "Two sets of pools").
    pub pool_sizes: PoolChunks,
    pub second_pool_sizes: Option<PoolChunks>,
    /// The buffers of the second set, published when it is made.
    pub second_pools: [std::sync::atomic::AtomicPtr<GpuBufferObject>; KINDS],
    /// By set: published once per pool, if it runs out of chunks during parse.
    pub grown_pools: [[std::sync::atomic::AtomicPtr<GpuBufferObject>; KINDS]; SETS],
    /// Only for the CPU-built mode info grid: the mapping of each live chunk, by set.
    pub mi_chunks: [Vec<std::cell::Cell<*mut crate::sys::MB_MODE_INFO>>; SETS],
    pub prediction_blocks: *mut GpuBufferObject,
    pub prediction_blocks_warp: *mut GpuBufferObject,
    pub loopfilter_blocks: *mut GpuBufferObject,
    pub block_count4x4: c_int,
    pub shared_back_buffer: c_int,
    pub low_memory: c_int,
    /// `AV1_LOW_MEMORY_LATE_FRAME_BUFFER` in a decoder with the shared back buffer: a frame that is a
    /// value (more than one frame in parse) takes its frame buffer when it is recorded
    /// (`frame::bind_frame_for_record`).
    pub late_frame_buffer: c_int,
    pub palette_size: usize,
    pub memory_available_cb: ::std::option::Option<unsafe extern "C" fn(priv_: *mut c_void) -> i64>,
    pub memory_available_priv: *mut c_void,
    pub frame_thread_data: [av1_frame_thread_data; FrameThreadDataCount as usize],
    pub frame_slots: c_int,
    pub output_thread_data: [av1_frame_thread_data; 2],
    /// The slot (or output context) of the frame that is being recorded, for the stages; with one
    /// frame in parse at a time it is the frame's from its setup on. A decoder with more than one frame
    /// in parse (`frames_in_parse`) has it only while a frame is recorded: the frames in parse are
    /// values of the parser's host (docs/phase2-rav1d.md, step 4).
    pub curr_frame_data: *mut av1_frame_thread_data,
    pub frame_number: c_int,
    pub back_buffer1: HwFrameBuffer,
    pub back_buffer0: HwFrameBuffer,
    pub fb_size: c_int,
    pub fb_offset: c_int,
    pub max_width: c_int,
    pub max_height: c_int,
    pub max_bitdepth: c_int,
    pub enable_superres: c_int,
    pub wedge_offsets: [[c_int; 2]; 22],
    pub fb_pool_src: [HwFrameBuffer; FrameBufferPoolSize],
    pub image_pool_src: [HwOutputImage; ImagePoolSize as usize],
    /// The frame buffers nothing counts on; its lock guards the reference counts of all of them.
    pub fb_pool: FramePool,
    /// Output images without a frame.
    pub image_pool: Queue<*mut HwOutputImage>,
    /// Finished frames of an application that takes them from the decode call (`get_output_frame`).
    pub output_queue: Queue<*mut HwOutputImage>,
    /// The pipeline slots that are free.
    pub frame_data_pool: Queue<*mut av1_frame_thread_data>,
    /// The output contexts that are free.
    pub output_data_pool: Queue<*mut av1_frame_thread_data>,
    pub gpu_item_pool_src: [GpuWorkItem; GpuItemPoolSize],
    /// Work items without work.
    pub gpu_item_pool: Queue<*mut GpuWorkItem>,
    /// The frames in flight, for the completion thread, in the order of their submission; null ends the
    /// thread (the drain).
    pub gpu_waiting_queue: Queue<*mut GpuWorkItem>,
    /// The completion thread, while it runs.
    pub gpu_thread: Option<JoinHandle<()>>,
    /// Raised by each flush (`rav1g_decoder_flush`): the completion thread hands over the images of
    /// the work items of the current generation only (`GpuWorkItem::generation`), so that no frame
    /// submitted before a flush reaches the application after it.
    pub output_generation: std::sync::atomic::AtomicU64,
    /// Held by the completion thread from its look at the generation of an item to the end of the
    /// hand-over of its image; a flush takes it behind the rise of the generation, to wait for a
    /// hand-over in progress.
    pub output_lock: std::sync::Mutex<()>,
    pub tryhdr10x3: c_int,
    /// `aom_codec_dec_cfg_t::output_kind`: 1 for the semi-planar output (`output.rs`).
    pub output_kind: c_int,
    /// `aom_codec_dec_cfg_t::display`: the display pass of every output image (`output.rs`,
    /// `display_pass.rs`); width 0 for none.
    pub display: crate::sys::av1_display_cfg,
    /// What the device does with NV12 and with P010 textures (semi-planar output only).
    pub semi_planar_support: [crate::gpu::SemiPlanarSupport; 2],
    /// The views of the planes of the application's textures, and the pair the next frame takes.
    pub plane_views: Option<PlaneViews>,
    pub plane_view_next: u32,
    /// The path of the last semi-planar frame (0 none yet, 1 direct, 2 staged), for one log line a change.
    pub semi_planar_path: c_int,
    /// The output fence: signalled behind every command list, so its value says which frames are
    /// written. One for the decoder, where the slots have one each.
    pub output_fence: Option<Fence>,
    pub output_fence_value: u64,
    pub perf_cur: av1_perf_accum,
    pub perf_gpu_freq: u64,
    pub perf_gpu_last_end: u64,
    /// The inter breakdown as the timing callback gets it: the completion thread's copy.
    pub perf_detail_out: Option<Box<av1_perf_inter_detail>>,
    /// The parser of phase 2 (`aom_codec_dec_cfg_t::parser`), made by the first decode call of a decoder
    /// that was created for it; none in a decoder whose parser is the entropy decoder of libaom.
    pub rav1d: Option<Box<super::rav1d_host::Rav1dHost>>,
    /// The threads the parser may use for the tiles of a frame and for the frames in parse
    /// (`aom_codec_dec_cfg_t::threads`, with its default resolved).
    pub parser_threads: c_int,
    /// The frames whose parse may run at the same time (`aom_codec_dec_cfg_t::frames_in_parse`, with
    /// its default resolved and after the budget guard's choice): 1, or more for a decoder whose frames
    /// in parse are values (`rav1d_frames.rs`).
    pub frames_in_parse: c_int,
    /// The bytes of the device buffers the creation made.
    pub device_bytes: usize,
    /// The switches of that parser (`aom_codec_dec_cfg_t::parser_options`).
    pub parser_options: c_int,
    /// The two lists CDEF reads (`cdef_indexes` and `cdef_masks` of every slot) are written by a pass of
    /// the frame's command list (`cdef_lists.hlsl`) and not by the thread that records it
    /// (`AV1_PARSER_OPTION_GPU_CDEF_LISTS`): the two are then buffers a command list may write.
    pub gpu_cdef_lists: c_int,
    /// The mode info grid of every slot is built by a pass of the frame's command list from the frame's
    /// records, in front of the stages (`AV1_PARSER_OPTION_GPU_GRID`, `gpu_grid::record`), and the
    /// parse writes none: the grid is then a buffer a command list may write. Such a decoder has the
    /// lists of CDEF by the GPU (`gpu_cdef_lists`), whatever its switches say: no thread of the CPU
    /// reads the grid.
    pub gpu_grid: c_int,
    /// The statistics of `-memstats` (`mem_stats.rs`).
    pub mem_stats: super::mem_stats::MemStats,
    /// The worst case in bytes of the buffers of the stages that grow with the frames
    /// (`stage_buffers.rs`: the sorted transform blocks, the prediction blocks, the warp blocks), which
    /// is the most each of them gets, and how often each was made larger.
    pub stage_worst: [usize; super::stage_buffers::STAGE_BUFFERS],
    pub stage_growths: [u32; super::stage_buffers::STAGE_BUFFERS],
    /// Held by whoever uses the allocator after the creation: the decode thread for a palette buffer,
    /// the thread that records the frames for a buffer that grows.
    pub memory_lock: std::sync::Mutex<()>,
}

impl Av1Core {
    /// A decoder with nothing in it: no device, no buffers, every count 0, the queues and the pool of
    /// frame buffers empty. `None` when the system has no memory for it.
    pub(crate) fn new() -> Option<Box<Av1Core>> {
        let layout = std::alloc::Layout::new::<Av1Core>();
        // SAFETY: the layout has a size. All zero is a valid value of every field but the ones written
        // here before the box is made: pointers, numbers, arrays of them, `Option`s of interfaces and of
        // boxes (none), and `gpu_thread` (none: written to make that sure).
        unsafe {
            let dec = std::alloc::alloc_zeroed(layout).cast::<Av1Core>();
            if dec.is_null() {
                return None;
            }
            (&raw mut (*dec).fb_pool).write(FramePool::with_capacity(FrameBufferPoolSize));
            (&raw mut (*dec).image_pool).write(Queue::with_capacity(ImagePoolSize as usize));
            (&raw mut (*dec).output_queue).write(Queue::with_capacity(ImagePoolSize as usize));
            (&raw mut (*dec).frame_data_pool).write(Queue::with_capacity(FrameThreadDataCount as usize));
            (&raw mut (*dec).output_data_pool).write(Queue::with_capacity(OutputThreadDataCount as usize));
            (&raw mut (*dec).gpu_item_pool).write(Queue::with_capacity(GpuItemPoolSize));
            // The work items of the frames in flight and the item that ends the thread.
            (&raw mut (*dec).gpu_waiting_queue).write(Queue::with_capacity(GpuItemPoolSize + 1));
            (&raw mut (*dec).gpu_thread).write(None);
            (&raw mut (*dec).perf_detail_out).write(None);
            (&raw mut (*dec).rav1d).write(None);
            (&raw mut (*dec).pools).write(None);
            (&raw mut (*dec).second_pool_sizes).write(None);
            (&raw mut (*dec).second_pools).write(Default::default());
            (&raw mut (*dec).grown_pools).write(Default::default());
            (&raw mut (*dec).mi_chunks).write(Default::default());
            (&raw mut (*dec).mem_stats).write(super::mem_stats::MemStats::new());
            (&raw mut (*dec).memory_lock).write(std::sync::Mutex::new(()));
            (&raw mut (*dec).output_lock).write(std::sync::Mutex::new(()));
            let no_edges = || WaveStore {
                tiles: Vec::new(),
                columns: Vec::new(),
                above: Vec::new(),
                above_end: Vec::new(),
                frames: 0,
            };
            for slot in 0..FrameThreadDataCount as usize {
                (&raw mut (*dec).frame_thread_data[slot].perf.detail).write(None);
                (&raw mut (*dec).frame_thread_data[slot].wave).write(no_edges());
                (&raw mut (*dec).frame_thread_data[slot].perf_inter_tiles).write(Vec::new());
                (&raw mut (*dec).frame_thread_data[slot].step_time).write(Default::default());
                (&raw mut (*dec).frame_thread_data[slot].pieces).write(Vec::new());
                (&raw mut (*dec).frame_thread_data[slot].index_lists).write(Vec::new());
                (&raw mut (*dec).frame_thread_data[slot].block_maps).write(Vec::new());
                (&raw mut (*dec).frame_thread_data[slot].residual_areas).write(Vec::new());
            }
            for context in 0..OutputThreadDataCount as usize {
                (&raw mut (*dec).output_thread_data[context].perf.detail).write(None);
                (&raw mut (*dec).output_thread_data[context].wave).write(no_edges());
                (&raw mut (*dec).output_thread_data[context].perf_inter_tiles).write(Vec::new());
                (&raw mut (*dec).output_thread_data[context].step_time).write(Default::default());
                (&raw mut (*dec).output_thread_data[context].pieces).write(Vec::new());
                (&raw mut (*dec).output_thread_data[context].index_lists).write(Vec::new());
                (&raw mut (*dec).output_thread_data[context].block_maps).write(Vec::new());
                (&raw mut (*dec).output_thread_data[context].residual_areas).write(Vec::new());
            }
            Some(Box::from_raw(dec))
        }
    }

    /// What a decoder takes of the heap of the process besides its host pool: this struct, the
    /// allocator with its buffer descriptors, and the storage of the queues.
    pub(crate) const fn own_bytes() -> usize {
        size_of::<Av1Core>()
            + size_of::<Allocator>()
            + size_of::<*mut c_void>()
                * (FrameBufferPoolSize
                    + 2 * ImagePoolSize as usize
                    + FrameThreadDataCount as usize
                    + OutputThreadDataCount as usize
                    + 2 * GpuItemPoolSize
                    + 1)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct av1_stage_dump_region {
    pub src: *mut ID3D12Resource,
    pub offset: usize,
    pub size: usize,
    pub uav: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ScaleFactor {
    pub x_scale: c_int,
    pub x_step: c_int,
    pub y_scale: c_int,
    pub y_step: c_int,
}

pub const Av1PerfMaxMarks: c_int = 1280;
pub const Av1StageDumpMax: c_int = 40;
pub const CasualInter: c_int = 1;
pub const CompoundAvrg: c_int = 2;
pub const CompoundDiff: c_int = 3;
pub const CompoundDiffUv: c_int = 6;
pub const CompoundDiffUvGlobalWarp: c_int = 7;
pub const CompoundGlobalWarp: c_int = 5;
pub const CompoundMasked: c_int = 4;
/// The buffers a decoder can create, those that take the place of a smaller one included: with eight slots 35 of two
/// slots and 10 for each of the others, a palette buffer and three that grow a slot, and those of the pools.
pub const DevMemPoolSize: c_int = 192;
pub const DeviceOnly: c_int = 0;
pub const DeviceOnlyConst: c_int = 4;
pub const DeviceUpload: c_int = 1;
pub const EntropyThreadCount: c_int = 8;
/// The pipeline slots a decoder can have.
pub const FrameThreadDataCount: c_int = 8;
const _: () = assert!(super::pool::SLOTS == FrameThreadDataCount as usize);
/// The slots a decoder above 2560x1440 has by default, and the most any decoder has by default.
pub const FrameThreadDataLarge: c_int = 4;
pub const FrameThreadDataDefault: c_int = 2;
pub const HostRW: c_int = 2;
pub const ImagePoolSize: c_int = 16;
pub const Inter2x2ArrOffset: c_int = inter_list(ObmcLeft + 1, 0);
pub const InterCountsAll: c_int = Inter2x2ArrOffset + 3;
/// The lists of a block size of the shaders for one reference ([`CasualInter`]) and of those for two ([`CompoundAvrg`]): one for
/// every way the blocks move ([`motion_class`], [`motion_class_pair`]), one behind the other, so that a dispatch runs over all of a
/// size, and a group of 64 threads has blocks of one kind. What a thread has to do depends on it, and a group does what any
/// of its threads has to.
pub const SingleClasses: c_int = 8;
pub const PairClasses: c_int = 32;

/// The first list of a type of inter blocks (`gen_pred_blocks.hlsl` has the same function) and a size.
pub const fn inter_list(list_type: c_int, size: c_int) -> c_int {
    match list_type {
        CasualInter => size * SingleClasses,
        CompoundAvrg => InterSizesAllCommon * SingleClasses + size * PairClasses,
        _ => InterSizesAllCommon * (SingleClasses + PairClasses + list_type - CompoundDiff) + size,
    }
}

/// How a block moves against one reference: bit 0 with a fraction of a sample to the side, bit 1 up or down, bit 2 with a
/// filter of eight taps in such a direction. `mv` in 1/16 samples of the plane, `sharp` for the filter to the side and the other.
#[inline(always)]
pub fn motion_class(mv: u32, sharp: [bool; 2]) -> c_int {
    let side = mv >> 16 & 15 != 0;
    let down = mv & 15 != 0;
    c_int::from(side) | c_int::from(down) << 1 | c_int::from((side && sharp[0]) || (down && sharp[1])) << 2
}

/// The class of a block with two references from those of its references.
#[inline(always)]
pub fn motion_class_pair(a: c_int, b: c_int) -> c_int {
    (a & 3) * 4 + (b & 3) + (((a | b) & 4) << 2)
}
pub const InterSizesAllCommon: c_int = 24;
pub const IntraBlockOffset: c_int = InterCountsAll + ReconstructBlockSizes + IntraSizes;
pub const IntraSizes: c_int = 9;
pub const IntraTypeCount: c_int = 10;
pub const MemoryTypeCount: c_int = 6;
pub const ObmcAbove: c_int = 8;
pub const ObmcLeft: c_int = 9;
pub const OutputCbSize: c_int = 32768;
pub const OutputThreadDataCount: c_int = 2;
pub const ReadBack: c_int = 3;
pub const ReconBlockOffset: c_int = InterCountsAll;
pub const ReconstructBlockSizes: c_int = 36;
pub const RefFrameBufferCount: c_int = 12;
pub const RefFrameBufferCountSharedBack: c_int = 10;
pub const UploadUAV: c_int = 5;
pub const Warp: c_int = 0;
