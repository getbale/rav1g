// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The portable `wgpu` backend of [`crate::gpu`].

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::future::Future;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Instant;

use super::{
    BufferState, Error, LayoutDesc, MemoryKind, MemorySegment, SemiPlanar, SemiPlanarSupport, TextureInfo,
    TextureSource, TextureState, VideoMemory,
};

// ---------------------------------------------------------------------------------------------------------
// Pointer-sized Arc handle helpers, matching the COM pointer slot convention of `crate::host::types`.
// ---------------------------------------------------------------------------------------------------------

macro_rules! arc_handle {
    ($name:ident, $inner:ty) => {
        #[repr(transparent)]
        pub struct $name(NonNull<$inner>);

        // SAFETY: the inner type is Send + Sync.
        unsafe impl Send for $name {}
        unsafe impl Sync for $name {}

        impl Clone for $name {
            fn clone(&self) -> Self {
                // SAFETY: `self.0` came from `Arc::into_raw` and is live.
                unsafe { Arc::increment_strong_count(self.0.as_ptr()) };
                Self(self.0)
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                // SAFETY: `self.0` came from `Arc::into_raw`.
                unsafe { drop(Arc::from_raw(self.0.as_ptr())) };
            }
        }

        impl std::ops::Deref for $name {
            type Target = $inner;
            fn deref(&self) -> &Self::Target {
                // SAFETY: `self.0` is live for `&self`.
                unsafe { self.0.as_ref() }
            }
        }

        #[allow(dead_code)]
        impl $name {
            fn from_arc(arc: Arc<$inner>) -> Self {
                let ptr = Arc::into_raw(arc).cast_mut();
                // SAFETY: `Arc::into_raw` is never null.
                Self(unsafe { NonNull::new_unchecked(ptr) })
            }

            pub fn into_raw(self) -> *mut c_void {
                let ptr = self.0.as_ptr().cast::<c_void>();
                std::mem::forget(self);
                ptr
            }

            pub fn as_raw(&self) -> *mut c_void {
                self.0.as_ptr().cast::<c_void>()
            }

            /// # Safety
            /// `raw` is null or came from `into_raw` / `as_raw` and lives for `'a`.
            pub unsafe fn from_raw_borrowed<'a>(raw: &'a *mut c_void) -> Option<&'a Self> {
                const { assert!(size_of::<Option<$name>>() == size_of::<*mut c_void>()) };
                // SAFETY: `Option<$name>` has the same layout as `*mut c_void`.
                unsafe { (*std::ptr::from_ref(raw).cast::<Option<Self>>()).as_ref() }
            }

            /// # Safety
            /// `raw` came from `into_raw` and is not used afterwards.
            pub unsafe fn from_raw(raw: *mut c_void) -> Self {
                // SAFETY: the caller's contract.
                Self(unsafe { NonNull::new_unchecked(raw.cast()) })
            }
        }
    };
}

/// A borrowed handle from a pointer-sized slot (`Option<T>` or `*mut c_void`).
///
/// # Safety
/// `slot` is null/None or holds a live `I` for `'a`.
pub unsafe fn com_ref<S, I>(slot: &S) -> Option<&I> {
    const { assert!(size_of::<S>() == size_of::<*mut c_void>() && size_of::<Option<I>>() == size_of::<*mut c_void>()) };
    // SAFETY: the slot is one pointer; the caller says it is null or a live `I`.
    unsafe { (*std::ptr::from_ref(slot).cast::<Option<I>>()).as_ref() }
}

/// Stores a raw handle into a null/None slot.
///
/// # Safety
/// `slot` is pointer-sized and currently null/None.
pub unsafe fn com_store<S>(slot: *mut S, raw: *mut c_void) {
    const { assert!(size_of::<S>() == size_of::<*mut c_void>()) };
    // SAFETY: the slot is one pointer (the caller's contract).
    unsafe { slot.cast::<*mut c_void>().write(raw) };
}

/// Releases an `Option<T>` handle slot and leaves it `None`.
///
/// # Safety
/// `slot` is an `Option<T>` slot whose `T` owns its reference.
pub unsafe fn com_release<T>(slot: *mut Option<T>) {
    const { assert!(size_of::<Option<T>>() == size_of::<*mut c_void>()) };
    // SAFETY: the caller's contract.
    unsafe {
        let _ = slot.replace(None);
    }
}

/// Marker trait for pointer-sized wrapped types.
///
/// # Safety
/// The type is `repr(transparent)` over one `NonNull`.
pub unsafe trait Wrapped {}

/// Borrows a wrapped type from a pointer-sized slot.
///
/// # Safety
/// `slot` is null/None or holds a live `T`.
pub unsafe fn wrapped_ref<S, T: Wrapped>(slot: &S) -> Option<&T> {
    const { assert!(size_of::<S>() == size_of::<*mut c_void>() && size_of::<Option<T>>() == size_of::<*mut c_void>()) };
    // SAFETY: the caller's contract.
    unsafe { (*std::ptr::from_ref(slot).cast::<Option<T>>()).as_ref() }
}

// ---------------------------------------------------------------------------------------------------------
// Minimal synchronous `block_on` for wgpu's adapter/device creation futures.
// ---------------------------------------------------------------------------------------------------------

fn block_on<F: Future>(fut: F) -> F::Output {
    fn clone_waker(data: *const ()) -> RawWaker {
        // SAFETY: `data` is an `Arc<Thread>` raw pointer; increment its refcount.
        unsafe { Arc::increment_strong_count(data.cast::<std::thread::Thread>()) };
        RawWaker::new(data, &VTABLE)
    }
    fn wake(data: *const ()) {
        // SAFETY: `data` is an `Arc<Thread>` raw pointer; consume one refcount.
        let thread = unsafe { Arc::from_raw(data.cast::<std::thread::Thread>()) };
        thread.unpark();
    }
    fn wake_by_ref(data: *const ()) {
        // SAFETY: `data` is an `Arc<Thread>` raw pointer; borrow it.
        let thread = unsafe { &*data.cast::<std::thread::Thread>() };
        thread.unpark();
    }
    fn drop_waker(data: *const ()) {
        // SAFETY: `data` is an `Arc<Thread>` raw pointer; consume one refcount.
        unsafe { drop(Arc::from_raw(data.cast::<std::thread::Thread>())) };
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_waker, wake, wake_by_ref, drop_waker);

    let thread = Arc::new(std::thread::current());
    let waker = unsafe { Waker::from_raw(RawWaker::new(Arc::into_raw(thread).cast(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => std::thread::park(),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Lightweight runtime counters for profiling `wgpu` overhead (uploads, encoding, waits, readbacks).
// ---------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct WgpuStats {
    pub upload_bytes: u64,
    pub upload_calls: u64,
    pub upload_ns: u64,
    pub encode_ns: u64,
    pub encode_inline_ns: u64,
    pub encode_prep_ns: u64,
    pub encode_pass_ns: u64,
    pub encode_finish_ns: u64,
    pub encode_submit_ns: u64,
    pub poll_ns: u64,
    pub readback_ns: u64,
    pub readback_bytes: u64,
    pub pipelines_created: u64,
    pub pipeline_compile_ns: u64,
    pub bind_groups_created: u64,
    pub dispatches: u64,
    pub passes: u64,
}

static STAT_UPLOAD_BYTES: AtomicU64 = AtomicU64::new(0);
static STAT_UPLOAD_CALLS: AtomicU64 = AtomicU64::new(0);
static STAT_UPLOAD_NS: AtomicU64 = AtomicU64::new(0);
static STAT_ENCODE_NS: AtomicU64 = AtomicU64::new(0);
static STAT_ENCODE_INLINE_NS: AtomicU64 = AtomicU64::new(0);
static STAT_ENCODE_PREP_NS: AtomicU64 = AtomicU64::new(0);
static STAT_ENCODE_PASS_NS: AtomicU64 = AtomicU64::new(0);
static STAT_ENCODE_FINISH_NS: AtomicU64 = AtomicU64::new(0);
static STAT_ENCODE_SUBMIT_NS: AtomicU64 = AtomicU64::new(0);
static STAT_POLL_NS: AtomicU64 = AtomicU64::new(0);
static STAT_READBACK_NS: AtomicU64 = AtomicU64::new(0);
static STAT_READBACK_BYTES: AtomicU64 = AtomicU64::new(0);
static STAT_PIPELINES_CREATED: AtomicU64 = AtomicU64::new(0);
static STAT_PIPELINE_COMPILE_NS: AtomicU64 = AtomicU64::new(0);
static STAT_BIND_GROUPS_CREATED: AtomicU64 = AtomicU64::new(0);
static STAT_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static STAT_PASSES: AtomicU64 = AtomicU64::new(0);
static NEXT_OBJECT_ID: AtomicU64 = AtomicU64::new(1);
static LAZY_PIPELINES: AtomicBool = AtomicBool::new(false);
static ENABLE_TIMESTAMPS: AtomicBool = AtomicBool::new(true);
static PREFER_F16: AtomicBool = AtomicBool::new(false);
static HAS_PASSTHROUGH: AtomicBool = AtomicBool::new(false);
static PIPELINE_CACHE_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static ADAPTER_SUMMARY: OnceLock<String> = OnceLock::new();

pub fn wgpu_prefer_f16() -> bool {
    PREFER_F16.load(Ordering::Relaxed)
}

pub fn wgpu_has_passthrough() -> bool {
    HAS_PASSTHROUGH.load(Ordering::Relaxed)
}

pub fn wgpu_set_lazy_pipelines(lazy: bool) {
    LAZY_PIPELINES.store(lazy, Ordering::Relaxed);
}

pub fn wgpu_set_timestamps(enable: bool) {
    ENABLE_TIMESTAMPS.store(enable, Ordering::Relaxed);
}

pub fn wgpu_set_pipeline_cache_path(path: Option<PathBuf>) {
    *PIPELINE_CACHE_PATH.lock().unwrap() = path;
}

pub fn wgpu_save_pipeline_cache(device: &NativeDevice, path: &Path) -> std::io::Result<usize> {
    let Some(cache) = device.pipeline_cache.as_ref() else {
        return Ok(0);
    };
    let Some(data) = cache.get_data() else {
        return Ok(0);
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &data)?;
    std::fs::rename(&tmp, path)?;
    Ok(data.len())
}

pub fn wgpu_stats_snapshot() -> WgpuStats {
    WgpuStats {
        upload_bytes: STAT_UPLOAD_BYTES.load(Ordering::Relaxed),
        upload_calls: STAT_UPLOAD_CALLS.load(Ordering::Relaxed),
        upload_ns: STAT_UPLOAD_NS.load(Ordering::Relaxed),
        encode_ns: STAT_ENCODE_NS.load(Ordering::Relaxed),
        encode_inline_ns: STAT_ENCODE_INLINE_NS.load(Ordering::Relaxed),
        encode_prep_ns: STAT_ENCODE_PREP_NS.load(Ordering::Relaxed),
        encode_pass_ns: STAT_ENCODE_PASS_NS.load(Ordering::Relaxed),
        encode_finish_ns: STAT_ENCODE_FINISH_NS.load(Ordering::Relaxed),
        encode_submit_ns: STAT_ENCODE_SUBMIT_NS.load(Ordering::Relaxed),
        poll_ns: STAT_POLL_NS.load(Ordering::Relaxed),
        readback_ns: STAT_READBACK_NS.load(Ordering::Relaxed),
        readback_bytes: STAT_READBACK_BYTES.load(Ordering::Relaxed),
        pipelines_created: STAT_PIPELINES_CREATED.load(Ordering::Relaxed),
        pipeline_compile_ns: STAT_PIPELINE_COMPILE_NS.load(Ordering::Relaxed),
        bind_groups_created: STAT_BIND_GROUPS_CREATED.load(Ordering::Relaxed),
        dispatches: STAT_DISPATCHES.load(Ordering::Relaxed),
        passes: STAT_PASSES.load(Ordering::Relaxed),
    }
}

pub fn wgpu_stats_reset() {
    STAT_UPLOAD_BYTES.store(0, Ordering::Relaxed);
    STAT_UPLOAD_CALLS.store(0, Ordering::Relaxed);
    STAT_UPLOAD_NS.store(0, Ordering::Relaxed);
    STAT_ENCODE_NS.store(0, Ordering::Relaxed);
    STAT_ENCODE_INLINE_NS.store(0, Ordering::Relaxed);
    STAT_ENCODE_PREP_NS.store(0, Ordering::Relaxed);
    STAT_ENCODE_PASS_NS.store(0, Ordering::Relaxed);
    STAT_ENCODE_FINISH_NS.store(0, Ordering::Relaxed);
    STAT_ENCODE_SUBMIT_NS.store(0, Ordering::Relaxed);
    STAT_POLL_NS.store(0, Ordering::Relaxed);
    STAT_READBACK_NS.store(0, Ordering::Relaxed);
    STAT_READBACK_BYTES.store(0, Ordering::Relaxed);
    STAT_PIPELINE_COMPILE_NS.store(0, Ordering::Relaxed);
    STAT_BIND_GROUPS_CREATED.store(0, Ordering::Relaxed);
    STAT_DISPATCHES.store(0, Ordering::Relaxed);
    STAT_PASSES.store(0, Ordering::Relaxed);
}

pub fn wgpu_adapter_summary() -> &'static str {
    ADAPTER_SUMMARY.get().map_or("unknown", String::as_str)
}

// ---------------------------------------------------------------------------------------------------------
// Core wgpu backend types.
// ---------------------------------------------------------------------------------------------------------

pub struct WgpuDevice {
    pub device: wgpu::Device,
    pub limits: wgpu::Limits,
    pub timestamps_enabled: bool,
    pub pipeline_cache: Option<wgpu::PipelineCache>,
}

pub struct WgpuQueue {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub timestamps_enabled: bool,
    state: Mutex<QueueState>,
}

const MAX_BG_BINDINGS: usize = 16;

#[derive(Clone, Copy, Eq)]
struct BindGroupKey {
    layout_id: u64,
    inline_gen: u64,
    len: u8,
    bindings: [(u32, u64, u64, u64); MAX_BG_BINDINGS],
}

impl PartialEq for BindGroupKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.layout_id == other.layout_id
            && self.inline_gen == other.inline_gen
            && self.len == other.len
            && self.bindings[..self.len as usize] == other.bindings[..other.len as usize]
    }
}

impl std::hash::Hash for BindGroupKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.layout_id.hash(state);
        self.inline_gen.hash(state);
        self.len.hash(state);
        self.bindings[..self.len as usize].hash(state);
    }
}

#[derive(Default)]
struct QueueState {
    last_submission: Option<wgpu::SubmissionIndex>,
    pending_readbacks: Arc<Mutex<Vec<NativeBuffer>>>,
    inline_buf: Option<(wgpu::Buffer, u64, u64)>,
    inline_gen: u64,
    bind_groups: HashMap<BindGroupKey, wgpu::BindGroup>,
}

pub struct WgpuLayout {
    pub id: u64,
    pub desc: LayoutDesc,
    pub bind_group_layout: wgpu::BindGroupLayout,
}

pub struct WgpuPipeline {
    device: wgpu::Device,
    pub layout: NativeLayout,
    pipeline_cache: Option<wgpu::PipelineCache>,
    source: Option<Box<[u8]>>,
    compiled: OnceLock<Option<wgpu::ComputePipeline>>,
}

/// Compact DXC's sparse Vulkan binding numbers (`t`: 0..31, `u`: 32..63, `b`: 64..95) to
/// match `wgpu-hal`'s gap-free `DescriptorSetLayout` numbering (`t_i -> i`, `u_j -> R+j`,
/// `b_k -> R+W+k`) when loading raw DXC SPIR-V via `create_shader_module_passthrough`.
fn remap_spirv_bindings(words: &mut [u32], read_buffers: u32, write_buffers: u32) {
    let mut i = 5;
    while i < words.len() {
        let header = words[i];
        let op = header & 0xffff;
        let count = (header >> 16) as usize;
        if count == 0 || i + count > words.len() {
            break;
        }
        // OpDecorate = 71, Decoration::Binding = 33
        if op == 71 && count >= 4 && words[i + 2] == 33 {
            let b = words[i + 3];
            words[i + 3] = if b < 32 {
                b
            } else if b < 64 {
                read_buffers + (b - 32)
            } else if b < 96 {
                read_buffers + write_buffers + (b - 64)
            } else {
                b
            };
        }
        i += count;
    }
}

impl WgpuPipeline {
    fn compile_now(
        device: &wgpu::Device,
        layout: &NativeLayout,
        cache: Option<&wgpu::PipelineCache>,
        src: &[u8],
        lazy: bool,
    ) -> Result<wgpu::ComputePipeline, Error> {
        let t0 = Instant::now();
        let is_spirv = src.len() >= 4 && src[..4] == [0x03, 0x02, 0x23, 0x07];
        // wgpu's default uncaptured error handler panics on the calling thread when a shader
        // or pipeline fails validation. Catch it per-thread (avoiding shared device error-scope
        // races across parallel rav1g-pipelines workers) and turn it into a clean Error.
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let module = if is_spirv {
                let mut words: Vec<u32> = src
                    .chunks_exact(4)
                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                remap_spirv_bindings(&mut words, layout.desc.read_buffers, layout.desc.write_buffers);
                // SAFETY: Raw DXC SPIR-V is used only for the 14 audited rolled inter shaders
                // (which have no variable integer division, no dynamic local arrays, and
                // thread-ID-only workgroup indexing) on Vulkan adapters with PASSTHROUGH_SHADERS
                // and hardware robustBufferAccess.
                unsafe {
                    device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
                        label: None,
                        spirv: Some(Cow::Owned(words)),
                        entry_points: Cow::Borrowed(&[wgpu::PassthroughShaderEntryPoint {
                            name: Cow::Borrowed("main"),
                            workgroup_size: (0, 0, 0),
                        }]),
                        dxil: None,
                        metallib: None,
                        msl: None,
                        hlsl: None,
                        glsl: None,
                        wgsl: None,
                    })
                }
            } else {
                let wgsl = std::str::from_utf8(src).expect("WGSL shader source must be valid UTF-8");
                // SAFETY: Storage and uniform buffers remain hardware-protected by Vulkan
                // robustBufferAccess (enabled by wgpu-hal). All WGSL shaders were audited for
                // workgroup arrays (46 shaders) and function-scope arrays (45 shaders, 128 arrays):
                // all dynamic writes use constant-bounded loop indices, all stream-derived table
                // indices are clamped in HLSL (block_type <= 21, tx_size <= 18, low_bits & 15,
                // SGR A2 <= 255), all workgroup indices are thread-ID/constant/host-bounded, and
                // all loops terminate. Integer division checks stay enabled (int_div_checks: true).
                unsafe {
                    device.create_shader_module_trusted(
                        wgpu::ShaderModuleDescriptor {
                            label: None,
                            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(wgsl)),
                        },
                        wgpu::ShaderRuntimeChecks {
                            bounds_checks: false,
                            force_loop_bounding: false,
                            ..wgpu::ShaderRuntimeChecks::checked()
                        },
                    )
                }
            };
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&layout.bind_group_layout)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: None,
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("main"),
                compilation_options: wgpu::PipelineCompilationOptions {
                    zero_initialize_workgroup_memory: false,
                    ..Default::default()
                },
                cache,
            })
        }));
        let pipeline = match built {
            Ok(pipeline) => pipeline,
            Err(_) => return Err(Error { step: "create_pipeline", code: -2147467259i32 }),
        };
        STAT_PIPELINES_CREATED.fetch_add(1, Ordering::Relaxed);
        if lazy {
            STAT_PIPELINE_COMPILE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        Ok(pipeline)
    }

    fn get_or_compile(&self) -> Option<&wgpu::ComputePipeline> {
        self.compiled
            .get_or_init(|| {
                let src = self.source.as_deref()?;
                Self::compile_now(&self.device, &self.layout, self.pipeline_cache.as_ref(), src, true).ok()
            })
            .as_ref()
    }
}

pub struct WgpuBuffer {
    pub id: u64,
    pub buffer: wgpu::Buffer,
    pub size: u64,
    pub kind: MemoryKind,
    #[allow(dead_code)]
    pub gpu_writable: bool,
    shadow: Option<NonNull<u8>>,
    shadow_len: usize,
    /// Optional dirty byte ranges `[start, end)` for partial uploads in `Queue::execute`.
    /// `None` means the buffer is not range-tracked and uploads its full `shadow_len`.
    dirty_ranges: Mutex<Option<Vec<(u64, u64)>>>,
}

// SAFETY: `shadow` is an owned heap allocation (`Box<[u8]>`) whose lifetime matches `WgpuBuffer`.
unsafe impl Send for WgpuBuffer {}
unsafe impl Sync for WgpuBuffer {}

impl Drop for WgpuBuffer {
    fn drop(&mut self) {
        if let Some(ptr) = self.shadow {
            // SAFETY: allocated with `Box::into_raw(vec![0u8; shadow_len].into_boxed_slice())`.
            unsafe {
                let slice = std::ptr::slice_from_raw_parts_mut(ptr.as_ptr(), self.shadow_len);
                drop(Box::from_raw(slice));
            }
        }
    }
}

pub struct WgpuCommandAllocator;

pub struct WgpuCommandList {
    device: wgpu::Device,
    limits: wgpu::Limits,
    inner: Mutex<CommandListInner>,
}

#[derive(Default)]
struct CommandListInner {
    cmds: Vec<RecordedCmd>,
}

#[derive(Clone)]
enum RecordedCmd {
    SetLayout(NativeLayout),
    SetPipeline(NativePipeline),
    BindRead { slot: u32, buffer: NativeBuffer, offset: u64 },
    BindWrite { slot: u32, buffer: NativeBuffer, offset: u64 },
    BindConstants { slot: u32, buffer: NativeBuffer, offset: u64 },
    SetInlineConstants { offset: u32, len: u8, words: [u32; 16] },
    Dispatch { x: u32, y: u32, z: u32 },
    CopyBuffer { dst: NativeBuffer, dst_offset: u64, src: NativeBuffer, src_offset: u64, size: u64 },
    WriteTimestamp { queries: TimestampQueries, index: u32 },
    ResolveTimestamps { queries: TimestampQueries, count: u32, readback: NativeBuffer },
}

pub struct WgpuFence {
    inner: Mutex<FenceState>,
}

#[derive(Default)]
struct FenceState {
    signaled_value: u64,
    wait: Option<PendingWait>,
}

#[derive(Clone)]
struct PendingWait {
    device: wgpu::Device,
    submission: Option<wgpu::SubmissionIndex>,
    readbacks: Arc<Mutex<Vec<NativeBuffer>>>,
}

pub struct WgpuEvent {
    pending: Mutex<Option<PendingWait>>,
}

pub struct WgpuTimestampQueries {
    query_set: wgpu::QuerySet,
    resolve_buf: wgpu::Buffer,
    count: u32,
    primed: AtomicBool,
}

pub struct WgpuReadback {
    buffer: NativeBuffer,
}

pub struct WgpuPlaneViews;

arc_handle!(NativeDevice, WgpuDevice);
arc_handle!(NativeQueue, WgpuQueue);
arc_handle!(NativeLayout, WgpuLayout);
arc_handle!(NativePipeline, WgpuPipeline);
arc_handle!(NativeFence, WgpuFence);
arc_handle!(NativeBuffer, WgpuBuffer);

pub type NativeResource = NativeBuffer;
pub type Layout = NativeLayout;
pub type Pipeline = NativePipeline;
pub type CommandQueue = NativeQueue;

#[repr(transparent)]
pub struct CommandAllocator(NonNull<WgpuCommandAllocator>);
unsafe impl Send for CommandAllocator {}
unsafe impl Sync for CommandAllocator {}
impl Drop for CommandAllocator {
    fn drop(&mut self) {
        unsafe { drop(Arc::from_raw(self.0.as_ptr())) };
    }
}
impl CommandAllocator {
    fn new() -> Self {
        let ptr = Arc::into_raw(Arc::new(WgpuCommandAllocator)).cast_mut();
        Self(unsafe { NonNull::new_unchecked(ptr) })
    }
    pub fn reset(&self) {}
    pub fn into_raw(self) -> *mut c_void {
        let ptr = self.0.as_ptr().cast::<c_void>();
        std::mem::forget(self);
        ptr
    }
}
unsafe impl Wrapped for CommandAllocator {}

arc_handle!(CommandList, WgpuCommandList);
unsafe impl Wrapped for CommandList {}

arc_handle!(Fence, WgpuFence);
unsafe impl Wrapped for Fence {}

arc_handle!(Event, WgpuEvent);
unsafe impl Wrapped for Event {}

arc_handle!(TimestampQueries, WgpuTimestampQueries);
unsafe impl Wrapped for TimestampQueries {}

arc_handle!(Readback, WgpuReadback);
unsafe impl Wrapped for Readback {}

arc_handle!(PlaneViews, WgpuPlaneViews);
unsafe impl Wrapped for PlaneViews {}

unsafe impl Wrapped for NativeQueue {}

impl Fence {
    pub fn set_event(&self, _value: u64, event: &Event) {
        let wait = self.inner.lock().unwrap().wait.take();
        *event.pending.lock().unwrap() = wait;
    }

    pub fn d3d12(&self) -> &NativeFence {
        // SAFETY: `Fence` and `NativeFence` are both `#[repr(transparent)]` over `NonNull<WgpuFence>`.
        unsafe { &*std::ptr::from_ref(self).cast::<NativeFence>() }
    }
}

impl Event {
    pub fn new() -> Result<Event, Error> {
        Ok(Event::from_arc(Arc::new(WgpuEvent { pending: Mutex::new(None) })))
    }

    /// # Safety
    /// `raw` is the handle of a live `Event` from `into_raw`.
    pub unsafe fn borrowed<P>(raw: &*mut P) -> &Event {
        // SAFETY: `Event` is `#[repr(transparent)]` over `NonNull<WgpuEvent>`.
        unsafe { &*std::ptr::from_ref(raw).cast::<Event>() }
    }

    pub fn wait(&self) {
        let Some(wait) = self.pending.lock().unwrap().take() else {
            return;
        };
        let t_poll = Instant::now();
        let poll_type = match &wait.submission {
            Some(index) => wgpu::PollType::Wait { submission_index: Some(index.clone()), timeout: None },
            None => wgpu::PollType::wait_indefinitely(),
        };
        let _ = wait.device.poll(poll_type.clone());
        STAT_POLL_NS.fetch_add(t_poll.elapsed().as_nanos() as u64, Ordering::Relaxed);

        // Deduplicate readback buffers and copy GPU results into their CPU shadows.
        // Hold the lock across map/copy/unmap so two threads (e.g. stage_buffers growth and the
        // completion thread) never map the same ReadBack buffer concurrently.
        let mut guard = wait.readbacks.lock().unwrap();
        if guard.is_empty() {
            return;
        }
        let t_rb = Instant::now();
        let mut seen = HashSet::new();
        let mut pending_maps = Vec::new();
        for buf in guard.drain(..) {
            if !seen.insert(buf.as_raw() as usize) {
                continue;
            }
            if buf.shadow.is_none() {
                continue;
            }
            let (tx, rx) = std::sync::mpsc::channel();
            buf.buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
            pending_maps.push((buf, rx));
        }
        if !pending_maps.is_empty() {
            // Poll only up to THIS frame's already-completed submission so we never stall on
            // the next frame in flight on the GPU queue.
            let _ = wait.device.poll(poll_type);
            for (buf, rx) in pending_maps {
                let Some(shadow_ptr) = buf.shadow else {
                    continue;
                };
                if let Ok(Ok(())) = rx.recv() {
                    let slice = buf.buffer.slice(..);
                    if let Ok(mapped) = slice.get_mapped_range() {
                        let copy_len = mapped.len().min(buf.shadow_len);
                        // SAFETY: `shadow_ptr` is valid for `buf.shadow_len` bytes and no other thread reads it
                        // while `Event::wait` is completing this frame's readback.
                        unsafe {
                            std::ptr::copy_nonoverlapping(mapped.as_ptr(), shadow_ptr.as_ptr(), copy_len);
                        }
                        STAT_READBACK_BYTES.fetch_add(copy_len as u64, Ordering::Relaxed);
                        drop(mapped);
                    }
                    buf.buffer.unmap();
                }
            }
        }
        STAT_READBACK_NS.fetch_add(t_rb.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// # Safety
    /// `raw` came from `Event::into_raw` and is not used afterwards.
    pub unsafe fn close(raw: *mut c_void) {
        if !raw.is_null() {
            // SAFETY: the caller's contract.
            drop(unsafe { Event::from_raw(raw) });
        }
    }
}

impl Readback {
    pub fn buffer(&self) -> BufferRef<'_> {
        BufferRef { inner: &self.buffer }
    }

    pub fn read<R>(&self, size: usize, read: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let ptr = self.buffer.shadow?;
        if size > self.buffer.shadow_len {
            return None;
        }
        // SAFETY: `ptr` is valid for `shadow_len` bytes.
        let slice = unsafe { std::slice::from_raw_parts(ptr.as_ptr(), size) };
        Some(read(slice))
    }
}

impl CommandList {
    pub fn reset(&self, _allocator: &CommandAllocator) -> Result<(), Error> {
        self.inner.lock().unwrap().cmds.clear();
        Ok(())
    }

    pub fn close_quietly(&self) {}

    pub fn close(&self) -> Result<(), Error> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------
// Device, OwnedDevice, Queue, Buffer, LayoutRef, PipelineRef, TextureRef, Commands
// ---------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Device<'a> {
    inner: &'a NativeDevice,
}

pub struct OwnedDevice {
    inner: NativeDevice,
}

impl OwnedDevice {
    pub fn device(&self) -> Device<'_> {
        Device { inner: &self.inner }
    }

    pub fn into_raw(self) -> *mut c_void {
        self.inner.into_raw()
    }
}

#[derive(Clone, Copy)]
pub struct Queue<'a> {
    inner: &'a NativeQueue,
}

impl<'a> Queue<'a> {
    pub fn new(queue: &'a NativeQueue) -> Queue<'a> {
        Queue { inner: queue }
    }

    pub fn execute(&self, list: &CommandList) {
        let cmds = std::mem::take(&mut list.inner.lock().unwrap().cmds);
        if cmds.is_empty() {
            return;
        }

        // 1. Flush all CPU-shadowed writable buffers referenced by this command list.
        let t_upload = Instant::now();
        let mut flushed = HashSet::new();
        for cmd in &cmds {
            let buf = match cmd {
                RecordedCmd::BindRead { buffer, .. }
                | RecordedCmd::BindWrite { buffer, .. }
                | RecordedCmd::BindConstants { buffer, .. } => Some(buffer),
                RecordedCmd::CopyBuffer { src, .. } => Some(src),
                _ => None,
            };
            if let Some(buf) = buf {
                if !matches!(buf.kind, MemoryKind::DeviceUpload | MemoryKind::HostRw | MemoryKind::UploadUav) {
                    continue;
                }
                if !flushed.insert(buf.as_raw() as usize) {
                    continue;
                }
                if let Some(shadow) = buf.shadow {
                    let mut dirty_guard = buf.dirty_ranges.lock().unwrap();
                    match dirty_guard.as_mut() {
                        Some(ranges) => {
                            if !ranges.is_empty() {
                                ranges.sort_unstable_by_key(|&(s, _)| s);
                                let mut coalesced: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
                                for (s, e) in ranges.drain(..) {
                                    if s >= e {
                                        continue;
                                    }
                                    if let Some(last) = coalesced.last_mut()
                                        && s <= last.1 + 4096
                                    {
                                        last.1 = last.1.max(e);
                                    } else {
                                        coalesced.push((s, e));
                                    }
                                }
                                drop(dirty_guard);
                                for (s, e) in coalesced {
                                    let s_usize = s as usize;
                                    let e_usize = (e as usize).min(buf.shadow_len);
                                    if s_usize < e_usize {
                                        // SAFETY: `shadow` is valid for `buf.shadow_len` bytes.
                                        let data = unsafe {
                                            std::slice::from_raw_parts(shadow.as_ptr().add(s_usize), e_usize - s_usize)
                                        };
                                        self.inner.queue.write_buffer(&buf.buffer, s, data);
                                        STAT_UPLOAD_BYTES.fetch_add(data.len() as u64, Ordering::Relaxed);
                                        STAT_UPLOAD_CALLS.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        None => {
                            drop(dirty_guard);
                            // SAFETY: `shadow` is valid for `buf.shadow_len` bytes (a multiple of 16).
                            let data = unsafe { std::slice::from_raw_parts(shadow.as_ptr(), buf.shadow_len) };
                            self.inner.queue.write_buffer(&buf.buffer, 0, data);
                            STAT_UPLOAD_BYTES.fetch_add(data.len() as u64, Ordering::Relaxed);
                            STAT_UPLOAD_CALLS.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        STAT_UPLOAD_NS.fetch_add(t_upload.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let t_encode = Instant::now();

        // 2. Gather inline constants for all dispatches into one uniform buffer.
        let align = list.limits.min_uniform_buffer_offset_alignment.max(256) as usize;
        let mut inline_bytes: Vec<u8> = Vec::new();
        let mut dispatch_inline_offsets: Vec<Option<u64>> = Vec::new();
        let mut cur_layout: Option<&NativeLayout> = None;
        let mut inline_words = [0u32; 64];
        for cmd in &cmds {
            match cmd {
                RecordedCmd::SetLayout(layout) => {
                    cur_layout = Some(layout);
                }
                RecordedCmd::SetPipeline(pipeline) => {
                    cur_layout = Some(&pipeline.layout);
                }
                RecordedCmd::SetInlineConstants { offset, len, words } => {
                    let off = *offset as usize;
                    let n = *len as usize;
                    if off + n <= inline_words.len() {
                        inline_words[off..off + n].copy_from_slice(&words[..n]);
                    }
                }
                RecordedCmd::Dispatch { x, y, z } => {
                    if *x == 0 || *y == 0 || *z == 0 {
                        dispatch_inline_offsets.push(None);
                        continue;
                    }
                    let count = cur_layout.map_or(0, |l| l.desc.inline_constants as usize);
                    if count > 0 {
                        let byte_off = inline_bytes.len();
                        let padded_len = ((count * 4).max(16) + align - 1) & !(align - 1);
                        inline_bytes.resize(byte_off + padded_len, 0);
                        for (i, &w) in inline_words[..count].iter().enumerate() {
                            inline_bytes[byte_off + i * 4..byte_off + (i + 1) * 4]
                                .copy_from_slice(&w.to_le_bytes());
                        }
                        dispatch_inline_offsets.push(Some(byte_off as u64));
                    } else {
                        dispatch_inline_offsets.push(None);
                    }
                }
                _ => {}
            }
        }

        let (inline_buf, inline_gen) = if !inline_bytes.is_empty() {
            let need = inline_bytes.len() as u64;
            let mut state = self.inner.state.lock().unwrap();
            let reuse = match &state.inline_buf {
                Some((buf, cap, generation)) if *cap >= need => Some((buf.clone(), *generation)),
                _ => None,
            };
            let (buf, generation) = match reuse {
                Some(pair) => pair,
                None => {
                    let cap = need.next_power_of_two().max(64 * 1024);
                    let b = list.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("inline_constants"),
                        size: cap,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    state.inline_gen += 1;
                    let generation = state.inline_gen;
                    state.inline_buf = Some((b.clone(), cap, generation));
                    state.bind_groups.clear();
                    (b, generation)
                }
            };
            drop(state);
            self.inner.queue.write_buffer(&buf, 0, &inline_bytes);
            (Some(buf), generation)
        } else {
            (None, 0)
        };
        STAT_ENCODE_INLINE_NS.fetch_add(t_encode.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let t_prep_start = Instant::now();
        let mut pass_ns: u64 = 0;

        // 3. Encode commands into a wgpu::CommandEncoder.
        // WebGPU / wgpu synchronizes storage buffer accesses per-dispatch inside a single
        // ComputePass (every dispatch has its own usage scope and emits barriers before it),
        // so WriteBarrier does not need to end and restart the ComputePass. Keeping all
        // dispatches in one pass avoids closing/reopening a Vulkan VkCommandBuffer per barrier.
        enum PendingOp {
            Dispatch {
                pipeline: NativePipeline,
                bind_group: wgpu::BindGroup,
                inline_offset: Option<u32>,
                x: u32,
                y: u32,
                z: u32,
            },
            WriteTimestamp {
                queries: TimestampQueries,
                index: u32,
            },
        }
        let mut flush_pass = |encoder: &mut wgpu::CommandEncoder, ops: &mut Vec<PendingOp>| {
            if ops.is_empty() {
                return;
            }
            let t_pass = Instant::now();
            STAT_PASSES.fetch_add(1, Ordering::Relaxed);
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            let mut last_pipeline: usize = 0;
            let mut dispatch_count: u64 = 0;
            for op in ops.drain(..) {
                match op {
                    PendingOp::Dispatch { pipeline, bind_group, inline_offset, x, y, z } => {
                        dispatch_count += 1;
                        if let Some(compute_pipeline) = pipeline.get_or_compile() {
                            let p_ptr = std::ptr::from_ref(compute_pipeline) as usize;
                            if p_ptr != last_pipeline {
                                pass.set_pipeline(compute_pipeline);
                                last_pipeline = p_ptr;
                            }
                            if let Some(off) = inline_offset {
                                pass.set_bind_group(0, &bind_group, &[off]);
                            } else {
                                pass.set_bind_group(0, &bind_group, &[]);
                            }
                            pass.dispatch_workgroups(x, y, z);
                        }
                    }
                    PendingOp::WriteTimestamp { queries, index } => {
                        pass.write_timestamp(&queries.query_set, index);
                    }
                }
            }
            STAT_DISPATCHES.fetch_add(dispatch_count, Ordering::Relaxed);
            drop(pass);
            pass_ns += t_pass.elapsed().as_nanos() as u64;
        };

        let mut encoder = list.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let mut read_slots: [Option<(NativeBuffer, u64)>; 32] = std::array::from_fn(|_| None);
        let mut write_slots: [Option<(NativeBuffer, u64)>; 32] = std::array::from_fn(|_| None);
        let mut const_slots: [Option<(NativeBuffer, u64)>; 32] = std::array::from_fn(|_| None);
        let mut active_layout: Option<NativeLayout> = None;
        let mut active_pipeline: Option<NativePipeline> = None;
        let mut dispatch_idx = 0usize;
        let mut readbacks: Vec<NativeBuffer> = Vec::new();
        let mut pending_ops: Vec<PendingOp> = Vec::with_capacity(128);
        let mut last_bg: Option<(BindGroupKey, wgpu::BindGroup)> = None;
        let max_ubo = list.limits.max_uniform_buffer_binding_size as u64;
        let ts_in_passes = list.device.features().contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES);

        for cmd in cmds {
            match cmd {
                RecordedCmd::SetLayout(layout) => {
                    active_layout = Some(layout);
                }
                RecordedCmd::SetPipeline(pipeline) => {
                    active_layout = Some(pipeline.layout.clone());
                    active_pipeline = Some(pipeline);
                }
                RecordedCmd::BindRead { slot, buffer, offset } => {
                    let desc = active_layout.as_ref().map(|l| l.desc);
                    let idx = slot as usize;
                    if desc.is_none_or(|d| slot < d.read_buffers) && idx < 32 {
                        read_slots[idx] = Some((buffer, offset));
                    }
                }
                RecordedCmd::BindWrite { slot, buffer, offset } => {
                    if let Some(layout) = &active_layout {
                        let idx = slot.saturating_sub(layout.desc.read_buffers) as usize;
                        if idx < 32 {
                            write_slots[idx] = Some((buffer, offset));
                        }
                    }
                }
                RecordedCmd::BindConstants { slot, buffer, offset } => {
                    if let Some(layout) = &active_layout {
                        let base = layout.desc.read_buffers + layout.desc.write_buffers;
                        let idx = slot.saturating_sub(base) as usize;
                        if idx < 32 {
                            const_slots[idx] = Some((buffer, offset));
                        }
                    }
                }
                RecordedCmd::SetInlineConstants { .. } => {}
                RecordedCmd::Dispatch { x, y, z } => {
                    let inline_off = dispatch_inline_offsets[dispatch_idx];
                    dispatch_idx += 1;
                    if x == 0 || y == 0 || z == 0 {
                        continue;
                    }
                    let (Some(layout), Some(pipeline)) = (&active_layout, &active_pipeline) else {
                        continue;
                    };
                    if pipeline.source.is_none() {
                        continue;
                    }

                    let mut key_bindings = [(0u32, 0u64, 0u64, 0u64); MAX_BG_BINDINGS];
                    let mut key_len = 0usize;
                    for i in 0..layout.desc.read_buffers {
                        if let Some((buf, off)) = &read_slots[i as usize] {
                            if key_len < MAX_BG_BINDINGS {
                                key_bindings[key_len] = (i, buf.id, *off, 0);
                                key_len += 1;
                            }
                        }
                    }
                    for i in 0..layout.desc.write_buffers {
                        if let Some((buf, off)) = &write_slots[i as usize] {
                            if key_len < MAX_BG_BINDINGS {
                                key_bindings[key_len] = (32 + i, buf.id, *off, 0);
                                key_len += 1;
                            }
                        }
                    }
                    for i in 0..layout.desc.constant_blocks {
                        if let Some((buf, off)) = &const_slots[i as usize] {
                            let avail = buf.size.saturating_sub(*off).min(max_ubo).max(16);
                            if key_len < MAX_BG_BINDINGS {
                                key_bindings[key_len] = (64 + i, buf.id, *off, avail);
                                key_len += 1;
                            }
                        }
                    }
                    let has_inline = layout.desc.inline_constants > 0 && inline_buf.is_some() && inline_off.is_some();
                    let bg_key = BindGroupKey {
                        layout_id: layout.id,
                        inline_gen: if has_inline { inline_gen } else { 0 },
                        len: key_len as u8,
                        bindings: key_bindings,
                    };

                    let bind_group = if let Some((last_key, last_val)) = &last_bg
                        && *last_key == bg_key
                    {
                        last_val.clone()
                    } else {
                        let state = self.inner.state.lock().unwrap();
                        let bg = if let Some(cached) = state.bind_groups.get(&bg_key) {
                            cached.clone()
                        } else {
                            drop(state);
                            let mut entries: Vec<wgpu::BindGroupEntry<'_>> = Vec::with_capacity(key_len + 1);
                            for i in 0..layout.desc.read_buffers {
                                if let Some((buf, off)) = &read_slots[i as usize] {
                                    entries.push(wgpu::BindGroupEntry {
                                        binding: i,
                                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                            buffer: &buf.buffer,
                                            offset: *off,
                                            size: None,
                                        }),
                                    });
                                }
                            }
                            for i in 0..layout.desc.write_buffers {
                                if let Some((buf, off)) = &write_slots[i as usize] {
                                    entries.push(wgpu::BindGroupEntry {
                                        binding: 32 + i,
                                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                            buffer: &buf.buffer,
                                            offset: *off,
                                            size: None,
                                        }),
                                    });
                                }
                            }
                            for i in 0..layout.desc.constant_blocks {
                                if let Some((buf, off)) = &const_slots[i as usize] {
                                    let avail = buf.size.saturating_sub(*off).min(max_ubo).max(16);
                                    entries.push(wgpu::BindGroupEntry {
                                        binding: 64 + i,
                                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                            buffer: &buf.buffer,
                                            offset: *off,
                                            size: NonZeroU64::new(avail),
                                        }),
                                    });
                                }
                            }
                            if has_inline && let Some(ibuf) = &inline_buf {
                                let len = (((layout.desc.inline_constants as u64) * 4).max(16) + 15) & !15;
                                entries.push(wgpu::BindGroupEntry {
                                    binding: 64 + layout.desc.constant_blocks,
                                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                        buffer: ibuf,
                                        offset: 0,
                                        size: NonZeroU64::new(len),
                                    }),
                                });
                            }

                            let bg = list.device.create_bind_group(&wgpu::BindGroupDescriptor {
                                label: None,
                                layout: &layout.bind_group_layout,
                                entries: &entries,
                            });
                            STAT_BIND_GROUPS_CREATED.fetch_add(1, Ordering::Relaxed);
                            let mut state = self.inner.state.lock().unwrap();
                            if state.bind_groups.len() >= 4096 {
                                state.bind_groups.clear();
                            }
                            state.bind_groups.insert(bg_key, bg.clone());
                            bg
                        };
                        last_bg = Some((bg_key, bg.clone()));
                        bg
                    };

                    pending_ops.push(PendingOp::Dispatch {
                        pipeline: pipeline.clone(),
                        bind_group,
                        inline_offset: if has_inline { inline_off.map(|o| o as u32) } else { None },
                        x,
                        y,
                        z,
                    });
                }
                RecordedCmd::CopyBuffer { dst, dst_offset, src, src_offset, size } => {
                    flush_pass(&mut encoder, &mut pending_ops);
                    if size > 0 {
                        encoder.copy_buffer_to_buffer(&src.buffer, src_offset, &dst.buffer, dst_offset, size);
                    }
                    if dst.kind == MemoryKind::ReadBack {
                        readbacks.push(dst);
                    }
                }
                RecordedCmd::WriteTimestamp { queries, index } => {
                    // Prime a newly created QuerySet once in a prior submission so drivers that
                    // lazily initialize VkQueryPool memory (e.g. Mali Vulkan on short output-only
                    // command buffers) never resolve stale bytes on the first use.
                    if !queries.primed.swap(true, Ordering::AcqRel) {
                        let mut prime =
                            list.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
                        for i in 0..queries.count {
                            prime.write_timestamp(&queries.query_set, i);
                        }
                        prime.resolve_query_set(&queries.query_set, 0..queries.count, &queries.resolve_buf, 0);
                        self.inner.queue.submit(std::iter::once(prime.finish()));
                    }
                    if index < queries.count {
                        if ts_in_passes && !pending_ops.is_empty() {
                            pending_ops.push(PendingOp::WriteTimestamp { queries, index });
                        } else {
                            flush_pass(&mut encoder, &mut pending_ops);
                            encoder.write_timestamp(&queries.query_set, index);
                        }
                    }
                }
                RecordedCmd::ResolveTimestamps { queries, count, readback } => {
                    flush_pass(&mut encoder, &mut pending_ops);
                    let n = count.min(queries.count);
                    if n > 0 {
                        encoder.resolve_query_set(&queries.query_set, 0..n, &queries.resolve_buf, 0);
                        encoder.copy_buffer_to_buffer(&queries.resolve_buf, 0, &readback.buffer, 0, (n as u64) * 8);
                        readbacks.push(readback);
                    }
                }
            }
        }
        flush_pass(&mut encoder, &mut pending_ops);
        let prep_total_ns = t_prep_start.elapsed().as_nanos() as u64;
        STAT_ENCODE_PASS_NS.fetch_add(pass_ns, Ordering::Relaxed);
        STAT_ENCODE_PREP_NS.fetch_add(prep_total_ns.saturating_sub(pass_ns), Ordering::Relaxed);

        let t_finish = Instant::now();
        let cmd_buf = encoder.finish();
        STAT_ENCODE_FINISH_NS.fetch_add(t_finish.elapsed().as_nanos() as u64, Ordering::Relaxed);

        let t_submit = Instant::now();
        let sub = self.inner.queue.submit(std::iter::once(cmd_buf));
        STAT_ENCODE_SUBMIT_NS.fetch_add(t_submit.elapsed().as_nanos() as u64, Ordering::Relaxed);
        STAT_ENCODE_NS.fetch_add(t_encode.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let mut state = self.inner.state.lock().unwrap();
        state.last_submission = sub;
        state.pending_readbacks = Arc::new(Mutex::new(readbacks));
    }

    pub fn signal(&self, fence: &Fence, value: u64) {
        let qstate = self.inner.state.lock().unwrap();
        let submission = qstate.last_submission.clone();
        let readbacks = Arc::clone(&qstate.pending_readbacks);
        drop(qstate);

        let mut fstate = fence.inner.lock().unwrap();
        fstate.signaled_value = value;
        fstate.wait = Some(PendingWait { device: self.inner.device.clone(), submission, readbacks });
    }

    pub fn timestamp_frequency(&self) -> Option<u64> {
        if !self.inner.timestamps_enabled {
            return None;
        }
        let period_ns = self.inner.queue.get_timestamp_period() as f64;
        if period_ns <= 0.0 || !period_ns.is_finite() {
            return None;
        }
        Some((1e9 / period_ns).round() as u64)
    }
}

pub struct Upload<'a> {
    pub dst: BufferRef<'a>,
    pub size: usize,
    pub fill: &'a mut dyn FnMut(&mut [u8]),
}

#[derive(Clone, Copy)]
pub struct LayoutRef<'a> {
    inner: &'a NativeLayout,
}

impl<'a> LayoutRef<'a> {
    /// # Safety
    /// `signature` is `Option<NativeLayout>` that lives for `'a`.
    pub unsafe fn from_com<L>(signature: &'a L) -> Option<LayoutRef<'a>> {
        // SAFETY: the caller's contract.
        unsafe { com_ref::<L, NativeLayout>(signature) }.map(|inner| LayoutRef { inner })
    }
}

#[derive(Clone, Copy)]
pub struct PipelineRef<'a> {
    inner: &'a NativePipeline,
}

impl<'a> PipelineRef<'a> {
    /// # Safety
    /// `state` is `Option<NativePipeline>` that lives for `'a`.
    pub unsafe fn from_com<S, L>(state: &'a S, _signature: &'a L) -> Option<PipelineRef<'a>> {
        // SAFETY: the caller's contract.
        unsafe { com_ref::<S, NativePipeline>(state) }.map(|inner| PipelineRef { inner })
    }

    pub fn layout(&self) -> LayoutRef<'a> {
        LayoutRef { inner: &self.inner.layout }
    }
}

#[derive(Clone, Copy)]
pub struct TextureRef<'a> {
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> TextureRef<'a> {
    /// # Safety
    /// Never returns `Some` on `wgpu` (portable buffer output path is used).
    pub unsafe fn from_raw<P>(_raw: &'a *mut P) -> Option<TextureRef<'a>> {
        None
    }

    pub fn info(&self) -> TextureInfo {
        TextureInfo { semi_planar: None, width: 0, height: 0, shader_writes: false }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BufferLocation {
    buffer: *const WgpuBuffer,
    offset: u64,
}

// SAFETY: `BufferLocation` is an immutable address-like handle used only while the buffer is alive.
unsafe impl Send for BufferLocation {}
unsafe impl Sync for BufferLocation {}

impl BufferLocation {
    pub fn offset(self, bytes: u64) -> BufferLocation {
        BufferLocation { buffer: self.buffer, offset: self.offset + bytes }
    }
}

pub struct Buffer {
    inner: NativeBuffer,
}

impl Buffer {
    pub fn mapped(&self) -> Option<NonNull<u8>> {
        self.inner.shadow
    }

    pub fn into_raw(self) -> *mut c_void {
        self.inner.into_raw()
    }
}

#[derive(Clone, Copy)]
pub struct BufferRef<'a> {
    inner: &'a NativeBuffer,
}

impl<'a> BufferRef<'a> {
    /// # Safety
    /// `raw` points to a `*mut c_void` from `Buffer::into_raw` that lives for `'a`.
    pub unsafe fn from_raw<P>(raw: &'a *mut P) -> Option<BufferRef<'a>> {
        // SAFETY: the caller's contract.
        unsafe { com_ref::<*mut P, NativeBuffer>(raw) }.map(|inner| BufferRef { inner })
    }

    #[inline]
    pub fn location(&self) -> BufferLocation {
        BufferLocation { buffer: std::ptr::from_ref::<WgpuBuffer>(&**self.inner), offset: 0 }
    }

    pub fn unmap(&self) {}

    /// Opts this buffer into partial dirty-range uploads in `Queue::execute`.
    pub fn enable_dirty_tracking(&self) {
        let mut guard = self.inner.dirty_ranges.lock().unwrap();
        if guard.is_none() {
            *guard = Some(Vec::new());
        }
    }

    /// Records `[offset, offset + len)` (4-byte aligned) as modified in the CPU shadow.
    pub fn mark_dirty_range(&self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let max_len = self.inner.shadow_len as u64;
        let start = (offset & !3).min(max_len);
        let end = ((offset.saturating_add(len).saturating_add(3)) & !3).min(max_len);
        if start >= end {
            return;
        }
        let mut guard = self.inner.dirty_ranges.lock().unwrap();
        guard.get_or_insert_with(Vec::new).push((start, end));
    }

    /// # Safety
    /// `raw` came from `Buffer::into_raw` and is not used afterwards.
    pub unsafe fn release(raw: *mut c_void) {
        if !raw.is_null() {
            // SAFETY: the caller's contract.
            drop(unsafe { NativeBuffer::from_raw(raw) });
        }
    }
}

pub trait InlineConstant: Copy {}
impl InlineConstant for i32 {}
impl InlineConstant for u32 {}

#[derive(Clone, Copy)]
pub struct Commands<'a> {
    list: &'a WgpuCommandList,
}

/// Maximum thread groups per dispatch dimension (matches `D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION`).
pub const MAX_GROUPS: u32 = 65535;

impl<'a> Commands<'a> {
    pub fn new(list: &'a CommandList) -> Commands<'a> {
        Commands { list }
    }

    fn push(&self, cmd: RecordedCmd) {
        self.list.inner.lock().unwrap().cmds.push(cmd);
    }

    #[inline]
    pub fn set_layout(&self, layout: LayoutRef<'_>) {
        self.push(RecordedCmd::SetLayout(layout.inner.clone()));
    }

    #[inline]
    pub fn set_pipeline(&self, pipeline: PipelineRef<'_>) {
        self.push(RecordedCmd::SetPipeline(pipeline.inner.clone()));
    }

    fn clone_loc_buffer(loc: BufferLocation) -> NativeBuffer {
        // SAFETY: `loc.buffer` points inside a live `Arc<WgpuBuffer>`.
        unsafe {
            Arc::increment_strong_count(loc.buffer);
            NativeBuffer(NonNull::new_unchecked(loc.buffer.cast_mut()))
        }
    }

    #[inline]
    pub fn bind_read(&self, slot: u32, location: BufferLocation) {
        self.push(RecordedCmd::BindRead { slot, buffer: Self::clone_loc_buffer(location), offset: location.offset });
    }

    #[inline]
    pub fn bind_write(&self, slot: u32, location: BufferLocation) {
        self.push(RecordedCmd::BindWrite { slot, buffer: Self::clone_loc_buffer(location), offset: location.offset });
    }

    #[inline]
    pub fn bind_constants(&self, slot: u32, location: BufferLocation) {
        self.push(RecordedCmd::BindConstants {
            slot,
            buffer: Self::clone_loc_buffer(location),
            offset: location.offset,
        });
    }

    #[inline]
    pub fn set_inline_constants<T: InlineConstant>(&self, _slot: u32, values: &[T], offset: u32) {
        const { assert!(size_of::<T>() == 4) };
        for (chunk_idx, chunk) in values.chunks(16).enumerate() {
            let mut words = [0u32; 16];
            for (dst, v) in words[..chunk.len()].iter_mut().zip(chunk.iter()) {
                *dst = unsafe { std::ptr::from_ref(v).cast::<u32>().read_unaligned() };
            }
            self.push(RecordedCmd::SetInlineConstants {
                offset: offset + (chunk_idx as u32) * 16,
                len: chunk.len() as u8,
                words,
            });
        }
    }

    #[inline]
    pub fn dispatch(&self, x: u32, y: u32, z: u32) {
        self.push(RecordedCmd::Dispatch { x, y, z });
    }

    #[inline]
    pub fn write_barrier(&self, _buffer: BufferRef<'_>) {}

    #[inline]
    pub fn write_barrier2(&self, _first: BufferRef<'_>, _second: BufferRef<'_>) {}

    #[inline]
    pub fn transition(&self, _buffer: BufferRef<'_>, _before: BufferState, _after: BufferState) {}

    #[inline]
    pub fn copy_buffer(&self, dst: BufferRef<'_>, dst_offset: u64, src: BufferRef<'_>, src_offset: u64, size: u64) {
        self.push(RecordedCmd::CopyBuffer {
            dst: dst.inner.clone(),
            dst_offset,
            src: src.inner.clone(),
            src_offset,
            size,
        });
    }

    pub fn bind_write_planes(&self, _slot: u32, _device: Device<'_>, _views: &PlaneViews, _pair: u32) {}

    pub fn transition_texture(&self, _texture: TextureRef<'_>, _before: TextureState, _after: TextureState) {}

    #[inline]
    pub fn copy_buffer_to_texture(&self, _texture: TextureRef<'_>, _src: BufferRef<'_>, _source: &TextureSource) {}

    #[inline]
    pub fn timestamp(&self, queries: &TimestampQueries, index: u32) {
        self.push(RecordedCmd::WriteTimestamp { queries: queries.clone(), index });
    }

    pub fn resolve_timestamps(&self, queries: &TimestampQueries, count: u32, readback: &Readback) {
        self.push(RecordedCmd::ResolveTimestamps {
            queries: queries.clone(),
            count,
            readback: readback.buffer.clone(),
        });
    }
}

impl PlaneViews {
    pub const PAIRS: u32 = 32;
}

impl<'a> Device<'a> {
    pub fn new(device: &'a NativeDevice) -> Device<'a> {
        Device { inner: device }
    }

    #[allow(dead_code)]
    pub fn supports_shader_model_6_0(&self) -> Result<bool, Error> {
        Ok(true)
    }

    pub fn heap_name(kind: MemoryKind) -> &'static str {
        ["DEFAULT", "UPLOAD", "HOST_RW", "READBACK", "DEFAULT_CONST", "UPLOAD_UAV"][kind as usize]
    }

    pub fn create_buffer(&self, size: u64, kind: MemoryKind, gpu_writable: bool) -> Result<Buffer, Error> {
        let aligned = (size.max(16) + 15) & !15;
        let usage = match kind {
            MemoryKind::ReadBack => wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            _ => {
                wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::UNIFORM
            }
        };
        let buffer = self.inner.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: aligned,
            usage,
            mapped_at_creation: false,
        });
        let (shadow, shadow_len) = if kind.is_mapped() {
            let len = aligned as usize;
            let boxed = vec![0u8; len].into_boxed_slice();
            let raw = Box::into_raw(boxed) as *mut u8;
            (NonNull::new(raw), len)
        } else {
            (None, 0)
        };
        Ok(Buffer {
            inner: NativeBuffer::from_arc(Arc::new(WgpuBuffer {
                id: NEXT_OBJECT_ID.fetch_add(1, Ordering::Relaxed),
                buffer,
                size: aligned,
                kind,
                gpu_writable,
                shadow,
                shadow_len,
                dirty_ranges: Mutex::new(None),
            })),
        })
    }

    pub fn owned(self) -> OwnedDevice {
        OwnedDevice { inner: self.inner.clone() }
    }

    pub fn double_precision_shader_ops(&self) -> Option<bool> {
        Some(false)
    }

    pub fn create_layout(&self, desc: LayoutDesc) -> Result<Layout, Error> {
        let mut entries: Vec<wgpu::BindGroupLayoutEntry> = Vec::new();
        let entry = |binding: u32, ty: wgpu::BindingType| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty,
            count: None,
        };
        for i in 0..desc.read_buffers {
            entries.push(entry(
                i,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            ));
        }
        for i in 0..desc.write_buffers {
            entries.push(entry(
                32 + i,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            ));
        }
        for i in 0..desc.constant_blocks {
            entries.push(entry(
                64 + i,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            ));
        }
        if desc.inline_constants > 0 {
            entries.push(entry(
                64 + desc.constant_blocks,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: None,
                },
            ));
        }
        // When `write_planes > 0`, `semi_planar_support` returns false so `_sp_tex` shaders are never
        // dispatched; keep the bind group layout valid without requiring read-write storage texture features.
        let bind_group_layout = self.inner.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &entries,
        });
        let id = NEXT_OBJECT_ID.fetch_add(1, Ordering::Relaxed);
        Ok(NativeLayout::from_arc(Arc::new(WgpuLayout { id, desc, bind_group_layout })))
    }

    pub fn create_pipeline(&self, layout: &Layout, bytecode: &[u8]) -> Result<Pipeline, Error> {
        if layout.desc.write_planes > 0 {
            let compiled = OnceLock::new();
            let _ = compiled.set(None);
            return Ok(NativePipeline::from_arc(Arc::new(WgpuPipeline {
                device: self.inner.device.clone(),
                layout: layout.clone(),
                pipeline_cache: self.inner.pipeline_cache.clone(),
                source: None,
                compiled,
            })));
        }
        let is_spirv = bytecode.len() >= 4 && bytecode[..4] == [0x03, 0x02, 0x23, 0x07];
        if !is_spirv && std::str::from_utf8(bytecode).is_err() {
            return Err(Error { step: "wgsl_utf8", code: -1 });
        }
        let compiled = OnceLock::new();
        if !LAZY_PIPELINES.load(Ordering::Relaxed) {
            let p =
                WgpuPipeline::compile_now(&self.inner.device, layout, self.inner.pipeline_cache.as_ref(), bytecode, false)?;
            let _ = compiled.set(Some(p));
            return Ok(NativePipeline::from_arc(Arc::new(WgpuPipeline {
                device: self.inner.device.clone(),
                layout: layout.clone(),
                pipeline_cache: self.inner.pipeline_cache.clone(),
                source: Some(Box::from([])),
                compiled,
            })));
        }
        Ok(NativePipeline::from_arc(Arc::new(WgpuPipeline {
            device: self.inner.device.clone(),
            layout: layout.clone(),
            pipeline_cache: self.inner.pipeline_cache.clone(),
            source: Some(bytecode.into()),
            compiled,
        })))
    }

    pub fn upload(&self, queue: Queue<'_>, uploads: &mut [Upload<'_>]) -> Result<(), Error> {
        for upload in uploads.iter_mut() {
            let aligned = (upload.size + 3) & !3;
            let mut data = vec![0u8; aligned];
            (upload.fill)(&mut data[..upload.size]);
            queue.inner.queue.write_buffer(&upload.dst.inner.buffer, 0, &data);
        }
        let _ = queue.inner.queue.submit(std::iter::empty());
        let _ = self.inner.device.poll(wgpu::PollType::wait_indefinitely());
        Ok(())
    }

    pub fn video_memory(_device: Option<&NativeDevice>) -> VideoMemory {
        VideoMemory {
            adapter_error: 0,
            local: MemorySegment::default(),
            non_local: MemorySegment::default(),
        }
    }

    pub fn semi_planar_support(&self, _format: SemiPlanar) -> SemiPlanarSupport {
        SemiPlanarSupport { texture: false, shader_writes: false }
    }

    pub fn create_plane_views(&self) -> Result<PlaneViews, Error> {
        Ok(PlaneViews::from_arc(Arc::new(WgpuPlaneViews)))
    }

    pub fn write_plane_views(&self, _views: &PlaneViews, _pair: u32, _texture: TextureRef<'_>, _format: SemiPlanar) {}

    pub fn create_queue(&self) -> Result<CommandQueue, Error> {
        Err(Error { step: "wgpu::create_queue", code: -1 })
    }

    pub fn create_command_allocator(&self) -> Result<CommandAllocator, Error> {
        Ok(CommandAllocator::new())
    }

    pub fn create_fence(&self, _shared: bool) -> Result<Fence, Error> {
        Ok(Fence::from_arc(Arc::new(WgpuFence { inner: Mutex::new(FenceState::default()) })))
    }

    pub fn create_command_list(&self, _allocator: &CommandAllocator) -> Result<CommandList, Error> {
        Ok(CommandList::from_arc(Arc::new(WgpuCommandList {
            device: self.inner.device.clone(),
            limits: self.inner.limits.clone(),
            inner: Mutex::new(CommandListInner::default()),
        })))
    }

    pub fn create_timestamp_queries(&self, count: u32) -> Result<TimestampQueries, Error> {
        if !self.inner.timestamps_enabled || count == 0 {
            return Err(Error { step: "wgpu::create_timestamp_queries", code: -1 });
        }
        let query_set = self.inner.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("rav1g_timestamps"),
            ty: wgpu::QueryType::Timestamp,
            count,
        });
        let resolve_buf = self.inner.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rav1g_timestamps_resolve"),
            size: (count as u64) * 8,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        Ok(TimestampQueries::from_arc(Arc::new(WgpuTimestampQueries {
            query_set,
            resolve_buf,
            count,
            primed: AtomicBool::new(false),
        })))
    }

    pub fn create_readback(&self, size: u64) -> Result<Readback, Error> {
        let buf = self.create_buffer(size, MemoryKind::ReadBack, false)?;
        Ok(Readback::from_arc(Arc::new(WgpuReadback { buffer: buf.inner })))
    }
}

/// Creates a hardware `wgpu` device and queue on the primary GPU adapter, enabling `SUBGROUP` if supported.
pub fn create_hardware_device_and_queue() -> Result<(NativeDevice, NativeQueue), Error> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .map_err(|_| Error { step: "wgpu::request_adapter", code: -1 })?;

    let info = adapter.get_info();
    let supported = adapter.features();
    let want_ts = wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
    let timestamps_enabled = ENABLE_TIMESTAMPS.load(Ordering::Relaxed) && supported.contains(want_ts);
    let pipeline_cache_enabled = supported.contains(wgpu::Features::PIPELINE_CACHE);
    let f16_enabled = supported.contains(wgpu::Features::SHADER_F16);
    // Only prefer f16 shaders on mobile/Apple GPUs with fast native 2x FP16 ALU
    // (ARM Mali 0x13B5, Apple 0x106B, Qualcomm Adreno 0x5143). Older Intel Gen9
    // reports SHADER_F16 but regresses ~2.7x on f16 CDEF.
    let prefer_f16 = f16_enabled && matches!(info.vendor, 0x13B5 | 0x106B | 0x5143);
    PREFER_F16.store(prefer_f16, Ordering::Relaxed);
    let mut required_features = supported & wgpu::Features::SUBGROUP;
    if timestamps_enabled {
        required_features |= want_ts;
        if supported.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES) {
            required_features |= wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES;
        }
    }
    if pipeline_cache_enabled {
        required_features |= wgpu::Features::PIPELINE_CACHE;
    }
    let passthrough_enabled = info.backend == wgpu::Backend::Vulkan
        && supported.contains(wgpu::Features::PASSTHROUGH_SHADERS);
    HAS_PASSTHROUGH.store(passthrough_enabled, Ordering::Relaxed);
    if f16_enabled {
        required_features |= wgpu::Features::SHADER_F16;
    }
    if passthrough_enabled {
        required_features |= wgpu::Features::PASSTHROUGH_SHADERS;
    }
    let limits = adapter.limits();
    let _ = ADAPTER_SUMMARY.set(format!(
        "{} ({:?}, {:?}, subgroup={}, f16={}, timestamps={}, pipeline_cache={})",
        info.name,
        info.backend,
        info.device_type,
        required_features.contains(wgpu::Features::SUBGROUP),
        f16_enabled,
        timestamps_enabled,
        pipeline_cache_enabled,
    ));

    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("rav1g"),
        required_features,
        required_limits: limits.clone(),
        default_queue: wgpu::QueueDescriptor::default(),
        experimental_features: if passthrough_enabled {
            // SAFETY: Required by wgpu to enable Features::PASSTHROUGH_SHADERS on Vulkan.
            unsafe { wgpu::ExperimentalFeatures::enabled() }
        } else {
            wgpu::ExperimentalFeatures::disabled()
        },
        memory_hints: wgpu::MemoryHints::Performance,
        trace: wgpu::Trace::Off,
    }))
    .map_err(|_| Error { step: "wgpu::request_device", code: -1 })?;

    let pipeline_cache = if pipeline_cache_enabled {
        let cache_path = PIPELINE_CACHE_PATH
            .lock()
            .unwrap()
            .clone()
            .or_else(|| std::env::var_os("RAV1G_WGPU_PIPELINE_CACHE").map(PathBuf::from));
        let initial_data = cache_path.as_deref().and_then(|p| std::fs::read(p).ok());
        // SAFETY: `fallback: true` handles corrupt or stale cache files safely.
        Some(unsafe {
            device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                label: Some("rav1g_pipeline_cache"),
                data: initial_data.as_deref(),
                fallback: true,
            })
        })
    } else {
        None
    };

    let native_dev = NativeDevice::from_arc(Arc::new(WgpuDevice {
        device: device.clone(),
        limits,
        timestamps_enabled,
        pipeline_cache,
    }));
    let native_queue = NativeQueue::from_arc(Arc::new(WgpuQueue {
        device,
        queue,
        timestamps_enabled,
        state: Mutex::new(QueueState::default()),
    }));
    Ok((native_dev, native_queue))
}

pub fn create_hardware_device() -> Result<OwnedDevice, Error> {
    let (dev, _queue) = create_hardware_device_and_queue()?;
    Ok(OwnedDevice { inner: dev })
}
