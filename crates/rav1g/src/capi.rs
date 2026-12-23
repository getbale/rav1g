// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The interface of the decoder for C: the functions and types of `rav1g.h`.
//!
//! `rav1g.h` (`crates/rav1g/include/rav1g.h`) is written from this file by cbindgen
//! (`cargo run -p rav1g-header`); the comments here are the comments there. Everything is the Rust
//! interface of this crate behind C types: a device, settings, the output callbacks, a decoder.
//!
//! This file is read by cbindgen on its own: every type of a signature is defined here or is a C type.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use crate::sys::{av1_perf_frame, av1_stage_dump};
use crate::{ColorInfo, ColorPrimaries, ContentLightLevel, MasteringDisplay, MatrixCoefficients};
use crate::{Decoder, Device, Error, ErrorCode, Frame, ImageFormat, ImageRequest, LowMemory, Output, OutputImage};
use crate::{DeviceSettings, Prepare, StreamInfo};
use crate::{Display, DisplayTransform, OutputKind, Settings, ToneCurve, TransferCharacteristics, switches};

/// The shared back buffer: one back buffer for all pipeline slots and a pool of 10 frame buffers.
pub const RAV1G_LOW_MEMORY_SHARED_BACK_BUFFER: u32 = 1;
/// A mode info pool of half the worst case of a frame: 23.9 MiB less for 3840x2160. It grows when a frame
/// needs more.
pub const RAV1G_LOW_MEMORY_MODE_INFO: u32 = 2;
/// A coefficient pool of four fifths of the worst case of a frame, likewise: 12.0 MiB less for 3840x2160.
/// A decoder with both parts, as it is by default above 1920x1088, begins with less than half of what they
/// leave, another 47.7 MiB less, and moves to pools of these sizes when a stream needs them.
pub const RAV1G_LOW_MEMORY_COEFS: u32 = 4;
/// The three memory reductions above.
pub const RAV1G_LOW_MEMORY_ALL: u32 = 7;
/// A frame of a decoder with more than one frame in parse takes its frame buffer when it is recorded,
/// not when its parse begins, and the pool has no frame buffer for the slots above two: 10 with the
/// shared back buffer, where three slots have 11 (24.2 MiB less for 3840x2160 10-bit). Covers every
/// stream. It has an effect only together with `RAV1G_LOW_MEMORY_SHARED_BACK_BUFFER`. Not in
/// `RAV1G_LOW_MEMORY_ALL`; in the default above 1920x1088.
pub const RAV1G_LOW_MEMORY_LATE_FRAME_BUFFER: u32 = 32;
/// What `rav1g_settings_default` sets: the default, which is by the size of the decoder. Up to 1920x1088
/// it is `RAV1G_LOW_MEMORY_SHARED_BACK_BUFFER`; above, `RAV1G_LOW_MEMORY_SHARED_BACK_BUFFER |
/// RAV1G_LOW_MEMORY_MODE_INFO | RAV1G_LOW_MEMORY_COEFS | RAV1G_LOW_MEMORY_LATE_FRAME_BUFFER`, every part (memory is short at 4K; the whole pool of a decoder for 1080p is 29.5 MiB,
/// and the streams that come near the worst case, lossless and low quantizers, are of such sizes). Not a
/// part to add: settings that have it get the default. The parts alone are taken as they are at every
/// size, `RAV1G_LOW_MEMORY_SHARED_BACK_BUFFER` for a decoder of any size that has to take every stream.
pub const RAV1G_LOW_MEMORY_DEFAULT: u32 = 16;

/// `Rav1gSettings::parser_options`, values to add up: ways of doing the parse (rav1d's parse pass)
/// that give the same frames (docs/phase2-rav1d.md, "Where the time goes"). The values 1 and 256 were
/// switches that are gone and mean nothing. The values 16, 32, 1024 and 4096 were switches retired with
/// interface version 3 (`LATE_LISTS`, `CLEAR_GRID`, `GPU_GRID_CHECK`, `GPU_PRED_LISTS`):
/// `rav1g_decoder_create` refuses settings that have one of them (`RAV1G_STATUS_INVALID_PARAM`). This
/// one: rav1d leaves out the masks and levels of its own loop filter, which nothing here reads. Part of
/// `RAV1G_PARSER_OPTIONS_DEFAULT`.
pub const RAV1G_PARSER_OPTION_NO_LF_MASKS: u32 = 2;
/// A tile stays on the thread it is on between its superblock rows. Part of
/// `RAV1G_PARSER_OPTIONS_DEFAULT`.
pub const RAV1G_PARSER_OPTION_TILE_KEEPS_THREAD: u32 = 4;
/// The calls of the sink are timed, for a timing run (`rav1g_set_perf_callback`).
pub const RAV1G_PARSER_OPTION_TIME_CALLS: u32 = 8;
/// For a test of the decoder, never for an application: the parse of the third frame panics, on the
/// thread that parses it, which is what a bug of the parser does. The decode call that finds it returns
/// `Rav1gStatus::Error` and the decoder decodes nothing more.
pub const RAV1G_PARSER_OPTION_TEST_PANIC: u32 = 64;
/// For a test of the decoder, never for an application: behind its first piece, a frame finds the pools
/// the frames in flight take their mode info records, coefficients and transform block records from
/// empty for as long as an older frame holds anything of them, so every frame waits in the middle of
/// its parse for memory to come back, as a frame does that finds a pool exhausted. The frames are the
/// same.
pub const RAV1G_PARSER_OPTION_TEST_POOL_WAIT: u32 = 128;
/// The two lists CDEF reads besides the frame (the strength index of every 64x64 block, the skip flag
/// of every 8x8 block) are written by a pass of the frame's command list, in front of CDEF, and not by
/// the thread that records the frame, which reads the frame's mode info again for them (3 ms of a
/// heavy 4K frame on the console). The lists are the same. Read when the decoder is created: the two
/// buffers of every pipeline slot are then buffers the GPU may write. Part of
/// `RAV1G_PARSER_OPTIONS_DEFAULT`.
pub const RAV1G_PARSER_OPTION_GPU_CDEF_LISTS: u32 = 512;
/// The mode info grid of a frame (for every 4x4 unit the record of its block) is built by a pass of the
/// frame's command list from the frame's mode info records, in front of every stage that reads it, and
/// not written by the threads that parse (1.98 MiB a 4K frame, 1.1 to 1.2 ms a frame of those threads on
/// the console). The grid is the same. Read when the decoder is created: the grid of every pipeline slot
/// is then a buffer the GPU may write, and the decoder works as with
/// `RAV1G_PARSER_OPTION_GPU_CDEF_LISTS`, set or not. Part of `RAV1G_PARSER_OPTIONS_DEFAULT`.
pub const RAV1G_PARSER_OPTION_GPU_GRID: u32 = 2048;
/// The most frames a decoder parses at the same time (`Rav1gSettings::frames_in_parse`).
pub const RAV1G_FRAMES_IN_PARSE_MAX: u32 = 4;
/// The `Rav1gSettings::parser_options` of `rav1g_settings_default`: `RAV1G_PARSER_OPTION_NO_LF_MASKS`,
/// `RAV1G_PARSER_OPTION_TILE_KEEPS_THREAD`, `RAV1G_PARSER_OPTION_GPU_CDEF_LISTS` and
/// `RAV1G_PARSER_OPTION_GPU_GRID`. An application that wants the timing as well adds
/// `RAV1G_PARSER_OPTION_TIME_CALLS` to it; 0 is rav1d's parse without any of them.
pub const RAV1G_PARSER_OPTIONS_DEFAULT: u32 = 2566;

/// `rav1g_set_poison_buffers`: the mode info pool.
pub const RAV1G_POISON_MODE_INFO: u32 = 1;
/// `rav1g_set_poison_buffers`: every buffer the CPU writes for the shaders, and the constants of every
/// stage in every frame.
pub const RAV1G_POISON_BUFFERS: u32 = 2;

/// `Rav1gDeviceSettings::prepare`, the default: every pipeline state (92) is compiled at the device
/// creation, and none is named to come first.
pub const RAV1G_PREPARE_ALL: u32 = 0;
/// A bit of `Rav1gDeviceSettings::prepare`, alone or with `RAV1G_PREPARE_ONLY`, as those below: the
/// states of 8-bit streams (prediction, reconstruction, loop filter; 15 states).
pub const RAV1G_PREPARE_BIT_DEPTH_8: u32 = 1;
/// The states of streams of more than 8 bits (15).
pub const RAV1G_PREPARE_BIT_DEPTH_10: u32 = 2;
/// The display pass (`Rav1gSettings::display`) of SDR frames (`RAV1G_DISPLAY_TRANSFORM_SCALE` and
/// `_GAMUT`): one state.
pub const RAV1G_PREPARE_DISPLAY_SDR: u32 = 4;
/// The display pass of PQ frames: one state.
pub const RAV1G_PREPARE_DISPLAY_PQ: u32 = 8;
/// The display pass of HLG frames: one state.
pub const RAV1G_PREPARE_DISPLAY_HLG: u32 = 16;
/// Film grain synthesis (3 states).
pub const RAV1G_PREPARE_FILM_GRAIN: u32 = 32;
/// The super-resolution upscale (2 states).
pub const RAV1G_PREPARE_SUPERRES: u32 = 64;
/// Inter prediction from references of another frame size, of the bit depths named (8 states a depth).
pub const RAV1G_PREPARE_SCALED_REFERENCES: u32 = 128;
/// Only the states of the `RAV1G_PREPARE_*` bits next to it, and those every stream needs (the
/// transforms, CDEF, loop restoration, the copies and block lists: 38 states). Without it every state is
/// compiled, those of the bits and those every stream needs first, so name few (up to v0.9.0-alpha.4 the
/// bits did nothing without it).
pub const RAV1G_PREPARE_ONLY: u32 = 0x4000_0000;
const _: () = {
    assert!(Prepare::ALL.0 == RAV1G_PREPARE_ALL && Prepare::ONLY.0 == RAV1G_PREPARE_ONLY);
    assert!(
        Prepare::BIT_DEPTH_8.0 == RAV1G_PREPARE_BIT_DEPTH_8 && Prepare::BIT_DEPTH_10.0 == RAV1G_PREPARE_BIT_DEPTH_10
    );
    assert!(Prepare::DISPLAY_SDR.0 == RAV1G_PREPARE_DISPLAY_SDR && Prepare::DISPLAY_PQ.0 == RAV1G_PREPARE_DISPLAY_PQ);
    assert!(Prepare::DISPLAY_HLG.0 == RAV1G_PREPARE_DISPLAY_HLG && Prepare::FILM_GRAIN.0 == RAV1G_PREPARE_FILM_GRAIN);
    assert!(Prepare::SUPERRES.0 == RAV1G_PREPARE_SUPERRES);
    assert!(Prepare::SCALED_REFERENCES.0 == RAV1G_PREPARE_SCALED_REFERENCES);
};

/// `Rav1gColorInfo::primaries`, the values an application meets (AV1 specification 6.4.2, ITU-T H.273):
/// BT.709, which is also sRGB.
pub const RAV1G_COLOR_PRIMARIES_BT709: u8 = 1;
/// The stream does not say; so do `RAV1G_TRANSFER_UNSPECIFIED` and `RAV1G_MATRIX_UNSPECIFIED`.
pub const RAV1G_COLOR_PRIMARIES_UNSPECIFIED: u8 = 2;
/// BT.601 with 625 lines (PAL).
pub const RAV1G_COLOR_PRIMARIES_BT470BG: u8 = 5;
/// BT.601 with 525 lines (NTSC).
pub const RAV1G_COLOR_PRIMARIES_BT601: u8 = 6;
/// BT.2020 and BT.2100: UHD and HDR video.
pub const RAV1G_COLOR_PRIMARIES_BT2020: u8 = 9;
/// Display P3.
pub const RAV1G_COLOR_PRIMARIES_SMPTE432: u8 = 12;

/// `Rav1gColorInfo::transfer_characteristics`: BT.709.
pub const RAV1G_TRANSFER_BT709: u8 = 1;
pub const RAV1G_TRANSFER_UNSPECIFIED: u8 = 2;
/// BT.601.
pub const RAV1G_TRANSFER_BT601: u8 = 6;
pub const RAV1G_TRANSFER_SRGB: u8 = 13;
/// BT.2020 for 10 bits: the curve of BT.709.
pub const RAV1G_TRANSFER_BT2020_10BIT: u8 = 14;
/// SMPTE ST 2084, the perceptual quantiser: HDR10.
pub const RAV1G_TRANSFER_PQ: u8 = 16;
/// ARIB STD-B67, hybrid log-gamma: HLG.
pub const RAV1G_TRANSFER_HLG: u8 = 18;

/// `Rav1gColorInfo::matrix_coefficients`: BT.709.
pub const RAV1G_MATRIX_BT709: u8 = 1;
pub const RAV1G_MATRIX_UNSPECIFIED: u8 = 2;
/// BT.601 with 625 lines.
pub const RAV1G_MATRIX_BT470BG: u8 = 5;
/// BT.601 with 525 lines; the same matrix as `RAV1G_MATRIX_BT470BG`.
pub const RAV1G_MATRIX_BT601: u8 = 6;
/// BT.2020 with non-constant luminance: HDR10 and HLG video.
pub const RAV1G_MATRIX_BT2020_NCL: u8 = 9;

/// `Rav1gColorInfo::chroma_sample_position`: the stream does not say.
pub const RAV1G_CHROMA_SAMPLE_POSITION_UNKNOWN: u8 = 0;
/// In the column of the left luma samples, between the two rows ("left"): MPEG-2 and most HD video.
pub const RAV1G_CHROMA_SAMPLE_POSITION_VERTICAL: u8 = 1;
/// On the top left luma sample ("top left"): BT.2020 and BT.2100 video.
pub const RAV1G_CHROMA_SAMPLE_POSITION_COLOCATED: u8 = 2;

/// The budget guard refuses a decoder whose device buffers would leave the application less than this
/// many bytes (`Rav1gSettings::memory_available`).
pub const RAV1G_MEMORY_GUARD_MARGIN: u64 = 50331648;
/// The default of `Rav1gSettings::memory_headroom`: what a creation should leave of what
/// `Rav1gSettings::memory_available` returns so that its frames are fast, 128 MiB.
pub const RAV1G_MEMORY_GUARD_HEADROOM: u64 = 134217728;

/// `Rav1gSettings::output_kind`, the default: an output image is a buffer with the planes of the frame
/// one behind the other, one texture a plane, or both.
pub const RAV1G_OUTPUT_PLANES: u32 = 0;
/// `Rav1gSettings::output_kind`: the semi-planar output. An output image is one texture of
/// `DXGI_FORMAT_NV12` (8-bit frames) or `DXGI_FORMAT_P010` (10-bit frames), which the output pass of the
/// decoder writes (docs/output.md).
pub const RAV1G_OUTPUT_SEMI_PLANAR: u32 = 1;

/// `Rav1gDisplay::transform`, the default: each frame by its colour description (with the assumed code
/// points): PQ `RAV1G_DISPLAY_TRANSFORM_PQ`, HLG `RAV1G_DISPLAY_TRANSFORM_HLG`, other transfers with
/// BT.2020 primaries `RAV1G_DISPLAY_TRANSFORM_GAMUT`, the rest `RAV1G_DISPLAY_TRANSFORM_SCALE`.
pub const RAV1G_DISPLAY_TRANSFORM_AUTO: u32 = 0;
/// `Rav1gFrame::display_transform`: no display pass, the image is the frame itself.
pub const RAV1G_DISPLAY_TRANSFORM_NONE: u32 = 0;
/// SDR with BT.709 primaries (or any but BT.2020): downscaled in display-linear light (BT.1886), no tone
/// map, no gamut step, no clip before the encode.
pub const RAV1G_DISPLAY_TRANSFORM_SCALE: u32 = 1;
/// SDR with BT.2020 primaries: downscaled in display-linear light, BT.2020 to BT.709 (BT.2087), clipped.
pub const RAV1G_DISPLAY_TRANSFORM_GAMUT: u32 = 2;
/// PQ (SMPTE ST 2084): the BT.2390 EETF from the source peak to 2.03 times the SDR white on the largest
/// channel, BT.2020 to BT.709 when the primaries are BT.2020, clipped.
pub const RAV1G_DISPLAY_TRANSFORM_PQ: u32 = 3;
/// HLG (ARIB STD-B67): the inverse OETF and the OOTF of a 1000-nit display (BT.2100), then as PQ.
pub const RAV1G_DISPLAY_TRANSFORM_HLG: u32 = 4;
/// `Rav1gDisplay::tone_curve`: ITU-R BT.2390's EETF, the default (0 is the same).
pub const RAV1G_TONE_CURVE_BT2390: u32 = 1;
/// `Rav1gDisplay::tone_curve`: Hable's filmic curve. Not in this version: `rav1g_decoder_create` returns
/// `RAV1G_STATUS_INCAPABLE` (the application keeps its own stage).
pub const RAV1G_TONE_CURVE_HABLE: u32 = 2;
/// `Rav1gDisplay::dither`, the default: the ordered dither for 8-bit codes (NV12), rounded 10-bit codes
/// (P010).
pub const RAV1G_DISPLAY_DITHER_AUTO: u32 = 0;
/// `Rav1gDisplay::dither`: rounded at either depth.
pub const RAV1G_DISPLAY_DITHER_OFF: u32 = 1;
/// `Rav1gDisplay::dither`: the ordered dither at either depth.
pub const RAV1G_DISPLAY_DITHER_ORDERED: u32 = 2;

const _: () = {
    assert!(RAV1G_LOW_MEMORY_SHARED_BACK_BUFFER == LowMemory::SHARED_BACK_BUFFER.0);
    assert!(RAV1G_LOW_MEMORY_MODE_INFO == LowMemory::MODE_INFO.0);
    assert!(RAV1G_LOW_MEMORY_COEFS == LowMemory::COEFS.0);
    assert!(RAV1G_LOW_MEMORY_ALL == LowMemory::ALL.0);
    assert!(RAV1G_LOW_MEMORY_LATE_FRAME_BUFFER == LowMemory::LATE_FRAME_BUFFER.0);
    assert!(RAV1G_LOW_MEMORY_DEFAULT == LowMemory::DEFAULT.0);
    assert!(RAV1G_PARSER_OPTION_NO_LF_MASKS == crate::ParserOptions::NO_LF_MASKS);
    assert!(RAV1G_PARSER_OPTION_TILE_KEEPS_THREAD == crate::ParserOptions::TILE_KEEPS_THREAD);
    assert!(RAV1G_PARSER_OPTION_TIME_CALLS == crate::ParserOptions::TIME_CALLS);
    assert!(RAV1G_PARSER_OPTION_TEST_PANIC == crate::ParserOptions::TEST_PANIC);
    assert!(RAV1G_PARSER_OPTION_TEST_PANIC == crate::sys::AV1_PARSER_OPTION_TEST_PANIC);
    assert!(RAV1G_PARSER_OPTION_TEST_POOL_WAIT == crate::ParserOptions::TEST_POOL_WAIT);
    assert!(RAV1G_PARSER_OPTION_TEST_POOL_WAIT == crate::sys::AV1_PARSER_OPTION_TEST_POOL_WAIT);
    assert!(RAV1G_PARSER_OPTION_GPU_CDEF_LISTS == crate::ParserOptions::GPU_CDEF_LISTS);
    assert!(RAV1G_PARSER_OPTION_GPU_CDEF_LISTS == crate::sys::AV1_PARSER_OPTION_GPU_CDEF_LISTS);
    assert!(RAV1G_PARSER_OPTION_GPU_GRID == crate::ParserOptions::GPU_GRID);
    assert!(RAV1G_PARSER_OPTION_GPU_GRID == crate::sys::AV1_PARSER_OPTION_GPU_GRID);
    assert!(RAV1G_FRAMES_IN_PARSE_MAX == crate::sys::AV1_FRAMES_IN_PARSE_MAX);
    assert!(RAV1G_PARSER_OPTIONS_DEFAULT == crate::ParserOptions::DEFAULT);
    assert!(RAV1G_POISON_MODE_INFO == switches::Poison::ModeInfo as u32);
    assert!(RAV1G_POISON_BUFFERS == switches::Poison::Buffers as u32);
    assert!(RAV1G_MEMORY_GUARD_MARGIN == 48 << 20);
    assert!(RAV1G_MEMORY_GUARD_HEADROOM == 128 << 20);
    assert!(RAV1G_COLOR_PRIMARIES_BT709 == ColorPrimaries::BT709.0);
    assert!(RAV1G_COLOR_PRIMARIES_UNSPECIFIED == ColorPrimaries::UNSPECIFIED.0);
    assert!(RAV1G_COLOR_PRIMARIES_BT470BG == ColorPrimaries::BT470BG.0);
    assert!(RAV1G_COLOR_PRIMARIES_BT601 == ColorPrimaries::BT601.0);
    assert!(RAV1G_COLOR_PRIMARIES_BT2020 == ColorPrimaries::BT2020.0);
    assert!(RAV1G_COLOR_PRIMARIES_SMPTE432 == ColorPrimaries::SMPTE432.0);
    assert!(RAV1G_TRANSFER_BT709 == TransferCharacteristics::BT709.0);
    assert!(RAV1G_TRANSFER_UNSPECIFIED == TransferCharacteristics::UNSPECIFIED.0);
    assert!(RAV1G_TRANSFER_BT601 == TransferCharacteristics::BT601.0);
    assert!(RAV1G_TRANSFER_SRGB == TransferCharacteristics::SRGB.0);
    assert!(RAV1G_TRANSFER_BT2020_10BIT == TransferCharacteristics::BT2020_10BIT.0);
    assert!(RAV1G_TRANSFER_PQ == TransferCharacteristics::PQ.0);
    assert!(RAV1G_TRANSFER_HLG == TransferCharacteristics::HLG.0);
    assert!(RAV1G_MATRIX_BT709 == MatrixCoefficients::BT709.0);
    assert!(RAV1G_MATRIX_UNSPECIFIED == MatrixCoefficients::UNSPECIFIED.0);
    assert!(RAV1G_MATRIX_BT470BG == MatrixCoefficients::BT470BG.0);
    assert!(RAV1G_MATRIX_BT601 == MatrixCoefficients::BT601.0);
    assert!(RAV1G_MATRIX_BT2020_NCL == MatrixCoefficients::BT2020_NCL.0);
    assert!(RAV1G_CHROMA_SAMPLE_POSITION_UNKNOWN == crate::ChromaSamplePosition::Unknown as u8);
    assert!(RAV1G_CHROMA_SAMPLE_POSITION_VERTICAL == crate::ChromaSamplePosition::Vertical as u8);
    assert!(RAV1G_CHROMA_SAMPLE_POSITION_COLOCATED == crate::ChromaSamplePosition::Colocated as u8);
};

/// How a call ended.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rav1gStatus {
    Ok = 0,
    /// An error without a kind of its own; also a device or a pipeline state that could not be created.
    Error = 1,
    /// Memory could not be had, or the budget guard refused the creation.
    Memory = 2,
    AbiMismatch = 3,
    Incapable = 4,
    /// The stream is not one the decoder reads.
    UnsupportedBitstream = 5,
    /// The stream uses something the decoder does not have.
    UnsupportedFeature = 6,
    /// The data of a frame is damaged or cut, or a frame names a reference whose own decode failed. Not
    /// a frame whose references were never decoded (a start in the middle of a stream): that frame is
    /// skipped without an error (`rav1g_decoder_decode`).
    CorruptFrame = 7,
    InvalidParam = 8,
    /// A new sequence whose frames are larger, or have more bits a sample, than the decoder was created
    /// for. Nothing of the temporal unit was decoded: drain and destroy the decoder, create one for the
    /// new sequence (`rav1g_peek_stream_info` on the temporal unit), pass the temporal unit again.
    NeedsReconfigure = 10,
}

impl From<ErrorCode> for Rav1gStatus {
    fn from(code: ErrorCode) -> Rav1gStatus {
        match code {
            ErrorCode::Error => Rav1gStatus::Error,
            ErrorCode::Memory => Rav1gStatus::Memory,
            ErrorCode::AbiMismatch => Rav1gStatus::AbiMismatch,
            ErrorCode::Incapable => Rav1gStatus::Incapable,
            ErrorCode::UnsupportedBitstream => Rav1gStatus::UnsupportedBitstream,
            ErrorCode::UnsupportedFeature => Rav1gStatus::UnsupportedFeature,
            ErrorCode::CorruptFrame => Rav1gStatus::CorruptFrame,
            ErrorCode::InvalidParam => Rav1gStatus::InvalidParam,
            ErrorCode::NeedsReconfigure => Rav1gStatus::NeedsReconfigure,
        }
    }
}

/// A device for decoders: a D3D12 device, the direct queue the decoders submit to, and the decoder's
/// compute pipeline states on that device.
pub struct Rav1gDevice {
    device: Device,
}

/// A decoder.
pub struct Rav1gDecoder {
    decoder: Decoder,
    message: CString,
    detail: CString,
}

/// The colour description of a sequence header (`color_config` of the AV1 specification): what the
/// samples of its frames mean. The decoder does not use it; the application that shows the frames does
/// (docs/color.md).
///
/// The three code points are the numbers of the stream (AV1 specification 6.4.2, which are those of
/// ITU-T H.273), also values the specification reserves; the `RAV1G_COLOR_PRIMARIES_*`,
/// `RAV1G_TRANSFER_*` and `RAV1G_MATRIX_*` constants name the ones an application meets. The matrix and
/// the range are what the conversion to RGB needs. The transfer says what output the frames want: PQ
/// (with BT.2020 primaries: HDR10) an HDR10 output, HLG an HLG output or a conversion to PQ, the others
/// an SDR output.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rav1gColorInfo {
    /// The header has a colour description (`color_description_present_flag`). Without one the three
    /// code points are 2 (unspecified), and the application decides: what a container says, or BT.709.
    pub description_present: bool,
    /// `color_primaries`.
    pub primaries: u8,
    /// `transfer_characteristics`.
    pub transfer_characteristics: u8,
    /// `matrix_coefficients`: what turns luma and chroma into red, green and blue.
    pub matrix_coefficients: u8,
    /// `color_range`: true for full range (0 to 255 in 8 bits), false for limited range (luma 16 to
    /// 235, chroma 16 to 240 in 8 bits; times 4 in 10 bits). Always coded; it is needed with the matrix.
    pub full_range: bool,
    /// `chroma_sample_position`: `RAV1G_CHROMA_SAMPLE_POSITION_*`, 3 is reserved.
    pub chroma_sample_position: u8,
}

/// The mastering display colour volume of a frame (the metadata OBU `METADATA_TYPE_HDR_MDCV`, SMPTE ST
/// 2086), in the fixed point of the OBU. That is not the fixed point of `DXGI_HDR_METADATA_HDR10`: a
/// chromaticity is `value / 65536` here and `value / 50000` there, the largest luminance `value / 256`
/// cd/m² here and whole cd/m² there, the smallest `value / 16384` cd/m² here and `value / 10000` there
/// (docs/color.md has the conversion). The primaries are red, green, blue, in this order.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rav1gMasteringDisplay {
    /// The chromaticity (x, y) of red, green and blue, in 0.16 fixed point.
    pub primaries: [[u16; 2]; 3],
    /// The chromaticity (x, y) of the white point, in 0.16 fixed point.
    pub white_point: [u16; 2],
    /// The largest luminance in cd/m², in 24.8 fixed point.
    pub max_luminance: u32,
    /// The smallest luminance in cd/m², in 18.14 fixed point.
    pub min_luminance: u32,
}

/// The content light level of a frame (the metadata OBU `METADATA_TYPE_HDR_CLL`, CTA-861.3), in cd/m².
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rav1gContentLightLevel {
    /// MaxCLL: the brightest sample of the content.
    pub max_content_light_level: u16,
    /// MaxFALL: the highest average of a frame.
    pub max_frame_average_light_level: u16,
}

/// What the sequence header of a temporal unit says about the stream.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rav1gStreamInfo {
    /// Largest frame width and height of the sequence.
    pub width: u32,
    pub height: u32,
    /// Bits a sample: 8, 10 or 12; 0 when the temporal unit has no sequence header.
    pub bit_depth: u32,
    /// The temporal unit starts with a key frame.
    pub is_key_frame: bool,
    /// The sequence has a luma plane only.
    pub monochrome: bool,
    /// The colour description of the sequence header. Every `Rav1gFrame` has the one of its own
    /// sequence; HDR metadata is not in a sequence header and comes with the frames.
    pub color: Rav1gColorInfo,
    /// `film_grain_params_present` and `enable_superres` of the sequence header: its frames can have
    /// film grain, super-resolution. New in interface version 4 (`Rav1gSettings::stream`).
    pub film_grain_params_present: bool,
    pub enable_superres: bool,
}

impl From<&StreamInfo> for Rav1gStreamInfo {
    fn from(info: &StreamInfo) -> Rav1gStreamInfo {
        Rav1gStreamInfo {
            width: info.width,
            height: info.height,
            bit_depth: info.bit_depth,
            is_key_frame: info.is_key_frame,
            monochrome: info.monochrome,
            color: (&info.color).into(),
            film_grain_params_present: info.film_grain_params_present,
            enable_superres: info.enable_superres,
        }
    }
}

impl From<&Rav1gStreamInfo> for StreamInfo {
    fn from(info: &Rav1gStreamInfo) -> StreamInfo {
        StreamInfo {
            width: info.width,
            height: info.height,
            bit_depth: info.bit_depth,
            is_key_frame: info.is_key_frame,
            monochrome: info.monochrome,
            color: (&info.color).into(),
            film_grain_params_present: info.film_grain_params_present,
            enable_superres: info.enable_superres,
        }
    }
}

/// The samples of an output image.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rav1gImageFormat {
    /// One byte a sample; textures of R8.
    Bits8 = 0,
    /// Two bytes a sample, the 10 bits in the low bits; textures of R16.
    Bits10 = 1,
    /// Three samples of 10 bits packed into 32 bits (`Rav1gSettings::packed_10x3`); textures of
    /// R10G10B10A2 with a third of the width.
    Packed10x3 = 2,
    /// The semi-planar output (`RAV1G_OUTPUT_SEMI_PLANAR`) of an 8-bit frame: a luma plane and one
    /// chroma plane with U and V side by side, one byte a sample; one texture of `DXGI_FORMAT_NV12`.
    Nv12 = 3,
    /// The same for a 10-bit frame: two bytes a sample, the 10 bits in the high bits (the sample times
    /// 64); one texture of `DXGI_FORMAT_P010`.
    P010 = 4,
}

/// What the decoder needs an output image for: a frame that is going to be output.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rav1gImageRequest {
    /// Bytes of a buffer that takes the planes of the frame.
    pub buffer_size: usize,
    /// Luma samples of a row, and rows, of the frame. The texture of a semi-planar image
    /// (`Rav1gImageFormat::Nv12`, `Rav1gImageFormat::P010`) has both rounded up to even.
    pub width: u32,
    pub height: u32,
    pub format: Rav1gImageFormat,
}

/// An output image of the application: where the decoder's GPU writes a frame. A buffer that takes the
/// three planes one behind the other (to read the frame on the CPU), one texture per plane in the copy
/// destination state (to use it on the GPU), or both. The decoder holds a reference of each resource from
/// `Rav1gOutput::get_image` until it has handed the image back (`Rav1gOutput::frame`,
/// `Rav1gOutput::unused`).
///
/// With the semi-planar output (`RAV1G_OUTPUT_SEMI_PLANAR`; docs/output.md) the image is one texture,
/// `d3d12_textures[0]`: `DXGI_FORMAT_NV12` for a request of `Rav1gImageFormat::Nv12`, `DXGI_FORMAT_P010`
/// for one of `Rav1gImageFormat::P010`, of the width and height of the request, both rounded up to even,
/// with one mip level. It is in the state `D3D12_RESOURCE_STATE_COMMON` when `get_image` returns, and in
/// that state again when the frame is handed over; in between it is the decoder's. A texture created
/// with `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS` is written by the output pass itself, where the
/// device lets shaders write such a texture; any other is written by one copy a plane. It may be a
/// texture of another device or API (a D3D11 texture with a shared handle) that the application opened
/// on the decoder's device. A buffer, alone or next to the texture, gets the two planes one behind the
/// other, as `Rav1gFrame::planes` says.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rav1gImage {
    /// `ID3D12Resource *` of the buffer, or null.
    pub d3d12_buffer: *mut c_void,
    /// The mapping of the buffer, or null. Valid for `buffer_size` bytes while the decoder has the image.
    pub memory: *mut u8,
    /// Bytes of the buffer.
    pub buffer_size: usize,
    /// `ID3D12Resource *` of the textures of the luma, U and V plane, or null. With the semi-planar
    /// output the first is the NV12 or P010 texture and the other two are null.
    pub d3d12_textures: [*mut c_void; 3],
    /// The application's name for the image; the decoder only carries it.
    pub token: *mut c_void,
}

/// A decoded frame, in the image the application gave for it. Valid during `Rav1gOutput::frame`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rav1gFrame {
    /// The image, as `Rav1gOutput::get_image` filled it.
    pub image: Rav1gImage,
    /// Luma samples of a row, and rows.
    pub width: u32,
    pub height: u32,
    /// Bits a sample: 8 or 10.
    pub bit_depth: u32,
    /// The frame has a luma plane only.
    pub monochrome: bool,
    /// The samples are packed three to 32 bits (`Rav1gImageFormat::Packed10x3`).
    pub packed_10x3: bool,
    /// What was passed to `rav1g_decoder_decode` with the temporal unit of the frame.
    pub user_data: u64,
    /// The planes (luma, U, V) in the mapping of the image's buffer; null without a mapping, and for the
    /// chroma planes of a monochrome frame.
    ///
    /// A semi-planar frame (`format`) has two: the luma plane and the plane of U and V side by side
    /// (U first), the third is null. A monochrome frame has both too, with the middle value (128, or 512
    /// times 64) in the second.
    pub planes: [*const u8; 3],
    /// Bytes from one row of a plane to the next.
    pub strides: [u32; 3],
    /// The output fence of the decoder (`ID3D12Fence *`, the one of `rav1g_decoder_output_fence`: the
    /// same for every frame of a decoder), and the value it has when the command list that wrote the
    /// frame into its image has run. The value of a frame is larger than that of the frame before it.
    /// The frame is handed over when the list has completed, so the fence has reached the value; the
    /// pair is here for an application that orders its GPU work by fence, and for one that reads the
    /// image on another device or API: it opens the fence there (`Rav1gSettings::shared_fence`) and waits
    /// for the value on that device's queue (`ID3D11DeviceContext4::Wait`, `ID3D12CommandQueue::Wait`).
    /// The pointer is valid during the call (AddRef to keep it).
    ///
    /// Up to 0.2.159 this was the fence of the pipeline slot that decoded the frame, one of several.
    pub d3d12_fence: *mut c_void,
    pub fence_value: u64,
    /// The colour description of the frame's sequence header. A stream can change it with a new
    /// sequence, so every frame has the one that holds for it.
    pub color: Rav1gColorInfo,
    /// `mastering_display` is the mastering display colour volume that goes with the frame; false when
    /// the stream has sent none (the struct is zero then).
    ///
    /// Which frames a metadata OBU goes with: every frame from the OBU on, in decoding order, until
    /// another OBU of its kind replaces it or a sequence header that differs from the one before starts
    /// a new sequence; a frame that a later temporal unit shows again (`show_existing_frame`) has what
    /// holds when it is shown. So a frame has the metadata that is current for it, and an application
    /// that wants "the latest" takes it from the last frame it got.
    pub has_mastering_display: bool,
    /// `content_light` is the content light level that goes with the frame, by the same rule.
    pub has_content_light: bool,
    pub mastering_display: Rav1gMasteringDisplay,
    pub content_light: Rav1gContentLightLevel,
    /// The samples of the image, as the request for it said. New in 0.2.160, behind the other fields.
    pub format: Rav1gImageFormat,
    /// What the display pass did (`Rav1gSettings::display`): a `RAV1G_DISPLAY_TRANSFORM_*`, or
    /// `RAV1G_DISPLAY_TRANSFORM_NONE` (0) when the image is the frame itself. With a transform, `width`,
    /// `height`, `bit_depth` and `format` describe the image (the display size and depth), `monochrome`
    /// is false, `color` is BT.709 SDR (primaries, transfer and matrix 1, limited range, chroma sample
    /// position 1), and what was decoded is in `source_width`, `source_height` and `source_color`; the HDR
    /// metadata stays the stream's.
    ///
    /// New in interface version 2, with the three fields behind it.
    pub display_transform: u32,
    /// The frame that was decoded (after super-resolution): luma samples of a row, and rows. Without the
    /// display pass `width` and `height`.
    pub source_width: u32,
    pub source_height: u32,
    /// The colour description of the frame's sequence header, as the stream has it (not the assumed code
    /// points). Without the display pass `color`.
    pub source_color: Rav1gColorInfo,
    /// The source peak the display pass's tone map took for the frame, nits (`Rav1gDisplay`, "The source
    /// peak" in docs/integration.md): for PQ the HDR metadata's (MaxCLL, else the mastering display's
    /// largest luminance, the smaller of both, clamped to 400..10000) or the configured
    /// `source_peak_nits`; for HLG the configured one; 0 without a tone map (no display pass, SDR).
    ///
    /// New in interface version 3.
    pub display_source_peak_nits: f32,
}

/// The display pass (docs/integration.md, "The display pass"): every output image is the frame
/// downscaled to the display size (area weights in display-linear light) and tone-mapped or
/// gamut-converted to BT.709 SDR, written by one compute pass at the end of the frame's command list into
/// an NV12 or P010 texture of that size, in place of the frame itself. The decoded frames and the
/// reference frames are the same with and without it. `width` and `height` 0 (what
/// `rav1g_settings_default` sets) mean no display pass: the images are the frames, as in interface
/// version 1.
///
/// It needs `Rav1gSettings::output_kind` `RAV1G_OUTPUT_SEMI_PLANAR`, and images that are a texture alone
/// created with `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS` (no buffer: the pass writes the texture, no
/// copy does); another image fails the temporal unit with a "DISPLAY" log line. A device that lets no
/// shader write the format gets no decoder (`RAV1G_STATUS_INCAPABLE`). Zero in any field is its default.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Rav1gDisplay {
    /// The size of every image (`Rav1gImageRequest::width`, `height`), both rounded up to even, at most
    /// 16384. Any ratio to the frame works; exactly half (4K to 1080p), the same size (4K to 4K) and two
    /// thirds (4K to 1440p) of the frame in both are the fast paths.
    pub width: u32,
    pub height: u32,
    /// `RAV1G_DISPLAY_TRANSFORM_AUTO` (0), or a `RAV1G_DISPLAY_TRANSFORM_*` every frame takes whatever its
    /// colour description says.
    pub transform: u32,
    /// `RAV1G_TONE_CURVE_BT2390` (0 is the same) or `RAV1G_TONE_CURVE_HABLE` (not in this version).
    pub tone_curve: u32,
    /// The PQ and HLG light the EETF maps to the SDR range: 0 is 1000 nits; at most 10000. A PQ frame
    /// takes the peak of its HDR metadata instead when there is one (`max_cll_nits`; docs/integration.md,
    /// "The source peak"): this is the peak of HLG, and of PQ without metadata.
    pub source_peak_nits: f32,
    /// The SDR white: the EETF maps to 2.03 times it (203 nits for 100). 0 is 100 nits; up to 4926.
    pub target_white_nits: f32,
    /// Not in this version: 0 (another value is `RAV1G_STATUS_INCAPABLE`).
    pub desaturation: f32,
    /// The images' codes: 10 (`RAV1G_IMAGE_FORMAT_P010`), 8 (`RAV1G_IMAGE_FORMAT_NV12`), or 0: by
    /// `Rav1gSettings::bit_depth`, for every frame whatever its sequence's depth.
    pub depth: u32,
    /// The H.273 code points taken where the sequence header says "unspecified" (2), as an application
    /// merges what its container says: 0 for none (unspecified is BT.709 SDR then).
    pub assumed_primaries: u8,
    pub assumed_transfer_characteristics: u8,
    pub assumed_matrix_coefficients: u8,
    /// The AV1 `chroma_sample_position` taken where the header says 0 (unknown): 0 for none (unknown is
    /// between rows, as 1).
    pub assumed_chroma_sample_position: u8,
    /// The last quantisation: `RAV1G_DISPLAY_DITHER_AUTO` (0: an ordered dither for NV12, rounded P010),
    /// `RAV1G_DISPLAY_DITHER_OFF` (rounded) or `RAV1G_DISPLAY_DITHER_ORDERED` (dithered at either depth).
    /// The dither is a threshold at each output sample from the R2 lattice, the same for every frame
    /// (docs/integration.md, "The dither").
    pub dither: u32,
    /// The HDR metadata the application has for the stream (from its container, for example Matroska's
    /// MaxCLL and the mastering display's largest luminance), nits; 0 for none. The source peak of a PQ
    /// frame is MaxCLL, else the mastering display's largest luminance, the smaller of both when MaxCLL is
    /// above it, clamped to 400..10000 nits, else `source_peak_nits`; each value is the stream's (its
    /// metadata OBUs), and this one where the stream says nothing or 0: the stream wins, as for the
    /// assumed code points. `Rav1gFrame::display_source_peak_nits` says what a frame took.
    ///
    /// New in interface version 3, in place of two reserved fields.
    pub max_cll_nits: f32,
    pub mastering_max_nits: f32,
    /// Zero.
    pub reserved: [u32; 1],
}

impl From<&Rav1gDisplay> for Display {
    fn from(display: &Rav1gDisplay) -> Display {
        Display {
            width: display.width,
            height: display.height,
            transform: DisplayTransform::from_raw(display.transform),
            tone_curve: if display.tone_curve == RAV1G_TONE_CURVE_HABLE { ToneCurve::Hable } else { ToneCurve::Bt2390 },
            source_peak_nits: display.source_peak_nits,
            target_white_nits: display.target_white_nits,
            desaturation: display.desaturation,
            depth: display.depth,
            assumed_primaries: display.assumed_primaries,
            assumed_transfer_characteristics: display.assumed_transfer_characteristics,
            assumed_matrix_coefficients: display.assumed_matrix_coefficients,
            assumed_chroma_sample_position: display.assumed_chroma_sample_position,
            dither: match display.dither {
                RAV1G_DISPLAY_DITHER_OFF => crate::Dither::Off,
                RAV1G_DISPLAY_DITHER_ORDERED => crate::Dither::Ordered,
                _ => crate::Dither::Auto,
            },
            max_cll_nits: display.max_cll_nits,
            mastering_max_nits: display.mastering_max_nits,
        }
    }
}

/// What a `Rav1gDisplay` has that the decoder does not take, beyond what `Display` checks: a transform or
/// a tone curve it does not know, reserved fields that are not zero.
fn display_invalid(display: &Rav1gDisplay) -> Option<String> {
    if display.width == 0 && display.height == 0 {
        return None;
    }
    if display.transform > RAV1G_DISPLAY_TRANSFORM_HLG {
        return Some(format!("display: a transform of {}", display.transform));
    }
    if display.tone_curve > RAV1G_TONE_CURVE_HABLE {
        return Some(format!("display: a tone curve of {}", display.tone_curve));
    }
    if display.dither > RAV1G_DISPLAY_DITHER_ORDERED {
        return Some(format!("display: a dither of {}", display.dither));
    }
    (display.reserved != [0; 1]).then(|| String::from("display: reserved fields that are not zero"))
}

impl From<&ColorInfo> for Rav1gColorInfo {
    fn from(color: &ColorInfo) -> Rav1gColorInfo {
        Rav1gColorInfo {
            description_present: color.description_present,
            primaries: color.primaries.0,
            transfer_characteristics: color.transfer_characteristics.0,
            matrix_coefficients: color.matrix_coefficients.0,
            full_range: color.range == crate::ColorRange::Full,
            chroma_sample_position: color.chroma_sample_position as u8,
        }
    }
}

impl From<&Rav1gColorInfo> for ColorInfo {
    fn from(color: &Rav1gColorInfo) -> ColorInfo {
        ColorInfo {
            description_present: color.description_present,
            primaries: ColorPrimaries(color.primaries),
            transfer_characteristics: TransferCharacteristics(color.transfer_characteristics),
            matrix_coefficients: MatrixCoefficients(color.matrix_coefficients),
            range: if color.full_range { crate::ColorRange::Full } else { crate::ColorRange::Limited },
            chroma_sample_position: crate::ChromaSamplePosition::from_raw(color.chroma_sample_position),
        }
    }
}

impl From<&MasteringDisplay> for Rav1gMasteringDisplay {
    fn from(display: &MasteringDisplay) -> Rav1gMasteringDisplay {
        Rav1gMasteringDisplay {
            primaries: display.primaries,
            white_point: display.white_point,
            max_luminance: display.max_luminance,
            min_luminance: display.min_luminance,
        }
    }
}

impl From<&Rav1gMasteringDisplay> for MasteringDisplay {
    fn from(display: &Rav1gMasteringDisplay) -> MasteringDisplay {
        MasteringDisplay {
            primaries: display.primaries,
            white_point: display.white_point,
            max_luminance: display.max_luminance,
            min_luminance: display.min_luminance,
        }
    }
}

impl From<&ContentLightLevel> for Rav1gContentLightLevel {
    fn from(light: &ContentLightLevel) -> Rav1gContentLightLevel {
        Rav1gContentLightLevel {
            max_content_light_level: light.max_content_light_level,
            max_frame_average_light_level: light.max_frame_average_light_level,
        }
    }
}

impl From<&Rav1gContentLightLevel> for ContentLightLevel {
    fn from(light: &Rav1gContentLightLevel) -> ContentLightLevel {
        ContentLightLevel {
            max_content_light_level: light.max_content_light_level,
            max_frame_average_light_level: light.max_frame_average_light_level,
        }
    }
}

/// The output of a decoder: where it gets its images and puts its frames. `get_image` is called on the
/// thread that calls `rav1g_decoder_decode` or, with more than one frame in parse, on a thread of the
/// decoder; `unused` on the thread that asked for the image, or on the decoder's completion thread for the
/// image of a frame a flush dropped (`rav1g_decoder_flush`); `frame` and `end_of_frames` on the completion
/// thread. `get_image` and `frame` are needed.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rav1gOutput {
    /// Passed to every callback.
    pub context: *mut c_void,
    /// An image for a frame that is going to be output: fills `image` and returns 0, or returns another
    /// value: the frame is then not output. It is decoded all the same (a reference of the frames behind
    /// it, which decode as ever), and `rav1g_decoder_decode` (with more than one frame in parse a later
    /// call or `rav1g_decoder_drain`) returns `RAV1G_STATUS_MEMORY` ("Failed to allocate output frame.")
    /// for it. The call may wait until the application has an image free; the decoder then waits with
    /// it. An application that seeks lets a waiting call return non-zero, then calls
    /// `rav1g_decoder_flush` (docs/integration.md).
    pub get_image: Option<
        unsafe extern "C" fn(context: *mut c_void, request: *const Rav1gImageRequest, image: *mut Rav1gImage) -> i32,
    >,
    /// A frame is ready: the GPU has written it into its image. Frames arrive in output order. The image
    /// is the application's again when the call returns.
    pub frame: Option<unsafe extern "C" fn(context: *mut c_void, frame: *const Rav1gFrame)>,
    /// An image the decoder took and did not write a frame into, or the image of a frame a flush dropped
    /// (when the GPU is through with it); `token` is `Rav1gImage::token`.
    pub unused: Option<unsafe extern "C" fn(context: *mut c_void, token: *mut c_void)>,
    /// Every frame that was submitted before a drain has been handed over. A flush does not call it.
    pub end_of_frames: Option<unsafe extern "C" fn(context: *mut c_void)>,
}

/// What a decoder is created with. `rav1g_settings_default` fills the defaults.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rav1gSettings {
    /// The frame size the buffers are made for: the largest frame of the sequence
    /// (`rav1g_peek_stream_info`). The decoder rounds both up to a multiple of 128.
    pub width: u32,
    pub height: u32,
    /// 8 for a decoder with 8-bit frame buffers (an 8-bit stream), 10 otherwise.
    pub bit_depth: u32,
    /// The threads that parse: the tiles of a frame and, with more than one frame in parse, the frames;
    /// at most 8. 0 is the default, by the frame size the decoder is created for: 1 up to 2560x1440, 4
    /// above.
    pub threads: u32,
    /// Pipeline slots: frames that can be between the start of their CPU decode and the end of their GPU
    /// work at the same time, 2 to 4. 0 is the default: four above 2560x1440, else one more than
    /// frames in parse, at most four.
    /// Each slot has buffers of its own.
    pub frame_slots: u32,
    /// The memory reductions: `RAV1G_LOW_MEMORY_DEFAULT`, which `rav1g_settings_default` sets, or the
    /// parts wanted added up, 0 for none.
    pub low_memory: u32,
    /// 10-bit frames are put out with three samples packed into 32 bits.
    pub packed_10x3: bool,
    /// The frame of every spatial layer of a temporal unit is output, instead of the highest one.
    pub output_all_layers: bool,
    /// The operating point of a stream with layers.
    pub operating_point: u32,
    /// Not used: 0. Up to 0.2.157 this was `parser`, the choice between the parse pass of rav1d
    /// (`RAV1G_PARSER_RAV1D`, 1, the default) and the entropy decoder of libaom (`RAV1G_PARSER_LIBAOM`,
    /// 0). That entropy decoder is no longer in the library, the two constants are gone, and every
    /// decoder parses with rav1d whatever this field holds. The field keeps its place, so the fields
    /// behind it are where they were: an application that set `parser` deletes the assignment, one that
    /// did not changes nothing.
    pub reserved_parser: u32,
    /// `RAV1G_PARSER_OPTION_*` values added up: `RAV1G_PARSER_OPTIONS_DEFAULT`
    /// by default; 0 for none.
    pub parser_options: u32,
    /// Frames whose parse may run at the same time: 1 to
    /// `RAV1G_FRAMES_IN_PARSE_MAX`, and never more than the threads. 0 is the default: as many as the
    /// threads, at most `RAV1G_FRAMES_IN_PARSE_MAX` and at most the pipeline slots, for a decoder that is
    /// created for frames above 2560x1440 with at least 2 threads and 3 or more pipeline slots, else 1.
    ///
    /// With 1, `rav1g_decoder_decode` returns when the frames of its data are parsed, recorded and
    /// submitted. With more it returns when their parse has begun; the frames are parsed on the
    /// decoder's threads next to those of the next calls, and a thread of the decoder records and
    /// submits them in decode order. The frames and their order are the same. What an application sees
    /// of it: the error of a frame comes back from a later `rav1g_decoder_decode` or from
    /// `rav1g_decoder_drain`, and `Rav1gOutput::get_image` is called on a thread of the decoder.
    ///
    /// A frame in parse holds a pipeline slot, so more frames in parse want more slots
    /// (`frame_slots`). When `memory_available` says that the decoder with those slots would not
    /// leave `memory_headroom`, the decoder is created with fewer slots and frames in parse, and says
    /// so in "MEMORY headroom" log lines: asking for frames in parse or slots never makes a creation
    /// fail that would work without. `rav1g_decoder_configuration` says what was created.
    pub frames_in_parse: u32,
    /// The budget guard, or null. On a console an application that goes over its memory limit loses its
    /// D3D12 device, so with this callback the decoder asks before it allocates. The callback returns the
    /// bytes the decoder may still take: what the application has left of its limit, less what it is
    /// going to allocate itself (output images that do not exist yet), or a negative value when that is
    /// not known. A creation whose device buffers would leave less than `RAV1G_MEMORY_GUARD_MARGIN` is
    /// refused (`Rav1gStatus::Memory`, a "MEMORY REFUSED" log line), and so is a palette buffer that would
    /// leave less than a third of that (a decode error). A decoder that begins with small pools
    /// (`RAV1G_LOW_MEMORY_MODE_INFO` with `RAV1G_LOW_MEMORY_COEFS`, part of the default above 1920x1088) is counted
    /// with the larger ones a stream may move it to, here and for `memory_headroom`. The callback is called with
    /// `memory_available_context` on the threads that create, use and destroy the decoder and on the decoder's own
    /// threads (a buffer that grows while frames are parsed or recorded), for one decoder never by two threads at a
    /// time.
    pub memory_available: Option<unsafe extern "C" fn(context: *mut c_void) -> i64>,
    pub memory_available_context: *mut c_void,
    /// With `memory_available`: the bytes a creation should leave of what the callback returns, behind
    /// its device buffers, so that the frames are not slowed by the memory running out (in a console
    /// app with 1 GiB a 4K decoder that left 77 MiB ran at 19.5 frames a second, one that left 128 MiB
    /// at 45.7). 0 is the default, `RAV1G_MEMORY_GUARD_HEADROOM`; a value below
    /// `RAV1G_MEMORY_GUARD_MARGIN` is that margin. A decoder that would leave less is not refused: it
    /// is created with one slot less at a time down to 2, and at most one frame in parse less than
    /// slots (4 slots, then 2 frames in parse and 3 slots, then 1 frame in parse and 2 slots), the
    /// first that leaves the headroom, or the smallest; that one is refused only for
    /// `RAV1G_MEMORY_GUARD_MARGIN`. "MEMORY headroom" log lines say what was compared, and
    /// `rav1g_decoder_configuration` what was created. The callback has to hold back what the
    /// application itself still allocates for the frames that come out (see `memory_available`): the
    /// headroom is what stays free when all of that exists.
    ///
    /// New in 0.2.157: a field behind `memory_available_context`. An application that fills the
    /// settings with `rav1g_settings_default` only has to be compiled with this header.
    pub memory_headroom: u64,
    /// What the output images are: `RAV1G_OUTPUT_PLANES` (0, the default) or
    /// `RAV1G_OUTPUT_SEMI_PLANAR`, one NV12 or P010 texture for a frame, which the output pass writes
    /// (docs/output.md). `Rav1gImageRequest::format` then says which of the two a frame needs.
    ///
    /// New in 0.2.160, with `shared_fence`: two fields behind `memory_headroom`. An application that
    /// fills the settings with `rav1g_settings_default` only has to be compiled with this header.
    pub output_kind: u32,
    /// The output fence (`rav1g_decoder_output_fence`, `Rav1gFrame::d3d12_fence`) is created with
    /// `D3D12_FENCE_FLAG_SHARED`: the application can make a handle of it
    /// (`ID3D12Device::CreateSharedHandle`) and open it on another device, a D3D11 device among them
    /// (`ID3D11Device5::OpenSharedFence`), to wait there for the frames it reads there.
    pub shared_fence: bool,
    /// The output of the decoder.
    pub output: Rav1gOutput,
    /// The display pass: the images at the display size, tone-mapped to BT.709 SDR. Zero (what
    /// `rav1g_settings_default` sets) is none. New in interface version 2, behind `output`.
    pub display: Rav1gDisplay,
    /// What `rav1g_peek_stream_info` says of the temporal unit with the key frame the decoder starts
    /// with. Its bit depth, colour, film grain and super-resolution say which pipeline states the
    /// creation compiles when the device has not prepared them (`Rav1gDeviceSettings::prepare`;
    /// docs/integration.md, "Preparing the pipeline states"); the scaled-reference states of its depth
    /// are compiled in the background behind it. A `bit_depth` of 0 (what `rav1g_settings_default` sets)
    /// is not known: the creation then waits for every state the other settings allow (both bit depths
    /// when `bit_depth` is above 8, the three display modes, film grain, super-resolution). The frames
    /// are the same either way. New in interface version 4, behind `display`.
    pub stream: Rav1gStreamInfo,
}

/// What a decoder was created with, where its settings left the choice to it
/// (`rav1g_decoder_configuration`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rav1gConfiguration {
    /// The threads that parse (`Rav1gSettings::threads`).
    pub threads: u32,
    /// The frames whose parse may run at the same time (`Rav1gSettings::frames_in_parse`): what the
    /// settings asked for or the default, unless the budget guard found that the decoder would not
    /// leave the headroom, and then fewer (`Rav1gSettings::memory_headroom`).
    pub frames_in_parse: u32,
    /// The pipeline slots (`Rav1gSettings::frame_slots`), or fewer for the same reason.
    pub frame_slots: u32,
    /// The bytes of the device buffers the creation allocated.
    pub device_size: usize,
}

/// What a decoder of some settings takes.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rav1gMemoryRequirements {
    /// Bytes of host memory, which the decoder allocates at creation, before it asks
    /// `Rav1gSettings::memory_available`: the pool of the entropy decoder and the decoder itself.
    pub host_size: usize,
    /// Bytes of the device buffers the creation allocates: those of the decoder the settings ask for.
    /// The decoder that is created may have fewer slots and take less (`Rav1gSettings::frames_in_parse`,
    /// `rav1g_decoder_configuration`).
    pub device_size: usize,
    /// Bytes of the device buffers that are only created when a stream needs them: one palette buffer per
    /// pipeline slot, what the buffers of the stages that are created with a part of their worst case
    /// grow by on a frame that writes more blocks, and larger pools. An estimate, not a limit: what a frame needs is
    /// held against `Rav1gSettings::memory_available` when it needs it.
    pub device_size_deferred: usize,
}

/// A record of the timing run (`av1_perf_frame` of `dx/av1_perf.h` in the decoder's sources).
pub type Rav1gPerfCallback = Option<unsafe extern "C" fn(context: *mut c_void, frame: *const av1_perf_frame)>;
/// The buffers behind a GPU stage of a frame (`av1_stage_dump` of `dx/av1_perf.h`).
pub type Rav1gStageDumpCallback = Option<unsafe extern "C" fn(context: *mut c_void, dump: *const av1_stage_dump)>;
/// A log line of the decoder.
pub type Rav1gLogCallback = Option<unsafe extern "C" fn(context: *mut c_void, is_error: bool, line: *const c_char)>;

/// A context pointer of the application, carried into a callback on another thread.
#[derive(Clone, Copy)]
struct Context(*mut c_void);

// SAFETY: the pointer is only handed back to the application's callback, which the interface says is
// called from the decoder's threads.
unsafe impl Send for Context {}
unsafe impl Sync for Context {}

fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', " ")).unwrap_or_default()
}

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

fn set_last_error(error: &Error) -> Rav1gStatus {
    LAST_ERROR.with(|last| *last.borrow_mut() = c_string(&error.to_string()));
    error.code.into()
}

/// The text of the last error on this thread of a call that has no decoder to ask:
/// `rav1g_device_create`, `rav1g_device_wait_pipelines`, `rav1g_decoder_create`. For a creation the
/// budget guard refused or that ran out of memory it ends with the decoder's "MEMORY REFUSED" or
/// "MEMORY FAILED" line. Valid until the next such call on the thread.
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_last_error() -> *const c_char {
    LAST_ERROR.with(|last| last.borrow().as_ptr())
}

/// The version of the interface of this header: raised whenever a declaration of `rav1g.h` changes (a
/// struct, an enum, a function), and not for a constant, a comment or a change inside the library.
/// `rav1g_abi_version` returns the value the library was built with; an application that loads the
/// library at run time compares the two and refuses a library with another value.
pub const RAV1G_ABI_VERSION: u32 = 4;

/// `RAV1G_ABI_VERSION` of the `rav1g.h` the library was built with. A loader compares it with the
/// constant of the header it was compiled with before it uses anything else of the library.
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_abi_version() -> u32 {
    RAV1G_ABI_VERSION
}

/// The version of the library and what it was built with, for a log:
/// "rav1g 0.4.0, the Rust host; entropy decoder: MSVC, /GL, DLL runtime; shaders: DXC 1.9.2602.17 cs_6_0".
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_version() -> *const c_char {
    static TEXT: std::sync::OnceLock<CString> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| {
        c_string(&format!(
            "rav1g {}, the Rust host; entropy decoder: rav1d (Rust, assembly), {}; shaders: {}",
            env!("CARGO_PKG_VERSION"),
            crate::sys::RUNTIME,
            crate::sys::SHADER_SET
        ))
    })
    .as_ptr()
}

/// Reads the sequence header of a temporal unit, without a decoder.
///
/// # Safety
/// `data` is valid for `size` bytes; `info` is valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_peek_stream_info(
    data: *const u8,
    size: usize,
    info: *mut Rav1gStreamInfo,
) -> Rav1gStatus {
    if data.is_null() || info.is_null() {
        return Rav1gStatus::InvalidParam;
    }
    // SAFETY: the caller's contract.
    match crate::peek_stream_info(unsafe { std::slice::from_raw_parts(data, size) }) {
        Ok(si) => {
            // SAFETY: the caller's contract.
            unsafe {
                *info = (&si).into();
            }
            Rav1gStatus::Ok
        }
        Err(error) => error.code.into(),
    }
}

/// The colour of a frame, or of a stream, as one line for a log:
///
/// "primaries 9 (BT.2020) transfer 16 (PQ) matrix 9 (BT.2020 NCL) range limited chroma pos 2 (colocated);
/// MDCV R 0.6800,0.3200 G 0.2650,0.6900 B 0.1500,0.0600 W 0.3127,0.3290 L 0.0050..1000 cd/m2 [44564,20972
/// 17367,45220 9830,3932 20493,21561 256000 82]; CLL 1000/400"
///
/// The code points with their names, ", no colour description" behind them when the header has none;
/// the mastering display in its units (x,y of red, green, blue and the white point, the smallest and the
/// largest luminance) and, in brackets, as the numbers of the OBU; MaxCLL/MaxFALL. "no MDCV" and "no CLL"
/// for a null pointer. Writes the text with its terminating zero into `text`, cut to `size` bytes, and
/// returns the length of the whole text without the zero.
///
/// # Safety
/// `color` is valid; `mastering_display` and `content_light` are null or valid; `text` is valid for
/// writing `size` bytes, or `size` is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_color_text(
    color: *const Rav1gColorInfo,
    mastering_display: *const Rav1gMasteringDisplay,
    content_light: *const Rav1gContentLightLevel,
    text: *mut c_char,
    size: usize,
) -> usize {
    // SAFETY: the caller's contract.
    let Some(color) = (unsafe { color.as_ref() }) else {
        return 0;
    };
    // SAFETY: the caller's contract.
    let (mastering_display, content_light) = unsafe { (mastering_display.as_ref(), content_light.as_ref()) };
    let line = crate::color_text(
        &color.into(),
        mastering_display.map(Into::into).as_ref(),
        content_light.map(Into::into).as_ref(),
    );
    if !text.is_null() && size > 0 {
        let count = line.len().min(size - 1);
        // SAFETY: the caller's contract: `count + 1 <= size` bytes are written.
        unsafe {
            std::ptr::copy_nonoverlapping(line.as_ptr(), text.cast::<u8>(), count);
            text.add(count).write(0);
        }
    }
    line.len()
}

/// A device for decoders. `d3d12_device` is the application's `ID3D12Device *`, or null for a device of
/// the decoder's own on the first hardware adapter; `d3d12_queue` is the direct `ID3D12CommandQueue *` the
/// decoders submit to, or null for a queue of the decoder's own. Every compute pipeline state of the
/// decoder is created, on `pipeline_threads` threads (6 at most) while the call returns
/// (`rav1g_device_wait_pipelines`), or by this call with 0: `rav1g_device_create_with_settings` with
/// `RAV1G_PREPARE_ALL`. Null when the device, the queue or a pipeline layout could not be created, or the
/// device does not support Shader Model 6.0 (`rav1g_last_error`).
///
/// # Safety
/// The pointers are null or valid interfaces of the kinds named.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_device_create(
    d3d12_device: *mut c_void,
    d3d12_queue: *mut c_void,
    pipeline_threads: u32,
) -> *mut Rav1gDevice {
    let settings = Rav1gDeviceSettings { pipeline_threads, prepare: RAV1G_PREPARE_ALL, reserved: [0; 6] };
    // SAFETY: the caller's contract.
    unsafe { rav1g_device_create_with_settings(d3d12_device, d3d12_queue, &settings) }
}

/// What a device is created with (`rav1g_device_create_with_settings`). Zero in every field but
/// `pipeline_threads` is the device of `rav1g_device_create`. New in interface version 4.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rav1gDeviceSettings {
    /// Up to 6 workers prepare states at the lowest priority (the console gains nothing beyond 4).
    /// A decoder creation helps compile only what its stream needs. Workers run above normal for
    /// those states. One worker finishes the rest at the lowest priority. With 0 the device and
    /// decoder creations compile their own states on the calling thread.
    pub pipeline_threads: u32,
    /// Which states are compiled at the creation, and which first. `RAV1G_PREPARE_ALL` (0): every state.
    /// The `RAV1G_PREPARE_*` bits of the streams the application is likely to play: every state, those
    /// first, so a decoder created meanwhile waits less. The bits with `RAV1G_PREPARE_ONLY`: only those,
    /// for a shorter creation that takes less memory. A decoder creation compiles what its stream needs
    /// that is not prepared and waits only for that (`Rav1gSettings::stream`); a state a later frame needs
    /// is compiled then, the frame waiting for it. No state is ever used before it exists, and the frames
    /// are the same either way (docs/integration.md, "Preparing the pipeline states").
    pub prepare: u32,
    /// Zero.
    pub reserved: [u32; 6],
}

/// `rav1g_device_create` with the pipeline states of `settings` prepared. Null as there, and for a
/// `prepare` with a bit that is not a `RAV1G_PREPARE_*` or a nonzero reserved field
/// (`rav1g_last_error`).
///
/// # Safety
/// The pointers are null or valid interfaces of the kinds named; `settings` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_device_create_with_settings(
    d3d12_device: *mut c_void,
    d3d12_queue: *mut c_void,
    settings: *const Rav1gDeviceSettings,
) -> *mut Rav1gDevice {
    // SAFETY: the caller's contract.
    let Some(settings) = (unsafe { settings.as_ref() }) else {
        set_last_error(&Error::new(ErrorCode::InvalidParam, "no device settings"));
        return std::ptr::null_mut();
    };
    if settings.reserved.iter().any(|&word| word != 0) {
        set_last_error(&Error::new(ErrorCode::InvalidParam, "Rav1gDeviceSettings::reserved is not zero"));
        return std::ptr::null_mut();
    }
    let settings = DeviceSettings { pipeline_threads: settings.pipeline_threads, prepare: Prepare(settings.prepare) };
    let device = if d3d12_device.is_null() {
        Device::new_with(&settings)
    } else {
        // SAFETY: the caller's contract.
        unsafe { Device::from_raw_settings(d3d12_device, d3d12_queue, &settings) }
    };
    match device {
        Ok(device) => Box::into_raw(Box::new(Rav1gDevice { device })),
        Err(error) => {
            set_last_error(&error);
            std::ptr::null_mut()
        }
    }
}

/// Waits for all states in `Rav1gDeviceSettings::prepare` and reports an error if any failed.
/// Leaves workers at their current priority. The caller compiles only if no worker can take the
/// work. A decoder can start without this call and waits only for the states its stream needs.
///
/// # Safety
/// `device` is a device of `rav1g_device_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_device_wait_pipelines(device: *const Rav1gDevice) -> Rav1gStatus {
    // SAFETY: the caller's contract.
    let Some(device) = (unsafe { device.as_ref() }) else {
        return Rav1gStatus::InvalidParam;
    };
    match device.device.wait_pipelines() {
        Ok(()) => Rav1gStatus::Ok,
        Err(error) => set_last_error(&error),
    }
}

/// The `ID3D12Device *` of the device; no reference is added.
///
/// # Safety
/// `device` is a device of `rav1g_device_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_device_d3d12_device(device: *const Rav1gDevice) -> *mut c_void {
    // SAFETY: the caller's contract.
    unsafe { device.as_ref() }.map_or(std::ptr::null_mut(), |device| device.device.d3d12_device().as_raw())
}

/// The `ID3D12CommandQueue *` the decoders of the device submit to; no reference is added.
///
/// # Safety
/// `device` is a device of `rav1g_device_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_device_d3d12_queue(device: *const Rav1gDevice) -> *mut c_void {
    // SAFETY: the caller's contract.
    unsafe { device.as_ref() }.map_or(std::ptr::null_mut(), |device| device.device.d3d12_queue().as_raw())
}

/// Releases the application's handle of a device. The D3D12 device, the queue and the pipeline states
/// live until the last decoder of the device is destroyed.
///
/// # Safety
/// `device` is null or a device of `rav1g_device_create`, which is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_device_destroy(device: *mut Rav1gDevice) {
    if !device.is_null() {
        // SAFETY: the caller's contract: the box of rav1g_device_create.
        drop(unsafe { Box::from_raw(device) });
    }
}

/// One log line with the video memory of the adapter of an `ID3D12Device *` ("MEMORY dxgi `label`: ...").
///
/// # Safety
/// `d3d12_device` is null or a valid `ID3D12Device *`; `label` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_log_video_memory(d3d12_device: *mut c_void, label: *const c_char) {
    // SAFETY: the caller's contract.
    unsafe { crate::host::av1_log_video_memory_now(d3d12_device, label) };
}

/// The defaults: a decoder for 8-bit 1920x1088 frames with the shared back buffer, the parse pass of
/// rav1d as its parser (with `RAV1G_PARSER_OPTIONS_DEFAULT`), no budget guard, and
/// no output (the application sets `output`). Its threads, frames in parse and pipeline slots are 0, the
/// defaults for the frame size the application then sets: one thread, one frame in parse and two slots
/// up to 2560x1440; above, four threads and, where the slots fit, four frames in parse with four slots.
///
/// # Safety
/// `settings` is valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_settings_default(settings: *mut Rav1gSettings) {
    if settings.is_null() {
        return;
    }
    let defaults = Settings::default();
    // SAFETY: the caller's contract.
    unsafe {
        *settings = Rav1gSettings {
            width: defaults.width,
            height: defaults.height,
            bit_depth: defaults.bit_depth,
            threads: defaults.threads,
            frame_slots: defaults.frame_slots,
            low_memory: defaults.low_memory.0,
            packed_10x3: defaults.packed_10x3,
            output_all_layers: defaults.output_all_layers,
            operating_point: defaults.operating_point,
            reserved_parser: 0,
            parser_options: defaults.parser_options.bits(),
            frames_in_parse: defaults.frames_in_parse,
            memory_available: None,
            memory_available_context: std::ptr::null_mut(),
            memory_headroom: defaults.memory_headroom,
            output_kind: RAV1G_OUTPUT_PLANES,
            shared_fence: false,
            output: Rav1gOutput {
                context: std::ptr::null_mut(),
                get_image: None,
                frame: None,
                unused: None,
                end_of_frames: None,
            },
            display: Rav1gDisplay::default(),
            stream: Rav1gStreamInfo::default(),
        };
    }
}

fn settings_of(settings: &Rav1gSettings) -> Settings {
    let context = Context(settings.memory_available_context);
    Settings {
        width: settings.width,
        height: settings.height,
        bit_depth: settings.bit_depth,
        threads: settings.threads,
        frames_in_parse: settings.frames_in_parse,
        frame_slots: settings.frame_slots,
        low_memory: LowMemory(settings.low_memory),
        packed_10x3: settings.packed_10x3,
        output_kind: if settings.output_kind == RAV1G_OUTPUT_SEMI_PLANAR {
            OutputKind::SemiPlanar
        } else {
            OutputKind::Planes
        },
        shared_fence: settings.shared_fence,
        operating_point: settings.operating_point,
        output_all_layers: settings.output_all_layers,
        parser_options: crate::ParserOptions::from_bits(settings.parser_options),
        memory_available: settings.memory_available.map(|available| -> crate::MemoryAvailable {
            Arc::new(move || {
                let context = context;
                // SAFETY: the application's callback with its context, as the interface says.
                u64::try_from(unsafe { available(context.0) }).ok()
            })
        }),
        memory_headroom: settings.memory_headroom,
        display: (&settings.display).into(),
        stream: (settings.stream.bit_depth != 0).then(|| (&settings.stream).into()),
    }
}

/// The memory a decoder of some settings takes.
///
/// # Safety
/// `settings` is valid; `requirements` is valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_memory_requirements(
    settings: *const Rav1gSettings,
    requirements: *mut Rav1gMemoryRequirements,
) {
    // SAFETY: the caller's contract.
    let (Some(settings), Some(requirements)) = (unsafe { settings.as_ref() }, unsafe { requirements.as_mut() }) else {
        return;
    };
    let memory = settings_of(settings).memory_requirements();
    *requirements = Rav1gMemoryRequirements {
        host_size: memory.host_size,
        device_size: memory.device_size,
        device_size_deferred: memory.device_size_deferred,
    };
}

/// The application's output callbacks as the output of a decoder.
struct CallbackOutput(Rav1gOutput);

// SAFETY: the interface says that the callbacks are called from the decoder's threads with the context.
unsafe impl Send for CallbackOutput {}
unsafe impl Sync for CallbackOutput {}

impl Output for CallbackOutput {
    fn image(&self, request: &ImageRequest) -> Option<OutputImage> {
        let request = Rav1gImageRequest {
            buffer_size: request.buffer_size,
            width: request.width,
            height: request.height,
            format: match request.format {
                ImageFormat::Bits8 => Rav1gImageFormat::Bits8,
                ImageFormat::Bits10 => Rav1gImageFormat::Bits10,
                ImageFormat::Packed10x3 => Rav1gImageFormat::Packed10x3,
                ImageFormat::Nv12 => Rav1gImageFormat::Nv12,
                ImageFormat::P010 => Rav1gImageFormat::P010,
            },
        };
        let mut image = Rav1gImage {
            d3d12_buffer: std::ptr::null_mut(),
            memory: std::ptr::null_mut(),
            buffer_size: 0,
            d3d12_textures: [std::ptr::null_mut(); 3],
            token: std::ptr::null_mut(),
        };
        // SAFETY: the application's callback, called as the interface says.
        if unsafe { (self.0.get_image?)(self.0.context, &request, &mut image) } != 0 {
            return None;
        }
        // SAFETY: the application's resources: null or valid `ID3D12Resource *`; a reference of each is
        // taken for as long as the decoder has the image.
        let resource = |raw: &*mut c_void| unsafe { ID3D12Resource::from_raw_borrowed(raw) }.cloned();
        Some(OutputImage {
            buffer: resource(&image.d3d12_buffer),
            memory: image.memory,
            buffer_size: image.buffer_size,
            textures: [
                resource(&image.d3d12_textures[0]),
                resource(&image.d3d12_textures[1]),
                resource(&image.d3d12_textures[2]),
            ],
            token: image.token as usize,
        })
    }

    fn frame(&self, frame: Frame) {
        let Some(callback) = self.0.frame else {
            return;
        };
        let raw = |resource: Option<&ID3D12Resource>| resource.map_or(std::ptr::null_mut(), Interface::as_raw);
        let semi_planar = frame.format.is_semi_planar();
        let plane = |index: usize| {
            if frame.image.memory.is_null()
                || (index > 0 && frame.monochrome && !semi_planar)
                || (index > 1 && semi_planar)
            {
                std::ptr::null()
            } else {
                frame.image.memory.wrapping_add(frame.offsets[index]).cast_const()
            }
        };
        let fence = frame.d3d12_fence();
        let c_frame = Rav1gFrame {
            image: Rav1gImage {
                d3d12_buffer: raw(frame.image.d3d12_buffer()),
                memory: frame.image.memory,
                buffer_size: frame.image.buffer_size,
                d3d12_textures: [
                    raw(frame.image.d3d12_texture(0)),
                    raw(frame.image.d3d12_texture(1)),
                    raw(frame.image.d3d12_texture(2)),
                ],
                token: frame.image.token as *mut c_void,
            },
            width: frame.width,
            height: frame.height,
            bit_depth: frame.bit_depth,
            monochrome: frame.monochrome,
            packed_10x3: frame.packed_10x3,
            user_data: frame.user_data,
            planes: [plane(0), plane(1), plane(2)],
            strides: [frame.strides[0] as u32, frame.strides[1] as u32, frame.strides[2] as u32],
            d3d12_fence: fence.map_or(std::ptr::null_mut(), |(fence, _)| fence.as_raw()),
            fence_value: fence.map_or(0, |(_, value)| value),
            color: (&frame.color).into(),
            has_mastering_display: frame.mastering_display.is_some(),
            has_content_light: frame.content_light.is_some(),
            mastering_display: frame.mastering_display.as_ref().map(Into::into).unwrap_or_default(),
            content_light: frame.content_light.as_ref().map(Into::into).unwrap_or_default(),
            format: match frame.format {
                ImageFormat::Bits8 => Rav1gImageFormat::Bits8,
                ImageFormat::Bits10 => Rav1gImageFormat::Bits10,
                ImageFormat::Packed10x3 => Rav1gImageFormat::Packed10x3,
                ImageFormat::Nv12 => Rav1gImageFormat::Nv12,
                ImageFormat::P010 => Rav1gImageFormat::P010,
            },
            display_transform: frame.display_transform.map_or(RAV1G_DISPLAY_TRANSFORM_NONE, |t| t as u32),
            source_width: frame.source_width,
            source_height: frame.source_height,
            source_color: (&frame.source_color).into(),
            display_source_peak_nits: frame.display_source_peak_nits,
        };
        // SAFETY: the application's callback, called as the interface says; the frame and what it points
        // to are alive during the call.
        unsafe { callback(self.0.context, &c_frame) };
    }

    fn unused(&self, image: OutputImage) {
        if let Some(callback) = self.0.unused {
            // SAFETY: the application's callback, called as the interface says.
            unsafe { callback(self.0.context, image.token as *mut c_void) };
        }
    }

    fn end_of_frames(&self) {
        if let Some(callback) = self.0.end_of_frames {
            // SAFETY: the application's callback, called as the interface says.
            unsafe { callback(self.0.context) };
        }
    }
}

/// Why `parser_options` is refused: a bit of a switch retired with interface version 3 (16, 32, 1024,
/// 4096), which would otherwise be ignored without a word. None when it is taken.
fn parser_options_invalid(bits: u32) -> Option<String> {
    let retired = bits & crate::ParserOptions::RETIRED;
    (retired != 0).then(|| {
        format!(
            "parser_options has the bits {retired:#x} of switches retired with interface version 3 \
             (16 late lists, 32 clear grid, 1024 GPU grid check, 4096 GPU prediction lists)"
        )
    })
}

/// Creates a decoder on a device; waits only for the pipeline states its stream needs.
/// `*decoder` is the decoder, or null with the reason as the result and in `rav1g_last_error`.
/// The context of the output callbacks and of the budget callback must stay valid until
/// `rav1g_decoder_destroy` has returned.
///
/// # Safety
/// `device` is a device of `rav1g_device_create`; `settings` is valid; `decoder` is valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_create(
    device: *const Rav1gDevice,
    settings: *const Rav1gSettings,
    decoder: *mut *mut Rav1gDecoder,
) -> Rav1gStatus {
    if decoder.is_null() {
        return Rav1gStatus::InvalidParam;
    }
    // SAFETY: the caller's contract.
    unsafe { *decoder = std::ptr::null_mut() };
    // SAFETY: the caller's contract.
    let (Some(device), Some(settings)) = (unsafe { device.as_ref() }, unsafe { settings.as_ref() }) else {
        return Rav1gStatus::InvalidParam;
    };
    if let Some(what) = display_invalid(&settings.display) {
        return set_last_error(&Error::new(ErrorCode::InvalidParam, what));
    }
    if let Some(what) = parser_options_invalid(settings.parser_options) {
        return set_last_error(&Error::new(ErrorCode::InvalidParam, &what));
    }
    if settings.output.get_image.is_none() || settings.output.frame.is_none() {
        return set_last_error(&Error::new(
            ErrorCode::InvalidParam,
            "the output has no get_image or no frame callback",
        ));
    }
    match Decoder::new(&device.device, &settings_of(settings), Arc::new(CallbackOutput(settings.output))) {
        Ok(created) => {
            let created = Rav1gDecoder { decoder: created, message: CString::default(), detail: CString::default() };
            // SAFETY: the caller's contract.
            unsafe { *decoder = Box::into_raw(Box::new(created)) };
            Rav1gStatus::Ok
        }
        Err(error) => set_last_error(&error),
    }
}

fn keep(decoder: &mut Rav1gDecoder, result: Result<(), Error>) -> Rav1gStatus {
    match result {
        Ok(()) => Rav1gStatus::Ok,
        Err(error) => {
            decoder.message = c_string(&error.message);
            decoder.detail = c_string(&error.detail);
            error.code.into()
        }
    }
}

/// Decodes one temporal unit. `user_data` comes back with the frames of the unit
/// (`Rav1gFrame::user_data`). The call returns when the frames of the unit are recorded and submitted to
/// the GPU, not when they are complete; it waits when every pipeline slot is in flight, and when the
/// output has no image. On an error `rav1g_decoder_error` and `rav1g_decoder_error_detail` say more.
///
/// With more than one frame in parse (`Rav1gSettings::frames_in_parse`) the call returns when the parse
/// of the unit's frames has begun, and it waits when as many frames are in parse as may be. An error is
/// then that of this unit (a header that cannot be read, a frame whose references failed) or that of
/// a frame of an earlier call whose parse or submission failed since (when this unit has no error of its own): one error a call, the oldest first.
///
/// A start in the middle of a stream (AV1 7.6, random access): give the decoder the sequence header first
/// (the codec data of the container, Matroska's av1C configOBUs, in front of the first temporal unit, or
/// in it). A frame that names a reference slot no frame has been decoded into since the decoder was
/// created (or since a new sequence, or a `rav1g_decoder_flush`), a `show_existing_frame` of such a
/// slot, and a frame before the first sequence header are skipped: not decoded, not output, and no
/// error (the call returns `Rav1gStatus::Ok` for them). The output starts with the first frame whose references were all
/// decoded, and is right from there on. The skipped frames are counted in a log line that is not an
/// error (`rav1g_set_log_callback`), "SKIPPED <n> frames ...", when the next frame is decoded or shown,
/// at a drain or a flush and when the decoder is destroyed (docs/integration.md).
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`, used by one thread at a time; `data` is valid for
/// `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_decode(
    decoder: *mut Rav1gDecoder,
    data: *const u8,
    size: usize,
    user_data: u64,
) -> Rav1gStatus {
    // SAFETY: the caller's contract.
    let Some(decoder) = (unsafe { decoder.as_mut() }) else {
        return Rav1gStatus::InvalidParam;
    };
    if data.is_null() {
        return Rav1gStatus::InvalidParam;
    }
    // SAFETY: the caller's contract.
    let result = decoder.decoder.decode(unsafe { std::slice::from_raw_parts(data, size) }, user_data);
    keep(decoder, result)
}

/// The text of the kind of the last error of the decoder ("Corrupt frame detected", ...); valid until the
/// next call on the decoder.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_error(decoder: *const Rav1gDecoder) -> *const c_char {
    // SAFETY: the caller's contract.
    unsafe { decoder.as_ref() }.map_or(c"".as_ptr(), |decoder| decoder.message.as_ptr())
}

/// What the decoder said about its last error, an empty string when it said nothing; valid until the next
/// call on the decoder.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_error_detail(decoder: *const Rav1gDecoder) -> *const c_char {
    // SAFETY: the caller's contract.
    unsafe { decoder.as_ref() }.map_or(c"".as_ptr(), |decoder| decoder.detail.as_ptr())
}

/// Waits for the frames in flight: every frame whose parse has begun is parsed and submitted, every frame
/// that was submitted has been handed to the output, then `Rav1gOutput::end_of_frames` is called. The
/// decoder can go on decoding afterwards.
///
/// With one frame in parse the result is `Rav1gStatus::Ok`. With more
/// (`Rav1gSettings::frames_in_parse`) it is the error of a frame that was still in parse when the last
/// `rav1g_decoder_decode` returned, if one failed (`rav1g_decoder_error`, `rav1g_decoder_error_detail`):
/// one error a call, so an application that counts them calls this until it returns `Rav1gStatus::Ok`.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`, used by one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_drain(decoder: *mut Rav1gDecoder) -> Rav1gStatus {
    // SAFETY: the caller's contract.
    let Some(decoder) = (unsafe { decoder.as_mut() }) else {
        return Rav1gStatus::InvalidParam;
    };
    let result = decoder.decoder.drain();
    keep(decoder, result)
}

/// Forgets the stream, for a seek or any other break in the input (AV1 7.5, 7.6: the decode goes on at a
/// random access point). Called between two calls of the decoder: right after it was created, after a
/// drain, with frames in flight, twice in a row. New in interface version 4.
///
/// Dropped, and never handed over: every frame in parse (the parse threads stop at their next
/// superblock), every frame that waits for its submission (not recorded, no image asked for), and every
/// frame on the GPU, whose image comes back through `Rav1gOutput::unused` when the GPU is through with
/// it, on the decoder's completion thread. Once the call has returned, no frame that was given to the
/// decoder before it reaches `Rav1gOutput::frame`. `Rav1gOutput::end_of_frames` is not called: the
/// return is the end, and nothing was handed over.
///
/// Emptied: the eight reference slots. No frame has been decoded into any of them (the spec's
/// RefValid), and their frame buffers go back to the pool (that of a frame on the GPU when it is
/// through). The frames up to the next random access point are skipped as at a start in the middle of a
/// stream (`rav1g_decoder_decode`). Kept: the sequence header and the HDR metadata that goes with it,
/// the device buffers, the pipeline states, the threads and the settings. So after a flush the
/// application passes the temporal units from the new place on, from a key frame or another random
/// access point; the sequence header in front (the container's configOBUs) is not needed, and does no
/// harm (docs/integration.md).
///
/// The result is `Rav1gStatus::Ok`: the errors of the dropped frames are not returned. An error only for
/// a decoder that stopped with a panic, before the flush or in it (it decodes nothing any more). Nothing is
/// allocated. The call waits for the parse threads (the rest of a superblock each), for the frame the
/// decoder's submission thread records when it begins (with more than one frame in parse: its recording,
/// which may wait for a frame buffer a frame on the GPU holds, and its `get_image`, which the application
/// answers), and for a `Rav1gOutput::frame` call in progress; not for the GPU work of the frames in
/// flight. A log line that is not an error ("FLUSH <n>: ...") has the time of each part.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`, used by one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_flush(decoder: *mut Rav1gDecoder) -> Rav1gStatus {
    // SAFETY: the caller's contract.
    let Some(decoder) = (unsafe { decoder.as_mut() }) else {
        return Rav1gStatus::InvalidParam;
    };
    let result = decoder.decoder.flush();
    keep(decoder, result)
}

/// What the decoder was created with: the threads, the frames in parse and the pipeline slots, with the
/// defaults of the settings resolved and after the budget guard's choice, and the bytes of its device
/// buffers.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`, used by one thread at a time; `configuration` is
/// valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_configuration(
    decoder: *mut Rav1gDecoder,
    configuration: *mut Rav1gConfiguration,
) {
    // SAFETY: the caller's contract.
    unsafe {
        if let (Some(decoder), Some(out)) = (decoder.as_mut(), configuration.as_mut()) {
            let created = decoder.decoder.configuration();
            *out = Rav1gConfiguration {
                threads: created.threads,
                frames_in_parse: created.frames_in_parse,
                frame_slots: created.frame_slots,
                device_size: created.device_size,
            };
        }
    }
}

/// The output fence of the decoder, an `ID3D12Fence *`; no reference is added, and it lives as long as
/// the decoder. The queue signals it behind every command list of the decoder, so its value says which
/// frames are written: `Rav1gFrame::fence_value` is the value of a frame, and the values grow from
/// frame to frame. It is the fence every `Rav1gFrame::d3d12_fence` of the decoder points to; this call
/// has it before the first frame, for an application that opens it on another device
/// (`Rav1gSettings::shared_fence`).
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_output_fence(decoder: *const Rav1gDecoder) -> *mut c_void {
    // SAFETY: the caller's contract.
    let Some(decoder) = (unsafe { decoder.as_ref() }) else {
        return std::ptr::null_mut();
    };
    // The decoder holds its own reference for as long as it lives.
    decoder.decoder.output_fence().map_or(std::ptr::null_mut(), |fence| fence.as_raw())
}

/// The frame of every spatial layer of a temporal unit is output, instead of the highest one.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`, used by one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_set_output_all_layers(decoder: *mut Rav1gDecoder, enable: bool) -> Rav1gStatus {
    // SAFETY: the caller's contract.
    let Some(decoder) = (unsafe { decoder.as_mut() }) else {
        return Rav1gStatus::InvalidParam;
    };
    let result = decoder.decoder.set_output_all_layers(enable);
    keep(decoder, result)
}

/// The operating point of a stream with layers.
///
/// # Safety
/// `decoder` is a decoder of `rav1g_decoder_create`, used by one thread at a time.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_set_operating_point(
    decoder: *mut Rav1gDecoder,
    operating_point: u32,
) -> Rav1gStatus {
    // SAFETY: the caller's contract.
    let Some(decoder) = (unsafe { decoder.as_mut() }) else {
        return Rav1gStatus::InvalidParam;
    };
    let result = decoder.decoder.set_operating_point(operating_point);
    keep(decoder, result)
}

/// Waits for the frames in flight, hands them over and releases the decoder. With a budget callback the
/// release is logged step by step ("MEMORY destroy").
///
/// # Safety
/// `decoder` is null or a decoder of `rav1g_decoder_create`, which is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_decoder_destroy(decoder: *mut Rav1gDecoder) {
    if !decoder.is_null() {
        // SAFETY: the caller's contract: the box of rav1g_decoder_create.
        drop(unsafe { Box::from_raw(decoder) });
    }
}

// The process-wide switches: they hold for every decoder of the process and are changed while no frame
// is in flight in any of them (before the first temporal unit, or after a drain).

/// Experiment (a library whose `rav1g_shader_variant` is "shader-pick"): which bytecode the pipeline
/// state of a shader is made of, in the devices created after the call. The build has two sets.
/// `dxc` is the default build's DXC bytecode, also used without a pick.
/// `od` uses DXC with `-Od` where supported.
/// In a `pick` of the form "od=<list>,dxc=<list>", a list is shader names (the names of
/// the `.hlsl` files) separated by commas, `all`, or names with `*` for any characters; a later part
/// overrides an earlier one ("od=all,dxc=loopfilter_vert_hbd"). Null or an empty text is no pick. The
/// device logs one "SHADERSET" line per bytecode set and a "SHADERPICK" line with the shaders of each.
/// `RAV1G_STATUS_INVALID_PARAM` (and the reason in `rav1g_last_error`) for a text that is not a pick, a
/// name no shader has, and any pick in a library that is not that build; the pick then stays what it was.
///
/// # Safety
/// `pick` is null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_set_shader_pick(pick: *const c_char) -> Rav1gStatus {
    let text = if pick.is_null() {
        String::new()
    } else {
        // SAFETY: the caller's contract.
        unsafe { CStr::from_ptr(pick) }.to_string_lossy().into_owned()
    };
    match switches::set_shader_pick(&text) {
        Ok(()) => Rav1gStatus::Ok,
        Err(reason) => set_last_error(&Error::new(ErrorCode::InvalidParam, reason)),
    }
}

/// Debugging: the decoders created after the call fill the mode info pool (`RAV1G_POISON_MODE_INFO`) or
/// every buffer the CPU writes for the shaders (`RAV1G_POISON_BUFFERS`) with the byte 0xA5 when they
/// create it; 0 switches it off. The output must be the same.
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_set_poison_buffers(level: u32) {
    switches::set_poison_buffers(match level {
        RAV1G_POISON_MODE_INFO => switches::Poison::ModeInfo,
        RAV1G_POISON_BUFFERS => switches::Poison::Buffers,
        _ => switches::Poison::Off,
    });
}

/// The memory statistics of the test programs (docs/memory.md): 0 off; 1: a decoder logs a block of
/// lines that start with "MEMSTATS " when it has drained (`rav1g_decoder_drain` without an error) or is
/// destroyed, about the frames since the last block; 2: also a line for every frame. The output is the
/// same.
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_set_memory_stats(level: u32) {
    switches::set_memory_stats(level);
}

/// The inter breakdown of the timing records: 0 off, 1 sections, 2 every dispatch alone.
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_set_perf_detail(mode: u32) {
    switches::set_perf_detail(mode);
}

/// The parser of phase 2 on a stream, without a decoder or a device: rav1d's parse pass, with what it
/// reads from the stream folded into one number (docs/phase2-rav1d.md). For tests: the number of a
/// stream is the same on every platform and for any number of threads.
pub struct Rav1gParseDigest {
    parser: crate::parse_digest::DigestParser,
}

/// What `rav1g_parse_digest_result` writes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Rav1gParseDigestResult {
    /// Frames parsed without an error, and with one.
    pub frames: u64,
    pub failed_frames: u64,
    /// Blocks, coded transform blocks and coefficients (up to the last one of each transform block).
    pub blocks: u64,
    pub tx_blocks: u64,
    pub coefs: u64,
    /// The number of the stream.
    pub hash: u64,
}

/// A parser for one stream. `threads`: its threads (0 or 1: the thread that sends the data). Null when
/// it could not be created.
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_parse_digest_create(threads: u32) -> *mut Rav1gParseDigest {
    match crate::parse_digest::DigestParser::new(threads.clamp(1, 255) as u16) {
        Ok(parser) => Box::into_raw(Box::new(Rav1gParseDigest { parser })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Parses the frames of a temporal unit. False when a frame of it could not be parsed.
///
/// # Safety
/// `digest` is a parser of `rav1g_parse_digest_create`; `data` is valid for `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_parse_digest_send(digest: *mut Rav1gParseDigest, data: *const u8, size: usize) -> bool {
    if digest.is_null() || data.is_null() || size == 0 {
        return false;
    }
    // SAFETY: the caller's contract.
    unsafe { (*digest).parser.send(std::slice::from_raw_parts(data, size)).is_ok() }
}

/// What the stream came to so far.
///
/// # Safety
/// `digest` is a parser of `rav1g_parse_digest_create`; `result` is valid for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_parse_digest_result(
    digest: *const Rav1gParseDigest,
    result: *mut Rav1gParseDigestResult,
) {
    if digest.is_null() || result.is_null() {
        return;
    }
    // SAFETY: the caller's contract.
    unsafe {
        let digest = (*digest).parser.digest();
        result.write(Rav1gParseDigestResult {
            frames: digest.frames,
            failed_frames: digest.failed_frames,
            blocks: digest.blocks,
            tx_blocks: digest.tx_blocks,
            coefs: digest.coefs,
            hash: digest.hash,
        });
    }
}

/// Ends a parser. Null does nothing.
///
/// # Safety
/// `digest` is null or a parser of `rav1g_parse_digest_create` that is not used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_parse_digest_destroy(digest: *mut Rav1gParseDigest) {
    if !digest.is_null() {
        // SAFETY: the caller's contract.
        drop(unsafe { Box::from_raw(digest) });
    }
}

/// An empty string for the normal build of the shaders, "uavsync" and "shader-pick" for the experiment builds
/// (what compiled the shaders is in the text of `rav1g_version`).
#[unsafe(no_mangle)]
pub extern "C" fn rav1g_shader_variant() -> *const c_char {
    crate::host::av1_shader_variant()
}

/// The timing run: with a callback every decoder takes GPU timestamps and CPU timers per stage and hands
/// one record per command list to the callback, on its completion thread. Null switches the timing off.
///
/// # Safety
/// `callback` is null or a function that may be called from the decoders' threads with `context` until it
/// is replaced and the decoders that are there at that moment are destroyed (a call that has begun goes on).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_set_perf_callback(callback: Rav1gPerfCallback, context: *mut c_void) {
    let context = Context(context);
    switches::set_perf_callback(callback.map(|callback| -> switches::PerfCallback {
        Arc::new(move |frame| {
            let context = context;
            // SAFETY: the application's callback with its context, as the caller promised.
            unsafe { callback(context.0, frame) }
        })
    }));
}

/// The stage dumps: the decoders copy the buffers behind every GPU stage of the frames whose numbers (in
/// decoding order, from 0 per decoder) are the `count` values at `frames` and hand them to the callback on
/// their completion thread. Null, or no frames, switches them off.
///
/// # Safety
/// `callback` is null or a function that may be called from the decoders' threads with `context` until it
/// is replaced and the decoders that are there at that moment are destroyed (a call that has begun goes
/// on); `frames` is valid for `count` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_set_stage_dump(
    callback: Rav1gStageDumpCallback,
    context: *mut c_void,
    frames: *const i32,
    count: usize,
) {
    let context = Context(context);
    // SAFETY: the caller's contract.
    let frames = if frames.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(frames, count) } };
    switches::set_stage_dump(
        callback.map(|callback| -> switches::DumpCallback {
            Arc::new(move |dump| {
                let context = context;
                // SAFETY: the application's callback with its context, as the caller promised.
                unsafe { callback(context.0, dump) }
            })
        }),
        frames,
    );
}

/// The log lines of the decoders ("MEMORY ...", errors), from whatever thread a decoder is on. Without a
/// callback the lines go to the debugger output.
///
/// Replacing the callback does not wait for a call that has begun on another thread, so `context` stays
/// valid until the decoders and devices that are there at that moment are destroyed as well. An
/// application sets the callback once and keeps `context` for good.
///
/// # Safety
/// `callback` is null or a function that may be called from any thread with `context`, for as long as said
/// above.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rav1g_set_log_callback(callback: Rav1gLogCallback, context: *mut c_void) {
    let context = Context(context);
    switches::set_log_callback(callback.map(|callback| -> switches::LogCallback {
        Arc::new(move |is_error, line| {
            let context = context;
            let line = c_string(line);
            // SAFETY: the application's callback with its context, as the caller promised.
            unsafe { callback(context.0, is_error, line.as_ptr()) }
        })
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bits_of_retired_parser_switches_are_refused() {
        assert!(parser_options_invalid(RAV1G_PARSER_OPTIONS_DEFAULT).is_none());
        assert!(parser_options_invalid(RAV1G_PARSER_OPTIONS_DEFAULT | RAV1G_PARSER_OPTION_TIME_CALLS).is_none());
        assert!(parser_options_invalid(0).is_none());
        // 1 and 256 were retired before and mean nothing, as they did.
        assert!(parser_options_invalid(1 | 256).is_none());
        for bit in [16, 32, 1024, 4096] {
            let what = parser_options_invalid(RAV1G_PARSER_OPTIONS_DEFAULT | bit).expect("refused");
            assert!(what.contains(&format!("{bit:#x}")), "{what}");
        }
    }
}
