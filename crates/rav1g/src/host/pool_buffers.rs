// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! A pool can outgrow its initial buffer while tiles still have pointers into it and earlier frames
//! may be reading it on the GPU. New pieces go to a larger buffer at the same logical offsets. At
//! the end of parse, the old pieces of that frame are copied across once, so its command list still
//! binds a single buffer per pool. The initial buffer is released after its last user completes.
//!
//! A decoder that begins with small pools can change to a second set of them (`pool.rs`, "Two sets of pools").
//! Nothing is copied for that: a frame has all its pieces in the set it began in.

use std::ffi::CStr;
use std::sync::{PoisonError, atomic::Ordering};

use super::create::to_mib;
use super::log::log;
use super::pool::{CHUNK_ITEMS, Growth, KINDS, Kind, Place, PoolChunks, Pools};
use super::stage_buffers::MEMORY_GUARD_MARGIN_BUFFER;
use super::types::{Av1Core, GpuBufferObject, av1_frame_thread_data};
use crate::gpu::{NativeDevice, com_ref};
use crate::sys::{MB_MODE_INFO, tx_block_info_gpu};

pub(crate) const fn chunk_bytes(kind: Kind) -> usize {
    CHUNK_ITEMS[kind as usize]
        * match kind {
            Kind::ModeInfo => size_of::<MB_MODE_INFO>(),
            Kind::Coefs => size_of::<i32>(),
            Kind::Txb => size_of::<tx_block_info_gpu>(),
        }
}

/// The logical capacity of the largest frame that fits the decoder.
pub(crate) fn worst(dec: &Av1Core) -> usize {
    ((dec.max_width >> 6) * (dec.max_height >> 6)) as usize
}

/// The bytes of the buffers of a set of pools, by [`Kind`].
fn bytes_of(sizes: &PoolChunks) -> [usize; KINDS] {
    Kind::ALL.map(|kind| sizes.total[kind as usize] * chunk_bytes(kind))
}

/// The same for all of them.
pub(crate) fn set_bytes(sizes: &PoolChunks) -> usize {
    bytes_of(sizes).iter().sum()
}

/// The larger of a decoder's two sets of pools, or the one it has.
pub(crate) fn largest_set(dec: &Av1Core) -> PoolChunks {
    dec.second_pool_sizes.unwrap_or(dec.pool_sizes)
}

/// What the pools can come to in the end above what the decoder is created with: the largest set, and next to it
/// the buffers that take the place of its own.
pub(crate) fn growth_bytes(dec: &Av1Core) -> usize {
    let largest = largest_set(dec).total;
    let growth = |k: usize| worst(dec) + 2 * largest[k] - dec.pool_sizes.total[k];
    Kind::ALL.into_iter().map(|kind| growth(kind as usize) * chunk_bytes(kind)).sum()
}

/// The buffer a piece came from. It stays mapped until the last frame holding a piece or a
/// recording using the buffer releases it.
///
/// # Safety
/// `dec` is live. The caller holds the piece or is operating on the backing under the pool lock.
pub(crate) unsafe fn backing(dec: *const Av1Core, kind: Kind, place: Place) -> *mut GpuBufferObject {
    // SAFETY: the caller's contract.
    unsafe {
        let k = kind as usize;
        match place {
            Place { set, grown: true } => (*dec).grown_pools[set][k].load(Ordering::Acquire),
            Place { set: 0, grown: false } => match kind {
                Kind::ModeInfo => (*dec).mode_info_pool,
                Kind::Coefs => (*dec).idct_coefs,
                Kind::Txb => (*dec).idct_blocks_pool,
            },
            _ => (*dec).second_pools[k].load(Ordering::Acquire),
        }
    }
}

/// The parse of the frame on the slot `td` begins, a frame of `cells` 64x64 areas and `bytes` bytes of tiles.
///
/// # Safety
/// `dec` is live, and `pools` are its pools. The thread that begins the frames.
pub(crate) unsafe fn begin(
    dec: *mut Av1Core,
    pools: &Pools,
    td: &mut av1_frame_thread_data,
    cells: usize,
    bytes: usize,
) {
    let (frame, tiles) = (td.frame_number, usize::try_from(td.tile_count).unwrap_or(0));
    // SAFETY: the caller's contract. `make_room` asks for the second set once, without the lock of the pools, and
    // gives back the first one when no frame is in it.
    unsafe {
        let plural = if tiles == 1 { "" } else { "s" };
        let make = || make_second_set(dec, &format!("frame {frame} has {bytes} bytes in {tiles} tile{plural}"));
        pools.make_room(cells, tiles, bytes, make, |kind, place| retire(dec, kind, place));
    }
    td.pool_set = pools.begin(td.slot_index as usize, cells);
}

/// Allocates what a take asks for (`Pools::take_growing`), for a tile of the frame on the slot `td`; false: there is no
/// memory for it.
///
/// # Safety
/// `dec` and `td` are live. A pool of a set grows once, under the lock of the pools; the second set is made once,
/// without it.
#[cold]
pub(crate) unsafe fn grow(dec: *mut Av1Core, td: *const av1_frame_thread_data, growth: Growth) -> bool {
    // SAFETY: the caller's contract.
    unsafe {
        let frame = (*td).frame_number;
        match growth {
            Growth::Pool { set, kind, chunks } => grow_pool(dec, frame, set, kind, chunks),
            Growth::Set => make_second_set(dec, &format!("frame {frame} waited for a chunk")),
        }
    }
}

/// Whether the application has `bytes` more and the margin; a "MEMORY REFUSED" line says so if not. `what`: what
/// they are for.
///
/// # Safety
/// `dec` is live.
unsafe fn fits_budget(dec: *mut Av1Core, what: &str, bytes: usize) -> bool {
    // SAFETY: the caller's contract.
    let available = unsafe { super::create::available_budget(dec) };
    let fits = available < 0 || bytes as u64 + MEMORY_GUARD_MARGIN_BUFFER <= available as u64;
    if !fits {
        log(
            true,
            &format!(
                "MEMORY REFUSED {what}: {bytes} bytes ({:.1} MiB) for the new backing and the margin of {:.1} MiB exceed \
                 the {:.1} MiB the application has left while the old backing is still in use",
                to_mib(bytes as u64),
                to_mib(MEMORY_GUARD_MARGIN_BUFFER),
                to_mib(available as u64)
            ),
        );
    }
    fits
}

/// The second set of pools, for the frames that begin from here on; `why` goes into the log. The caller has no lock, so
/// the frames in flight go on, and other buffers may be made between those of the set.
///
/// # Safety
/// `dec` is live. Once for a decoder.
#[cold]
unsafe fn make_second_set(dec: *mut Av1Core, why: &str) -> bool {
    // SAFETY: the caller's contract. The allocator is shared with the recording and completion threads; nobody else
    // knows the new buffers before they are published.
    unsafe {
        let Some(sizes) = (*dec).second_pool_sizes else {
            return false;
        };
        let bytes = bytes_of(&sizes);
        let what = format!("the second set of pools ({why})");
        let mut made = [std::ptr::null_mut::<GpuBufferObject>(); KINDS];
        for kind in Kind::ALL {
            let k = kind as usize;
            let _lock = (*dec).memory_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let first = backing(dec, kind, Place { set: 0, grown: false });
            let (memtype, name) = ((*first).memtype, CStr::from_ptr((*first).name));
            let memory = &mut *(*dec).memory;
            if fits_budget(dec, &what, bytes[k..].iter().sum()) {
                let device = com_ref::<_, NativeDevice>(&(*dec).compute.device);
                made[k] = memory.create_buffer(device, bytes[k], memtype, name, -1, false);
                #[cfg(all(feature = "wgpu", not(feature = "d3d12")))]
                if !made[k].is_null() {
                    super::core::buffer(made[k]).enable_dirty_tracking();
                }
            }
            if made[k].is_null() {
                for &buffer in &made[..k] {
                    memory.retire_buffer(buffer);
                }
                return false;
            }
            if kind == Kind::ALL[KINDS - 1] {
                log(
                    false,
                    &format!(
                        "MEMORY {what}: {:?} chunks instead of {:?}, {:.1} MiB; {} device buffers, {} bytes with both \
                         sets live",
                        sizes.total,
                        (*dec).pool_sizes.total,
                        to_mib(bytes.iter().sum::<usize>() as u64),
                        memory.device_count(),
                        memory.device_bytes()
                    ),
                );
            }
        }
        let coefs = &*made[Kind::Coefs as usize];
        coefs.host_ptr.cast::<u8>().write_bytes(0, coefs.size);
        for (published, buffer) in (*dec).second_pools.iter().zip(made) {
            published.store(buffer, Ordering::Release);
        }
        true
    }
}

/// Allocates a replacement, while the old mapping stays live. Called only on actual exhaustion,
/// under the pool lock.
///
/// # Safety
/// `dec` is live, and this pool of the set has never grown.
unsafe fn grow_pool(dec: *mut Av1Core, frame: i32, set: usize, kind: Kind, chunks: usize) -> bool {
    // SAFETY: the caller's contract. The allocator is shared with the recording and completion threads.
    unsafe {
        let _lock = (*dec).memory_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let old = &*backing(dec, kind, Place { set, grown: false });
        let name = CStr::from_ptr(old.name);
        let bytes = chunks * chunk_bytes(kind);
        let what = format!("pool {} grown for frame {frame}", name.to_string_lossy());
        if !fits_budget(dec, &what, bytes) {
            return false;
        }
        let memory = &mut *(*dec).memory;
        let device = com_ref::<_, NativeDevice>(&(*dec).compute.device);
        let new = memory.create_buffer(device, bytes, old.memtype, name, -1, false);
        if new.is_null() {
            return false;
        }
        if kind == Kind::Coefs {
            (*new).host_ptr.cast::<u8>().write_bytes(0, (*new).size);
        }
        #[cfg(all(feature = "wgpu", not(feature = "d3d12")))]
        super::core::buffer(new).enable_dirty_tracking();
        (*dec).grown_pools[set][kind as usize].store(new, Ordering::Release);
        log(
            false,
            &format!(
                "MEMORY {what}: {} to {chunks} chunks, {} to {bytes} bytes; {} device buffers, {} bytes with both \
                 backings live",
                old.size / chunk_bytes(kind),
                old.size,
                memory.device_count(),
                memory.device_bytes()
            ),
        );
        true
    }
}

/// Selects the GPU backing of the frame. Called after its last tile, before any recording.
///
/// # Safety
/// `td` is a frame of `dec` whose parse threads have stopped writing its pieces.
pub(crate) unsafe fn parsed(dec: *mut Av1Core, td: *mut av1_frame_thread_data, ok: bool) {
    // SAFETY: the frame owns its chunks until its fence (or failure). A copy touches only its chunks,
    // which no other frame can be writing or reading, even if the other frame is on the GPU.
    unsafe {
        let Some(pools) = (*dec).pools.as_deref() else {
            return;
        };
        let places = pools.finish_parse((*td).slot_index as usize, ok, |set, kind, first, chunks| {
            let bytes = chunk_bytes(kind);
            let old = (*backing(dec, kind, Place { set, grown: false })).host_ptr.cast::<u8>();
            let new = (*backing(dec, kind, Place { set, grown: true })).host_ptr.cast::<u8>();
            old.add(first * bytes).copy_to_nonoverlapping(new.add(first * bytes), chunks * bytes);
        });
        if ok {
            (*td).parse_buffers = Kind::ALL.map(|kind| backing(dec, kind, places[kind as usize]));
            #[cfg(all(feature = "wgpu", not(feature = "d3d12")))]
            pools.for_each_piece((*td).slot_index as usize, |kind, first, chunks| {
                let bytes = chunk_bytes(kind) as u64;
                let buf = (*td).parse_buffers[kind as usize];
                if !buf.is_null() {
                    super::core::buffer(buf).mark_dirty_range(first as u64 * bytes, chunks as u64 * bytes);
                }
            });
        }
    }
}

/// Returns a frame's pieces and retires any buffers that no frame can still use.
///
/// # Safety
/// `td`'s parse and GPU work are finished, or it failed and was never submitted.
pub(crate) unsafe fn release(dec: *mut Av1Core, td: &av1_frame_thread_data, submitted: bool) {
    // SAFETY: the caller's contract. Retiring is protected by the same pool lock as allocation and
    // selection of a backing, and can only happen when no parse thread or command list uses it.
    unsafe {
        let Some(pools) = (*dec).pools.as_deref() else {
            return;
        };
        pools.release_with(
            td.slot_index as usize,
            |kind, first, chunks, place| {
                // Normally the transform shader clears the coefficients it reads; on wgpu the CPU
                // shadow buffer does not see GPU writes, so clear the released chunks here too.
                if (!submitted || cfg!(feature = "wgpu")) && kind == Kind::Coefs {
                    let base = (*backing(dec, kind, place)).host_ptr.cast::<u8>();
                    let bytes = chunk_bytes(kind);
                    base.add(first * bytes).write_bytes(0, chunks * bytes);
                }
            },
            |kind, place| retire(dec, kind, place),
        );
    }
}

/// Gives a buffer of a pool back to the device.
///
/// # Safety
/// `dec` is live, and no frame uses the buffer any more or can come to use it: under the lock of the pools.
unsafe fn retire(dec: *mut Av1Core, kind: Kind, place: Place) {
    // SAFETY: the caller's contract.
    unsafe {
        let _lock = (*dec).memory_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let memory = &mut *(*dec).memory;
        let old = backing(dec, kind, place);
        let name = CStr::from_ptr((*old).name);
        memory.retire_buffer(old);
        log(
            false,
            &format!(
                "MEMORY pool {} {} backing released: {} device buffers, {} bytes",
                name.to_string_lossy(),
                if place.grown { "grown" } else { "initial" },
                memory.device_count(),
                memory.device_bytes()
            ),
        );
    }
}
