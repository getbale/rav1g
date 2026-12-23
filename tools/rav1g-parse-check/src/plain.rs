// SPDX-License-Identifier: BSD-2-Clause

//! The buffers of a frame in plain memory, in the layout the D3D12 host gives them in a pipeline slot.
//!
//! Every frame of a parser gets an [`Arena`]: the mode info pool,
//! the grid, the coefficients, the transform block records, the block index list, the block maps, the
//! wavefront grids of intra prediction and the tiles' cursors. A tile's parts of them are where
//! `av1_setup_macroblockd` of the host (`crates/rav1g/src/host/frame.rs`) puts them, with two choices that
//! take the host's second share out of the picture: a tile's part of the mode info pool has room for all
//! its blocks, and the coefficients are laid out for the worst case from the start (as the host does for a
//! frame with very small tiles).
//!
//! All of an arena starts as zero bytes, except the coefficients (a pattern, so that a coefficient one
//! run writes and the other leaves out is seen), the wavefront grids (-1, as the host clears them
//! when it keeps the wavefront in them) and the edges of the wavefront (a pattern no iteration has: the
//! host does not clear them, and an entry that is read without having been written in the frame shows in
//! the lists). The parsed frame is the arena: the arenas the two runs have of a frame are compared whole.

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::cell::Cell;
use std::ffi::c_int;
use std::sync::Mutex;

use crate::host::blocks::{WaveColumn, WaveEdges};
use crate::host::types::av1_frame_thread_data;
use crate::sys::{MB_MODE_INFO, MI_POOL_CHUNK_RECORDS, MiGridEntry, av1_tile_data, tx_block_info_gpu};

/// Coefficients a 4x4 unit of the frame can have: 16 of luma and two times 4 of chroma
/// (`IDCT_COEF_COUNT_DENUM` of the host).
pub const COEFS_PER_UNIT: c_int = 4 * 4 + 2 * 2 * 2;
/// What the coefficient buffer holds before a parser writes it.
pub const COEF_PATTERN: i32 = 0x5A5A_5A5A;
/// What the edges of the wavefront hold before a parser writes them: an iteration far behind the last
/// one a tile can have, so that a block that reads it gets the tile's last iteration and its lists differ
/// from those of the wavefront grid.
pub const WAVE_PATTERN: c_int = 0x5A5A_5A5A;

/// Zeroed memory for `len` values of a C struct or a number.
pub struct Buffer<T> {
    ptr: *mut T,
    len: usize,
}

impl<T> Buffer<T> {
    pub fn new(len: usize) -> Self {
        let layout = Layout::array::<T>(len.max(1)).expect("the size of a buffer");
        // SAFETY: the layout has a size; the values kept in these buffers are C structs, numbers and
        // pointers, for which zero bytes are a value.
        let ptr = unsafe { alloc_zeroed(layout) }.cast::<T>();
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        Self { ptr, len }
    }

    pub fn ptr(&self) -> *mut T {
        self.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// The buffer as bytes.
    ///
    /// # Safety
    /// Nothing writes the buffer while the slice lives.
    pub unsafe fn bytes(&self) -> &[u8] {
        // SAFETY: the allocation, which was zeroed and so is initialised; the caller's contract.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len * size_of::<T>()) }
    }

    /// The buffer as values.
    ///
    /// # Safety
    /// Nothing writes the buffer while the slice lives.
    pub unsafe fn values(&self) -> &[T] {
        // SAFETY: as for `bytes`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl<T> Drop for Buffer<T> {
    fn drop(&mut self) {
        let layout = Layout::array::<T>(self.len.max(1)).expect("the size of a buffer");
        // SAFETY: the allocation of `new` with the same layout.
        unsafe { dealloc(self.ptr.cast(), layout) };
    }
}

// SAFETY: a buffer is memory; who writes which part of it is the business of the code that holds it.
unsafe impl<T> Send for Buffer<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Buffer<T> {}

/// The size of a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrameSize {
    /// The frame in 4x4 units.
    pub mi_cols: c_int,
    pub mi_rows: c_int,
    pub tile_cols: c_int,
    pub tile_rows: c_int,
    /// The frame has chroma planes.
    pub has_chroma: bool,
}

impl FrameSize {
    /// `calc_mi_size` of `av1/common/onyxc_int.h`: the distance of the grid's rows.
    pub fn mi_stride(&self) -> c_int {
        (self.mi_cols + 31) & !31
    }

    pub fn tile_count(&self) -> c_int {
        self.tile_cols * self.tile_rows
    }
}

/// A tile in 4x4 units.
#[derive(Clone, Copy)]
pub struct TileBounds {
    pub index: usize,
    pub row_start: c_int,
    pub row_end: c_int,
    pub col_start: c_int,
    pub col_end: c_int,
}

/// A palette block's plane as the host gets it (`av1_intra_palette`): the colours and one colour index
/// per sample of the block, the part outside the frame filled in.
#[derive(PartialEq, Eq, Debug)]
pub struct Palette {
    pub mi_row: c_int,
    pub mi_col: c_int,
    /// 0: luma, 1: both chroma planes.
    pub plane: u8,
    pub colors: Vec<u16>,
    pub width: usize,
    pub height: usize,
    pub map: Vec<u8>,
}

/// A loop restoration unit a parser has read: plane, index of the unit in the plane, type
/// (`RestorationType` of libaom) and the coefficients of that type.
#[derive(PartialEq, Eq, Debug, Clone, Copy, PartialOrd, Ord)]
pub struct LrUnit {
    pub plane: u8,
    pub unit_x: u16,
    pub unit_y: u16,
    pub r#type: u8,
    /// Wiener: the three coded taps of the vertical and of the horizontal filter. SGR: set and weights.
    pub values: [i32; 6],
}

/// The buffers of one frame.
pub struct Arena {
    pub size: FrameSize,
    pub mi_pool: Buffer<MB_MODE_INFO>,
    pub mi_chunks: Buffer<Cell<*mut MB_MODE_INFO>>,
    pub mi_grid: Buffer<MiGridEntry>,
    pub coefs: Buffer<i32>,
    pub tx_blocks: Buffer<tx_block_info_gpu>,
    pub gen_indexes: Buffer<u32>,
    pub block_map: Buffer<c_int>,
    /// Size of the block maps without the slack behind them (`pred_map_size` of the host).
    pub pred_map_size: c_int,
    /// The wavefront grids: luma, and chroma behind it.
    pub iter_grid: Buffer<c_int>,
    pub iter_grid_offset_uv: c_int,
    /// The wavefront is kept in the edges of the tiles (the host's default) instead of in the grids.
    pub wave_edges: bool,
    /// The edges of the tiles, and the rows above them with where the decoded units end: for every row
    /// of tiles the columns of luma, then those of chroma.
    pub wave_tiles: Buffer<WaveEdges>,
    pub wave_columns: Buffer<WaveColumn>,
    /// The same for the loops of `av1_mi_push_block` (`WaveEdges::legacy`, `intra_push_loops`), and the number of the frame in this arena,
    /// as the host counts the frames of a slot: the edges of an earlier frame do not count as decoded
    /// units of this one.
    pub wave_above: Buffer<c_int>,
    pub wave_above_end: Buffer<i64>,
    pub wave_stamp: i64,
    pub tiles: Buffer<av1_tile_data>,
    /// The palette blocks of each tile in the order they were read.
    pub palettes: Vec<Mutex<Vec<Palette>>>,
    /// The loop restoration units that were read.
    pub lr_units: Mutex<Vec<LrUnit>>,
    /// A block with global motion is warped from this reference (`gm_warp` of the host's slot).
    pub gm_warp: [c_int; 8],
    /// The slot of the frame as `av1_mi_push_block` reads it, which the function finds through the data
    /// of a tile (`av1_tile_data::frame_data`).
    frame_data: Box<av1_frame_thread_data>,
    /// The parser finished the frame without an error.
    pub ok: bool,
}

impl Arena {
    /// The columns of luma a row of tiles keeps above its wavefront: those of the frame, to the end of a
    /// block that reaches past its right edge. Chroma has half of them.
    fn wave_cols(size: &FrameSize) -> usize {
        (((size.mi_cols + 31) & !31) + 32) as usize
    }

    pub fn new(size: FrameSize, wave_edges: bool) -> Self {
        let cols16 = (size.mi_cols + 15) & !15;
        let rows16 = (size.mi_rows + 15) & !15;
        let units = (cols16 * rows16) as usize;
        let stride = size.mi_stride();
        let tiles = size.tile_count() as usize;
        let grid_w = (((size.mi_cols * 4 + 63) & !63) >> 2) + 2 + 128;
        let grid_h = (((size.mi_rows * 4 + 63) & !63) >> 2) + 2 + 128;
        let pred_map_size = (256 + 32) * size.tile_count() + (units as c_int >> 2) * 10 + 1024;
        let mi_pool = Buffer::new((stride * ((size.mi_rows + 31) & !31)) as usize + 64);
        let mi_chunks = Buffer::new(mi_pool.len().div_ceil(MI_POOL_CHUNK_RECORDS));
        let arena = Self {
            size,
            mi_pool,
            mi_chunks,
            mi_grid: Buffer::new((stride * ((size.mi_rows + 31) & !31)) as usize),
            coefs: Buffer::new(units * COEFS_PER_UNIT as usize + 64),
            tx_blocks: Buffer::new((units * 3).div_ceil(2) + 64),
            gen_indexes: Buffer::new(units * 3 + 64),
            block_map: Buffer::new(pred_map_size as usize + 4096),
            pred_map_size,
            iter_grid: Buffer::new((grid_w * grid_h) as usize * 3 / 2 + 64),
            iter_grid_offset_uv: grid_w * grid_h,
            wave_edges,
            wave_tiles: Buffer::new(tiles),
            wave_columns: Buffer::new(Self::wave_cols(&size) * 3 / 2 * size.tile_rows as usize),
            wave_above: Buffer::new(Self::wave_cols(&size) * 3 / 2 * size.tile_rows as usize),
            wave_above_end: Buffer::new(Self::wave_cols(&size) * 3 / 2 * size.tile_rows as usize),
            wave_stamp: 1,
            tiles: Buffer::new(tiles),
            palettes: (0..tiles).map(|_| Mutex::new(Vec::new())).collect(),
            lr_units: Mutex::new(Vec::new()),
            gm_warp: [0; 8],
            frame_data: Box::new(av1_frame_thread_data {
                gm_warp: [0; 8],
                gen_intra_iter_y: std::ptr::null_mut(),
                gen_intra_iter_uv: std::ptr::null_mut(),
                iter_grid_stride: grid_w,
                iter_grid_stride_uv: grid_w >> 1,
                intra_push_loops: 0,
                scale_factors: Default::default(),
                scale_enable: 0,
            }),
            ok: false,
        };
        let mut arena = arena;
        arena.frame_data.gen_intra_iter_y = arena.iter_grid.ptr();
        // SAFETY: the chroma grid lies behind the luma grid in the buffer.
        arena.frame_data.gen_intra_iter_uv = unsafe { arena.iter_grid.ptr().add(arena.iter_grid_offset_uv as usize) };
        arena.fill();
        // SAFETY: the buffers of the edges, which nothing else works on. Filled once: the host does not
        // clear them between frames either.
        unsafe {
            for chunk in 0..arena.mi_chunks.len() {
                let records = arena.mi_pool.ptr().add(chunk * MI_POOL_CHUNK_RECORDS);
                (*arena.mi_chunks.ptr().add(chunk)).set(records);
            }
            for i in 0..arena.wave_columns.len() {
                arena.wave_columns.ptr().add(i).write([WAVE_PATTERN as u16; 4]);
                arena.wave_above.ptr().add(i).write(WAVE_PATTERN);
            }
            for edges in std::slice::from_raw_parts_mut(arena.wave_tiles.ptr(), arena.wave_tiles.len()) {
                for plane in &mut edges.planes {
                    plane.left.fill(WAVE_PATTERN as u16);
                    plane.corner.fill(WAVE_PATTERN as u16);
                }
                for plane in &mut edges.legacy {
                    plane.rows.fill([WAVE_PATTERN; 2]);
                }
            }
        }
        arena
    }

    /// What the coefficients and the wavefront grids hold before a parser writes them.
    fn fill(&self) {
        // SAFETY: the two buffers, which nothing else works on.
        unsafe {
            for i in 0..self.coefs.len() {
                self.coefs.ptr().add(i).write(COEF_PATTERN);
            }
            self.iter_grid.ptr().cast::<u8>().write_bytes(0xFF, self.iter_grid.len() * size_of::<c_int>());
        }
    }

    /// The arena for another frame of the same size, cleared as the D3D12 host clears its slot for a
    /// frame (`crates/rav1g/src/host/frame.rs`, without a switch for the clears): the data of the tiles
    /// and, with the wavefront in the grids, the grids. The host keeps the mode info grid of a frame of
    /// the same size, does not clear the records, the transform block records and the coefficients
    /// (the transform stage clears what it read), and clears the start of a tile's block maps in
    /// `setup_tile`. The timing run uses one arena for all frames, so that the parser writes memory the
    /// process already has; clearing only this keeps the profiles of that run on the parser.
    pub fn reset(&mut self, gm_warp: [c_int; 8]) {
        // SAFETY: the buffers of the arena, which nothing else works on.
        unsafe {
            self.tiles.ptr().write_bytes(0, self.tiles.len());
            if !self.wave_edges {
                self.iter_grid.ptr().cast::<u8>().write_bytes(0xFF, self.iter_grid.len() * size_of::<c_int>());
            }
        }
        // The edges stay as the frame before left them, as in the host.
        self.wave_stamp += 1;
        for palettes in &self.palettes {
            palettes.lock().expect("no thread panics with it").clear();
        }
        self.lr_units.lock().expect("no thread panics with it").clear();
        self.set_gm_warp(gm_warp);
        self.ok = false;
    }

    /// The references a block with global motion is warped from, before the tiles of the frame start.
    pub fn set_gm_warp(&mut self, gm_warp: [c_int; 8]) {
        self.gm_warp = gm_warp;
        self.frame_data.gm_warp = gm_warp;
    }

    /// The loops of `av1_mi_push_block` for the transform blocks of intra prediction instead of
    /// `intra_block_edges` (`av1_frame_thread_data::intra_push_loops`), for the frame's tiles.
    pub fn set_intra_push_loops(&mut self, loops: bool) {
        self.frame_data.intra_push_loops = c_int::from(loops);
    }

    /// A tile's cursors into the buffers, as `av1_setup_macroblockd` of the host sets them. Returns the
    /// tile's data, its part of the mode info pool and the records that part has room for.
    ///
    /// # Safety
    /// One thread at a time works on a tile; the tile is one of the frame.
    pub unsafe fn setup_tile(&self, tile: &TileBounds) -> (*mut av1_tile_data, *mut MB_MODE_INFO, c_int) {
        assert!(tile.index < self.tiles.len(), "a tile of the frame");
        let size = &self.size;
        let rows = tile.row_end - tile.row_start;
        let cols = tile.col_end - tile.col_start;
        let tile_rows = (rows + 15) & !15;
        let tile_cols = (cols + 15) & !15;
        let mi_offset = tile.row_start * ((size.mi_cols + 15) & !15) + tile.col_start * tile_rows;
        let mi_max = tile_rows * tile_cols;
        let tile_id = tile.index as c_int;
        // SAFETY: the tile's entry; the parts of the buffers it points into lie inside them (the sizes of
        // `new` are those of the host for a decoder of this frame size, and the asserts below hold them).
        unsafe {
            let t_ptr = self.tiles.ptr().add(tile.index);
            t_ptr.write_bytes(0, 1);
            let t = &mut *t_ptr;
            t.dq_buffer_offset = mi_offset * COEFS_PER_UNIT;
            t.dq_buffer_ptr = t.dq_buffer_offset;
            t.dq_buffer_base = self.coefs.ptr();
            t.dq_buffer_size = mi_max * COEFS_PER_UNIT;
            t.dq_buffer_end = t.dq_buffer_ptr + t.dq_buffer_size;
            // The host switches to its second share at this mark; here it is never looked at.
            t.dq_buffer_max = t.dq_buffer_end;
            assert!(t.dq_buffer_end as usize <= self.coefs.len());

            let blocks_4x4_count = (mi_offset * 3 + 1) >> 1;
            t.intra_iter_max = -1;
            t.intra_iter_max_uv = -1;
            t.intrabc_sb = -1;
            t.blocks_offset = blocks_4x4_count;
            t.idct_blocks_host = self.tx_blocks.ptr().add(blocks_4x4_count as usize);
            assert!((blocks_4x4_count + (mi_max * 3 + 1) / 2) as usize <= self.tx_blocks.len());

            let mi_offset_base = tile.row_start * size.mi_stride() + tile.col_start * rows;
            let mi_count_max = rows * cols;
            t.mi_offset = mi_offset_base;
            t.mi_count = 0;
            assert!((mi_offset_base + mi_count_max) as usize <= self.mi_pool.len());

            t.mi_col_start = tile.col_start;
            t.mi_row_start = tile.row_start;
            t.gen_index_ptr = 0;
            t.gen_index_base = blocks_4x4_count * 2;
            t.gen_indexes = self.gen_indexes.ptr().add(t.gen_index_base as usize);
            t.gen_block_warp_offset = tile_id * (256 + 32) + (mi_offset >> 2) * 10;
            t.gen_block_map_offset = t.gen_block_warp_offset + 32;
            t.gen_block_map = self.block_map.ptr().add(t.gen_block_map_offset as usize);
            t.gen_block_map_wrp = self.block_map.ptr().add(t.gen_block_warp_offset as usize);
            t.gen_intra_iter_y = -1;
            t.gen_intra_iter_uv = -1;
            t.have_inter = 0;
            t.gen_intra_max_iter = if size.tile_count() == 1 {
                (self.pred_map_size - 512) / 10
            } else {
                ((tile_cols * tile_rows) >> 2) - 2
            };
            t.gen_intra_iter_set = (t.gen_intra_max_iter - 16).min(256);
            t.gen_iter_clear_offset = (t.gen_intra_iter_set + 16) * 10 + 256;
            t.gen_iter_clear_size =
                (size_of::<c_int>() as c_int).wrapping_mul(256 + t.gen_intra_max_iter * 10 - t.gen_iter_clear_offset);
            // The start of the tile's block maps, as the host clears it for every tile (`reset` does not
            // clear the maps; a new arena has them zero).
            let clear_ints = (32 + 16 + t.gen_iter_clear_offset) as usize;
            assert!(t.gen_block_warp_offset as usize + clear_ints <= self.block_map.len());
            t.gen_block_map_wrp.write_bytes(0, clear_ints);
            // The frame of the tile, for `av1_mi_push_block`: read by the tiles, written by none.
            t.frame_data = std::ptr::from_ref::<av1_frame_thread_data>(&self.frame_data).cast_mut().cast();
            if self.wave_edges {
                // The tile's edges, with the rows above it in the part of its row of tiles.
                let cols = Self::wave_cols(size);
                let first = cols * 3 / 2 * (tile.index / size.tile_cols as usize);
                let columns = self.wave_columns.ptr().add(first);
                let above = self.wave_above.ptr().add(first);
                let above_end = self.wave_above_end.ptr().add(first);
                let edges = &mut *self.wave_tiles.ptr().add(tile.index);
                edges.start(tile.col_start, tile.col_end - tile.col_start, tile.row_end - tile.row_start);
                for (plane, at) in edges.planes.iter_mut().zip([0, cols]) {
                    plane.above = columns.add(at);
                }
                for (plane, at) in edges.legacy.iter_mut().zip([0, cols]) {
                    plane.above = above.add(at);
                    plane.above_end = above_end.add(at);
                    plane.stamp = self.wave_stamp << 32;
                }
                t.wave_edges = std::ptr::from_mut(edges).cast();
            }
            (t_ptr, self.mi_pool.ptr().add(mi_offset_base as usize), mi_count_max)
        }
    }
}
