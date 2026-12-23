// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The decoder as this program uses it, through either of its two interfaces: the Rust interface of the
//! `rav1g` crate, or, with `-capi`, the functions of `rav1g.h` (`rav1g::capi`), which is what a C or C++
//! application links, the UWP test player among them. The program is the same behind both, so a
//! conformance run with `-capi` holds the C interface to the references.

use std::ffi::{CStr, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use rav1g::capi::{self, Rav1gStatus};
use rav1g::switches::{self, PerfFrame, Poison};
use rav1g::{ColorInfo, ContentLightLevel, MasteringDisplay};
use rav1g::{
    Decoder, ErrorCode, Frame, ImageFormat, ImageRequest, LowMemory, MemoryAvailable, Output, OutputImage, OutputKind,
    Plane, Settings,
};
use rav1g::{StreamInfo, peek_stream_info};
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
use windows::core::Interface;

use crate::device::Device;
use crate::pool::{Rented, Request};
use crate::shim::Dumps;

/// What a frame says about its colour: the description of its sequence header and its HDR metadata.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub info: ColorInfo,
    pub mastering_display: Option<MasteringDisplay>,
    pub content_light: Option<ContentLightLevel>,
    /// The values came through the interface for C, and so does their text.
    pub capi: bool,
}

impl Colour {
    /// The description of a sequence header, which has no HDR metadata.
    pub fn of_sequence(info: &ColorInfo, capi: bool) -> Colour {
        Colour { info: *info, mastering_display: None, content_light: None, capi }
    }

    /// The colour description alone, as text.
    pub fn description(&self) -> String {
        let text = self.text();
        text.split(';').next().unwrap_or_default().to_string()
    }

    /// The one line of the library for these values: `rav1g::color_text`, or `rav1g_color_text` of
    /// rav1g.h for values of that interface.
    pub fn text(&self) -> String {
        if !self.capi {
            return rav1g::color_text(&self.info, self.mastering_display.as_ref(), self.content_light.as_ref());
        }
        let color = capi::Rav1gColorInfo::from(&self.info);
        let display = self.mastering_display.as_ref().map(capi::Rav1gMasteringDisplay::from);
        let light = self.content_light.as_ref().map(capi::Rav1gContentLightLevel::from);
        fn pointer<T>(value: &Option<T>) -> *const T {
            value.as_ref().map_or(std::ptr::null(), std::ptr::from_ref)
        }
        let mut text = vec![0u8; 512];
        // SAFETY: valid structs, null for what the frame does not have, and a buffer of the size given.
        let length = unsafe {
            capi::rav1g_color_text(&color, pointer(&display), pointer(&light), text.as_mut_ptr().cast(), text.len())
        };
        text.truncate(length.min(text.len() - 1));
        String::from_utf8_lossy(&text).into_owned()
    }
}

/// A frame as the task hashes it, from either interface.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u32,
    pub monochrome: bool,
    pub colour: Colour,
    /// Luma, U, V; `None` for a plane the frame does not have in a mapped buffer.
    ///
    /// Of a semi-planar frame: luma, then the plane of U and V side by side (its width counts the
    /// pairs), 10-bit samples in the high bits of 16.
    pub planes: [Option<Plane<'a>>; 3],
    pub semi_planar: bool,
    /// The output fence that came with the frame, and the value it has when the frame is written.
    pub fence: Option<(ID3D12Fence, u64)>,
    /// What came with the temporal unit of the frame (`Frame::user_data`, `Rav1gFrame::user_data`): the
    /// program passes the number of the unit, from 1.
    pub user_data: u64,
    /// The source peak of the display pass's tone map (`Frame::display_source_peak_nits`), 0 without one.
    pub display_peak: f32,
}

/// The two planes of a semi-planar frame in the mapping of a buffer of the pool.
///
/// # Safety
/// `mem` is the mapping of a buffer that holds a frame of this size in the layout of
/// `pool::semi_planar_layout`, and stays mapped for `'a`.
unsafe fn semi_planar_planes<'a>(mem: *const u8, width: u32, height: u32, bit_depth: u32) -> [Option<Plane<'a>>; 3] {
    let (stride, chroma) = crate::pool::semi_planar_layout(width, height, bit_depth > 8);
    let (luma_rows, chroma_rows) = ((height as usize).next_multiple_of(2), (height as usize).div_ceil(2));
    // SAFETY: the caller's contract.
    unsafe {
        [
            Some(Plane { data: std::slice::from_raw_parts(mem, stride * luma_rows), stride, width, height }),
            Some(Plane {
                data: std::slice::from_raw_parts(mem.add(chroma), stride * chroma_rows),
                stride,
                width: width.div_ceil(2),
                height: height.div_ceil(2),
            }),
            None,
        ]
    }
}

/// What a task is to its decoder: where the output images come from and where the frames go.
pub trait Sink: Send + Sync + 'static {
    /// An output image for a frame; `None` fails the temporal unit.
    fn rent(&self, request: &Request) -> Option<Rented>;
    /// The texture of an image the decoder has written, copied into the buffer of the image: the
    /// mapping of that buffer.
    fn read_texture(&self, token: usize) -> Option<*const u8>;
    /// The decoder is done with an image.
    fn give_back(&self, token: usize);
    /// A frame whose GPU work is complete, on the decoder's completion thread.
    fn picture(&self, picture: &Picture<'_>);
    /// -gputime: a record of the timing run.
    fn perf_frame(&self, frame: &PerfFrame);
}

/// What a decoder is created with.
#[derive(Clone, Copy)]
pub struct Spec {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u32,
    pub threads: u32,
    /// -parseframes: the frames in parse; 0 is the library's default.
    pub parse_frames: u32,
    pub slots: u32,
    /// The parts of -lowmemparts; 0 is none.
    pub low_memory: u32,
    pub operating_point: u32,
    pub all_layers: bool,
    /// -parseopt: the switches of that parser.
    pub parser_options: rav1g::ParserOptions,
    /// -budget: what the budget callback answers, in bytes.
    pub budget: Option<u64>,
    /// -headroom: what the budget guard should leave of the budget, in bytes; 0 is the library's default.
    pub headroom: u64,
    /// -output: the semi-planar output.
    pub semi_planar: bool,
    /// -sharedfence.
    pub shared_fence: bool,
    /// -displaypass and its flags: the display pass.
    pub display: rav1g::Display,
    /// The sequence header the decoder is created for (`Settings::stream`, `Rav1gSettings::stream`).
    pub stream: Option<StreamInfo>,
}

/// The decoder experiments of a task.
#[derive(Clone, Copy)]
pub struct Choices {
    pub skip_film_grain: bool,
    /// The display pass's A/B switches (`av1_set_display_fixed_peak`, `av1_set_display_bilinear_chroma`).
    pub display_fixed_peak: bool,
    pub display_bilinear_chroma: bool,
}

/// A decode call that failed.
pub struct DecodeError {
    /// The stream went on with a sequence the decoder does not fit.
    pub needs_reconfigure: bool,
    pub bitstream: bool,
    /// What the decoder said about it.
    pub detail: String,
    /// The kind and the detail, as one text.
    pub text: String,
}

fn c_text(text: *const c_char) -> String {
    if text.is_null() {
        String::new()
    } else {
        // SAFETY: the library returns NUL-terminated strings.
        unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
    }
}

/// The task's sink as the output of a decoder of the Rust interface.
struct RustOutput<S: Sink>(Arc<S>);

fn picture_of(frame: &Frame) -> Picture<'_> {
    Picture {
        user_data: frame.user_data,
        semi_planar: frame.format.is_semi_planar(),
        fence: frame.d3d12_fence().map(|(fence, value)| (fence.clone(), value)),
        width: frame.width,
        height: frame.height,
        bit_depth: frame.bit_depth,
        monochrome: frame.monochrome,
        colour: Colour {
            info: frame.color,
            mastering_display: frame.mastering_display,
            content_light: frame.content_light,
            capi: false,
        },
        planes: [frame.plane(0), frame.plane(1), frame.plane(2)],
        display_peak: frame.display_source_peak_nits,
    }
}

impl<S: Sink> Output for RustOutput<S> {
    fn image(&self, request: &ImageRequest) -> Option<OutputImage> {
        let buffer = self.0.rent(&Request {
            size: request.buffer_size,
            width: request.width,
            height: request.height,
            high_bit_depth: request.format == ImageFormat::P010,
        })?;
        if let Some(texture) = buffer.texture {
            return Some(OutputImage::semi_planar_texture(texture, buffer.token));
        }
        // SAFETY: the buffer stays mapped for as long as the pool has it, and the pool keeps a buffer
        // that is rented; the sink with its pool outlives the decoders of the task.
        Some(unsafe { OutputImage::buffer(buffer.resource, buffer.mem, buffer.size, buffer.token) })
    }

    fn unused(&self, image: OutputImage) {
        self.0.give_back(image.token);
    }

    fn frame(&self, frame: Frame) {
        let mut picture = picture_of(&frame);
        if picture.semi_planar
            && picture.planes[0].is_none()
            && let Some(mem) = self.0.read_texture(frame.image.token)
        {
            // SAFETY: the pool has copied the texture of the frame into its buffer, which stays mapped
            // while the image is rented.
            picture.planes = unsafe { semi_planar_planes(mem, frame.width, frame.height, frame.bit_depth) };
        }
        self.0.picture(&picture);
        self.0.give_back(frame.image.token);
    }
}

// The same three as callbacks of rav1g.h; the context is the sink.

unsafe extern "C" fn c_get_image<S: Sink>(
    context: *mut c_void,
    request: *const capi::Rav1gImageRequest,
    image: *mut capi::Rav1gImage,
) -> i32 {
    // SAFETY: the context is the sink of the task, kept by the task's decoder; the other two are the
    // library's, valid during the call.
    let (sink, request, image) = unsafe { (&*context.cast::<S>(), &*request, &mut *image) };
    let Some(buffer) = sink.rent(&Request {
        size: request.buffer_size,
        width: request.width,
        height: request.height,
        high_bit_depth: request.format == capi::Rav1gImageFormat::P010,
    }) else {
        return -1;
    };
    // The pool keeps its reference of the buffer and of the texture while the image is rented.
    image.token = buffer.token as *mut c_void;
    if let Some(texture) = &buffer.texture {
        image.d3d12_textures[0] = texture.as_raw();
        return 0;
    }
    image.d3d12_buffer = buffer.resource.as_raw();
    image.memory = buffer.mem;
    image.buffer_size = buffer.size;
    0
}

unsafe extern "C" fn c_unused<S: Sink>(context: *mut c_void, token: *mut c_void) {
    // SAFETY: the context is the sink of the task.
    unsafe { &*context.cast::<S>() }.give_back(token as usize);
}

unsafe extern "C" fn c_frame<S: Sink>(context: *mut c_void, frame: *const capi::Rav1gFrame) {
    // SAFETY: the context is the sink of the task; the frame is the library's, valid during the call.
    let (sink, frame) = unsafe { (&*context.cast::<S>(), &*frame) };
    let semi_planar = matches!(frame.format, capi::Rav1gImageFormat::Nv12 | capi::Rav1gImageFormat::P010);
    let plane = |index: usize| {
        if frame.planes[index].is_null() {
            return None;
        }
        let (width, height) =
            if index == 0 { (frame.width, frame.height) } else { (frame.width.div_ceil(2), frame.height.div_ceil(2)) };
        let stride = frame.strides[index] as usize;
        // The luma plane of a semi-planar frame has its row behind an odd height.
        let rows = if semi_planar && index == 0 { height.next_multiple_of(2) } else { height };
        // SAFETY: rav1g.h: a plane has its rows, a stride apart, in the mapping of the image's buffer.
        let data = unsafe { std::slice::from_raw_parts(frame.planes[index], stride * rows as usize) };
        Some(Plane { data, stride, width, height })
    };
    let mut planes = [plane(0), plane(1), plane(2)];
    if semi_planar
        && planes[0].is_none()
        && let Some(mem) = sink.read_texture(frame.image.token as usize)
    {
        // SAFETY: the pool has copied the texture of the frame into its buffer, which stays mapped while
        // the image is rented.
        planes = unsafe { semi_planar_planes(mem, frame.width, frame.height, frame.bit_depth) };
    }
    // SAFETY: rav1g.h: null or the decoder's output fence, valid during the call.
    let fence = unsafe { ID3D12Fence::from_raw_borrowed(&frame.d3d12_fence) }.cloned();
    sink.picture(&Picture {
        width: frame.width,
        height: frame.height,
        bit_depth: frame.bit_depth,
        monochrome: frame.monochrome,
        colour: Colour {
            info: (&frame.color).into(),
            mastering_display: frame.has_mastering_display.then(|| (&frame.mastering_display).into()),
            content_light: frame.has_content_light.then(|| (&frame.content_light).into()),
            capi: true,
        },
        planes,
        semi_planar,
        fence: fence.map(|fence| (fence, frame.fence_value)),
        user_data: frame.user_data,
        display_peak: frame.display_source_peak_nits,
    });
    sink.give_back(frame.image.token as usize);
}

/// -budgetshort: how often the budget callback is still asked before the answer that is short; negative:
/// no answer is short.
static BUDGET_SHORT: AtomicI64 = AtomicI64::new(-1);

/// From here on the budget callback answers 1 MiB when it is asked for the `question`-th time (from 0),
/// once; never when `question` is negative.
pub fn set_budget_short(question: i32) {
    BUDGET_SHORT.store(i64::from(question), Ordering::SeqCst);
}

/// What the budget callback answers of the `bytes` of -budget.
fn budget_left(bytes: u64) -> u64 {
    let short = BUDGET_SHORT.load(Ordering::SeqCst) >= 0 && BUDGET_SHORT.fetch_sub(1, Ordering::SeqCst) == 0;
    if short { 1 << 20 } else { bytes }
}

unsafe extern "C" fn c_budget(bytes: *mut c_void) -> i64 {
    budget_left(bytes as usize as u64) as i64
}

unsafe extern "C" fn c_perf_frame<S: Sink>(context: *mut c_void, frame: *const PerfFrame) {
    // SAFETY: the context is the sink of the task, set for as long as the callback is; the record is the
    // library's, valid during the call.
    unsafe { (*context.cast::<S>()).perf_frame(&*frame) };
}

/// The decoder's device: the program's D3D12 device and queue with the decoder's pipeline states, behind
/// the interface the program was started for.
pub enum Library {
    Rust(rav1g::Device),
    C(*mut capi::Rav1gDevice),
}

impl Library {
    /// Creates the decoder's device with the pipeline states of `prepare` and optionally waits for them.
    pub fn open(
        dev: &Device,
        capi: bool,
        threads: u32,
        prepare: rav1g::Prepare,
        wait: bool,
    ) -> Result<Library, String> {
        if capi {
            // The device of rav1g_device_create when every state is prepared, as an application that
            // says nothing has it.
            // SAFETY: the program's device and queue, which outlive the library's device.
            let device = unsafe {
                if prepare == rav1g::Prepare::ALL {
                    capi::rav1g_device_create(dev.device_ptr(), dev.queue_ptr(), threads)
                } else {
                    let settings =
                        capi::Rav1gDeviceSettings { pipeline_threads: threads, prepare: prepare.0, reserved: [0; 6] };
                    capi::rav1g_device_create_with_settings(dev.device_ptr(), dev.queue_ptr(), &settings)
                }
            };
            if device.is_null() {
                return Err(c_text(capi::rav1g_last_error()));
            }
            let library = Library::C(device);
            // SAFETY: a device of rav1g_device_create.
            if wait && unsafe { capi::rav1g_device_wait_pipelines(device) } != Rav1gStatus::Ok {
                return Err(c_text(capi::rav1g_last_error()));
            }
            Ok(library)
        } else {
            let settings = rav1g::DeviceSettings { pipeline_threads: threads, prepare };
            let device = rav1g::Device::with_d3d12_settings(&dev.device, Some(&dev.queue), &settings)
                .map_err(|e| e.to_string())?;
            if wait {
                device.wait_pipelines().map_err(|e| e.to_string())?;
            }
            Ok(Library::Rust(device))
        }
    }

    /// The program uses the decoder through the functions of rav1g.h.
    pub fn is_c(&self) -> bool {
        matches!(self, Library::C(_))
    }

    /// The sequence header of a temporal unit.
    pub fn peek(&self, data: &[u8]) -> Option<StreamInfo> {
        if !self.is_c() {
            return peek_stream_info(data).ok();
        }
        let mut info = capi::Rav1gStreamInfo::default();
        // SAFETY: a valid buffer and a valid result.
        (unsafe { capi::rav1g_peek_stream_info(data.as_ptr(), data.len(), &mut info) } == Rav1gStatus::Ok)
            .then(|| StreamInfo::from(&info))
    }

    fn settings(spec: &Spec) -> Settings {
        Settings {
            width: spec.width,
            height: spec.height,
            bit_depth: spec.bit_depth,
            threads: spec.threads,
            frames_in_parse: spec.parse_frames,
            frame_slots: spec.slots,
            // The program always says which parts it wants: no part is "none", not the library's default.
            low_memory: LowMemory(spec.low_memory),
            packed_10x3: false,
            output_kind: if spec.semi_planar { OutputKind::SemiPlanar } else { OutputKind::Planes },
            shared_fence: spec.shared_fence,
            operating_point: spec.operating_point,
            output_all_layers: spec.all_layers,
            parser_options: spec.parser_options,
            memory_available: spec
                .budget
                .map(|bytes| -> MemoryAvailable { Arc::new(move || Some(budget_left(bytes))) }),
            memory_headroom: spec.headroom,
            display: spec.display,
            stream: spec.stream,
        }
    }

    fn c_settings<S: Sink>(spec: &Spec, sink: Option<&Arc<S>>) -> capi::Rav1gSettings {
        // SAFETY: an all-zero Rav1gSettings is valid (no callbacks), and the call fills it.
        let mut settings: capi::Rav1gSettings = unsafe { std::mem::zeroed() };
        // SAFETY: valid for writing.
        unsafe { capi::rav1g_settings_default(&mut settings) };
        settings.width = spec.width;
        settings.height = spec.height;
        settings.bit_depth = spec.bit_depth;
        settings.threads = spec.threads;
        settings.frames_in_parse = spec.parse_frames;
        settings.frame_slots = spec.slots;
        settings.low_memory = spec.low_memory;
        settings.operating_point = spec.operating_point;
        settings.output_all_layers = spec.all_layers;
        settings.parser_options = spec.parser_options.bits();
        if let Some(bytes) = spec.budget {
            // The number travels as the context of its callback.
            settings.memory_available = Some(c_budget);
            settings.memory_available_context = bytes as usize as *mut c_void;
        }
        settings.memory_headroom = spec.headroom;
        if spec.semi_planar {
            settings.output_kind = capi::RAV1G_OUTPUT_SEMI_PLANAR;
        }
        settings.shared_fence = spec.shared_fence;
        let display = &spec.display;
        settings.display = capi::Rav1gDisplay {
            width: display.width,
            height: display.height,
            transform: display.transform.map_or(capi::RAV1G_DISPLAY_TRANSFORM_AUTO, |t| t as u32),
            source_peak_nits: display.source_peak_nits,
            target_white_nits: display.target_white_nits,
            depth: display.depth,
            dither: display.dither as u32,
            max_cll_nits: display.max_cll_nits,
            mastering_max_nits: display.mastering_max_nits,
            ..Default::default()
        };
        if let Some(stream) = &spec.stream {
            settings.stream = stream.into();
        }
        if let Some(sink) = sink {
            settings.output = capi::Rav1gOutput {
                context: Arc::as_ptr(sink).cast_mut().cast(),
                get_image: Some(c_get_image::<S>),
                frame: Some(c_frame::<S>),
                unused: Some(c_unused::<S>),
                end_of_frames: None,
            };
        }
        settings
    }

    /// (device buffers, host pool) of a decoder, in bytes.
    pub fn memory_requirements(&self, spec: &Spec) -> (usize, usize) {
        if self.is_c() {
            let settings = Library::c_settings::<NoSink>(spec, None);
            let mut memory = capi::Rav1gMemoryRequirements::default();
            // SAFETY: valid settings and a valid result.
            unsafe { capi::rav1g_memory_requirements(&settings, &mut memory) };
            (memory.device_size, memory.host_size)
        } else {
            let memory = Library::settings(spec).memory_requirements();
            (memory.device_size, memory.host_size)
        }
    }

    /// Creates a decoder whose output is `sink`. The error says what failed.
    pub fn create<S: Sink>(&self, spec: &Spec, sink: &Arc<S>) -> Result<TaskDecoder<S>, String> {
        match self {
            Library::Rust(device) => Decoder::new(device, &Library::settings(spec), Arc::new(RustOutput(sink.clone())))
                .map(TaskDecoder::Rust)
                .map_err(|error| error.to_string()),
            Library::C(device) => {
                let settings = Library::c_settings(spec, Some(sink));
                let mut decoder = std::ptr::null_mut();
                // SAFETY: a device of rav1g_device_create, valid settings; the sink behind the callbacks is
                // kept by the TaskDecoder.
                if unsafe { capi::rav1g_decoder_create(*device, &settings, &mut decoder) } != Rav1gStatus::Ok {
                    return Err(c_text(capi::rav1g_last_error()));
                }
                Ok(TaskDecoder::C(decoder, sink.clone()))
            }
        }
    }

    /// The shader choices, set while no frame is in flight.
    pub fn set_choices(&self, choices: &Choices) {
        switches::set_skip_film_grain(choices.skip_film_grain);
        switches::set_display_fixed_peak(choices.display_fixed_peak);
        switches::set_display_bilinear_chroma(choices.display_bilinear_chroma);
    }

    /// -memstats: 0 off, 1 the summary behind the drain, 2 also a line a frame.
    pub fn set_memory_stats(&self, level: u32) {
        if self.is_c() {
            capi::rav1g_set_memory_stats(level);
        } else {
            switches::set_memory_stats(level);
        }
    }

    /// -poisonmi, -poisonbuf: for the decoders created after the call.
    pub fn set_poison(&self, level: Poison) {
        if self.is_c() {
            capi::rav1g_set_poison_buffers(level as u32);
        } else {
            switches::set_poison_buffers(level);
        }
    }

    /// -gputime: the records of the timing run go to `sink`, with the inter breakdown of `detail`; `None`
    /// switches the timing off.
    ///
    /// # Safety
    /// The sink outlives the use of the callback: the timing is switched off, behind the drain of the
    /// decoder, before the sink is dropped.
    pub unsafe fn set_perf<S: Sink>(&self, sink: Option<&Arc<S>>, detail: u32) {
        if self.is_c() {
            let context = sink.map_or(std::ptr::null_mut(), |sink| Arc::as_ptr(sink).cast_mut().cast());
            // SAFETY: the caller's contract.
            unsafe { capi::rav1g_set_perf_callback(sink.map(|_| c_perf_frame::<S> as _), context) };
            capi::rav1g_set_perf_detail(if sink.is_some() { detail } else { 0 });
        } else {
            switches::set_perf_callback(sink.map(|sink| -> switches::PerfCallback {
                let sink = sink.clone();
                Arc::new(move |frame| sink.perf_frame(frame))
            }));
            switches::set_perf_detail(if sink.is_some() { detail } else { 0 });
        }
    }

    /// -dumpstages: the stage dumps of `frames` go to `dumps`; `None` switches them off.
    ///
    /// # Safety
    /// The writer outlives the use of the callback: the dumps are switched off, behind the drain of the
    /// decoder, before the writer is dropped.
    pub unsafe fn set_stage_dump(&self, dumps: Option<&Dumps>, frames: &[i32]) {
        // SAFETY: the caller's contract, for both interfaces.
        unsafe {
            if self.is_c() {
                match dumps {
                    Some(dumps) => {
                        let (callback, context) = dumps.c_callback();
                        capi::rav1g_set_stage_dump(Some(callback), context, frames.as_ptr(), frames.len());
                    }
                    None => capi::rav1g_set_stage_dump(None, std::ptr::null_mut(), std::ptr::null(), 0),
                }
            } else {
                switches::set_stage_dump(dumps.map(|dumps| dumps.callback()), frames);
            }
        }
    }

    /// Empty for the normal build of the shaders.
    pub fn shader_variant(&self) -> String {
        if self.is_c() { c_text(capi::rav1g_shader_variant()) } else { switches::shader_variant() }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        if let Library::C(device) = self {
            // SAFETY: a device of rav1g_device_create, destroyed once.
            unsafe { capi::rav1g_device_destroy(*device) };
        }
    }
}

/// -shaderpick: the pick of the pipeline states created from now on, through the interface the program
/// was started for. `Err` is the reason the library did not take it.
pub fn set_shader_pick(capi: bool, pick: &str) -> Result<(), String> {
    if capi {
        let text = std::ffi::CString::new(pick).map_err(|_| "a 0 byte in the pick".to_string())?;
        // SAFETY: a C string.
        match unsafe { capi::rav1g_set_shader_pick(text.as_ptr()) } {
            Rav1gStatus::Ok => Ok(()),
            _ => Err(c_text(capi::rav1g_last_error())),
        }
    } else {
        switches::set_shader_pick(pick)
    }
}

/// The log lines of the decoder go to `line`, through the interface the program was started for.
pub fn set_log(capi: bool, line: fn(bool, &str)) {
    unsafe extern "C" fn c_line(context: *mut c_void, is_error: bool, text: *const c_char) {
        // SAFETY: the context is the function `set_log` was given, as a pointer; the text is a C string.
        let line: fn(bool, &str) = unsafe { std::mem::transmute(context) };
        line(is_error, &c_text(text));
    }
    if capi {
        // SAFETY: the callback is a function of the program; its context is a function pointer.
        unsafe { capi::rav1g_set_log_callback(Some(c_line), line as *mut c_void) };
    } else {
        switches::set_log_callback(Some(Arc::new(line)));
    }
}

/// For the settings of a memory query, which have no output.
enum NoSink {}

impl Sink for NoSink {
    fn read_texture(&self, _token: usize) -> Option<*const u8> {
        None
    }
    fn rent(&self, _request: &Request) -> Option<Rented> {
        match *self {}
    }
    fn give_back(&self, _token: usize) {}
    fn picture(&self, _picture: &Picture<'_>) {}
    fn perf_frame(&self, _frame: &PerfFrame) {}
}

/// A decoder of a task.
pub enum TaskDecoder<S: Sink> {
    Rust(Decoder),
    /// With the sink its callbacks use, which is kept for them.
    C(*mut capi::Rav1gDecoder, #[allow(dead_code)] Arc<S>),
}

impl<S: Sink> TaskDecoder<S> {
    /// One temporal unit, with what its frames are to bring back (`user_data`).
    pub fn decode(&mut self, data: &[u8], user_data: u64) -> Result<(), DecodeError> {
        match self {
            TaskDecoder::Rust(decoder) => decoder.decode(data, user_data).map_err(|error| DecodeError {
                needs_reconfigure: error.code == ErrorCode::NeedsReconfigure,
                bitstream: matches!(
                    error.code,
                    ErrorCode::UnsupportedBitstream | ErrorCode::UnsupportedFeature | ErrorCode::CorruptFrame
                ),
                text: error.to_string(),
                detail: error.detail,
            }),
            TaskDecoder::C(decoder, _) => {
                // SAFETY: a decoder of rav1g_decoder_create, used by this thread; a valid buffer.
                let status = unsafe { capi::rav1g_decoder_decode(*decoder, data.as_ptr(), data.len(), user_data) };
                if status == Rav1gStatus::Ok {
                    return Ok(());
                }
                // SAFETY: the decoder is valid.
                let (message, detail) = unsafe {
                    (c_text(capi::rav1g_decoder_error(*decoder)), c_text(capi::rav1g_decoder_error_detail(*decoder)))
                };
                let mut text = if message.is_empty() { "?".to_string() } else { message };
                if !detail.is_empty() {
                    text = format!("{text}: {detail}");
                }
                Err(DecodeError {
                    needs_reconfigure: status == Rav1gStatus::NeedsReconfigure,
                    bitstream: matches!(
                        status,
                        Rav1gStatus::UnsupportedBitstream | Rav1gStatus::UnsupportedFeature | Rav1gStatus::CorruptFrame
                    ),
                    detail,
                    text,
                })
            }
        }
    }

    /// Every frame whose parse has begun is parsed and submitted, and every frame that was submitted
    /// has been handed over. With more than one frame in parse the error of a frame that was still in
    /// parse when the last decode call returned, one a call: the caller drains until this is `Ok`.
    pub fn drain(&mut self) -> Result<(), DecodeError> {
        match self {
            TaskDecoder::Rust(decoder) => decoder.drain().map_err(|error| DecodeError {
                needs_reconfigure: false,
                bitstream: matches!(
                    error.code,
                    ErrorCode::UnsupportedBitstream | ErrorCode::UnsupportedFeature | ErrorCode::CorruptFrame
                ),
                text: error.to_string(),
                detail: error.detail,
            }),
            TaskDecoder::C(decoder, _) => {
                // SAFETY: a decoder of rav1g_decoder_create, used by this thread.
                let status = unsafe { capi::rav1g_decoder_drain(*decoder) };
                if status == Rav1gStatus::Ok {
                    return Ok(());
                }
                // SAFETY: the decoder is valid.
                let (message, detail) = unsafe {
                    (c_text(capi::rav1g_decoder_error(*decoder)), c_text(capi::rav1g_decoder_error_detail(*decoder)))
                };
                let mut text = if message.is_empty() { "?".to_string() } else { message };
                if !detail.is_empty() {
                    text = format!("{text}: {detail}");
                }
                Err(DecodeError {
                    needs_reconfigure: false,
                    bitstream: matches!(
                        status,
                        Rav1gStatus::UnsupportedBitstream | Rav1gStatus::UnsupportedFeature | Rav1gStatus::CorruptFrame
                    ),
                    detail,
                    text,
                })
            }
        }
    }

    /// The decoder forgets the stream (a seek): the frames in flight are dropped, the reference slots
    /// emptied (`Decoder::flush`, `rav1g_decoder_flush`).
    pub fn flush(&mut self) -> Result<(), String> {
        match self {
            TaskDecoder::Rust(decoder) => decoder.flush().map_err(|error| error.to_string()),
            TaskDecoder::C(decoder, _) => {
                // SAFETY: a decoder of rav1g_decoder_create, used by this thread.
                let status = unsafe { capi::rav1g_decoder_flush(*decoder) };
                if status == Rav1gStatus::Ok {
                    return Ok(());
                }
                // SAFETY: the decoder is valid.
                Err(unsafe {
                    format!(
                        "{:?}: {} {}",
                        status,
                        c_text(capi::rav1g_decoder_error(*decoder)),
                        c_text(capi::rav1g_decoder_error_detail(*decoder))
                    )
                })
            }
        }
    }

    /// What the decoder was created with: threads, frames in parse, pipeline slots, and the bytes of its
    /// device buffers.
    pub fn configuration(&mut self) -> (u32, u32, u32, usize) {
        match self {
            TaskDecoder::Rust(decoder) => {
                let created = decoder.configuration();
                (created.threads, created.frames_in_parse, created.frame_slots, created.device_size)
            }
            TaskDecoder::C(decoder, _) => {
                // SAFETY: numbers; all zero is a value.
                let mut created: capi::Rav1gConfiguration = unsafe { std::mem::zeroed() };
                // SAFETY: a decoder of rav1g_decoder_create, used by this thread; valid for writing.
                unsafe { capi::rav1g_decoder_configuration(*decoder, &mut created) };
                (created.threads, created.frames_in_parse, created.frame_slots, created.device_size)
            }
        }
    }
}

impl<S: Sink> Drop for TaskDecoder<S> {
    fn drop(&mut self) {
        if let TaskDecoder::C(decoder, _) = self {
            // SAFETY: a decoder of rav1g_decoder_create, destroyed once; its sink is dropped after it.
            unsafe { capi::rav1g_decoder_destroy(*decoder) };
        }
    }
}
