# Rust port, phase 1: design

Status: **complete** (2026-11-12 to 2026-11-13). All five steps are in the tree: the build skeleton and
`rav1g-dec`, the bindings for the shared structs with layout tests, the leaf modules, the frame pipeline,
and the Rust interface with the interface for C (`rav1g.h`) and the UWP test player on it. The Rust
decoder was checked and timed on the console: it decodes the md5 set byte-identically and is as fast as
the C++ decoder or faster. After that the C++ host was removed from `main`
([Phase 1 complete](#phase-1-complete-the-c-host-leaves-main-2026-11-13)): the decoder on this branch is
Rust, the C parser and HLSL. The record of every step is under [Progress](#progress).
Branch `main`. The C++ decoder at tag `v0.3.0` (branch `cpp`) was the reference: every step below had to
decode the conformance set md5-identically to it and to dav1d, and CI still holds the Rust decoder
against it ([Equality reference](#equality-reference)). What is left open is listed at the end of
Progress; phase 2 is designed in [phase2-rav1d.md](phase2-rav1d.md).

## Goal and scope

Phase 1 replaces the C++ D3D12 host (`libav1/dx`, about 7,800 lines in 14 files) with Rust, and gives the
decoder a Rust API and a C ABI for embedding (the test player, later Bale). It does not change:

- the HLSL shaders (92, about 20,000 lines): same sources, same FXC, same bytecode;
- the libaom-derived entropy decoder (about 85,000 lines of C in `libav1/av1`, `aom*`): built by the Rust
  build with `cc`, called as today. Replacing it (rav1d's parser, frame-parallel) is phase 2.

Output must stay byte-identical. Speed must stay within noise of `v0.3.0` on the console.

The project's goals, in order (2026-11-12): heavy 4K at 30 fps in real time (at most 33.3 ms per frame),
then faster still, then efficiency: decoding while leaving as much of the CPU, GPU and memory as possible
to the application. Speed work is judged on 4K first; a change that costs a little below 4K is acceptable
while 1080p60 and 1440p60 keep clear headroom (16.7 ms per frame). Phase 1 only has to keep the speed of
`v0.3.0`; reaching 4K30 is the work of phase 2 (frame-parallel parsing) and of the GPU stages, and once it
is reached, frame threads and memory are sized to the target rather than to the maximum.

## Approach: replace the host file by file, behind the existing C interfaces

The C parser and the C++ host talk through plain C functions and shared C structs: the parser calls
`av1_setup_frame`, `av1_mi_push_block`, the tile and frame hand-off functions, and writes mode info,
coefficients and block records straight into GPU-mapped buffers whose layouts are C structs
(`MB_MODE_INFO`, the block records `gen_pred_blocks.hlsl` reads, `types.h`). That boundary allows a port
in steps, each of which leaves a decoder that works:

1. **Build skeleton.** A Cargo workspace on `main` whose `build.rs` compiles the existing C and C++
   sources (`cc`) and links them into a Rust crate that exposes today's API unchanged. A Rust command-line
   tool, `rav1g-dec`, replaces `testing/warp_decoder` (decode IVF/OBU/WebM, per-frame md5 in the player's
   format, WARP or a hardware adapter). CI runs the conformance set with it.
   Gate: 251/251 on WARP, identical md5 to `warp_decoder`.
2. **Bindings for the shared structs.** `bindgen` on the C headers that define the shared layouts, with
   layout tests (size and offsets) in CI, so Rust and C agree on every byte the GPU reads.
3. **Leaf modules first**, one commit each, each replacing a C++ file with Rust that exports the same
   `extern "C"` functions (so the rest of the C++ and the C parser do not notice):
   memory allocator and budget guard (`av1_memory.cpp`, `vp9dx_linear_allocator.cpp`), shader library and
   pipeline states (`av1_compute.cpp`), transforms (`transform.cpp`), film grain, loop filter/CDEF/LR/superres
   recording (`loopfilters.cpp`), prediction recording (`prediction.cpp`), threads (`av1_thread.cpp`).
   Gate per step: conformance 251/251 on WARP; host checks unchanged.
4. **Frame pipeline** (`av1_core.cpp`: slots, frame buffers, output images, completion thread, fences,
   show-existing copies, reconfiguration, `-gputime` counters). The largest step; split into slots/frame
   buffers, command recording and submission, completion and output.
   Gate: conformance on WARP, then the console md5 set and `-gputime` timing against `v0.3.0`.
5. **Rust API and C ABI.** A safe `rav1g::Decoder` (create with a D3D12 device and queue or let it create
   them; decode a temporal unit; receive frames as D3D12 resources plus fences; settings for slots, memory,
   operating point, output of all layers). `cbindgen` generates `rav1g.h`; the UWP test player links the Rust
   static library through it instead of libav1. Gate: console md5 set and timing.

At the end no C++ remains in the decoder: the C parser, the HLSL and Rust.

## Layout on `main`

| Path | What |
| --- | --- |
| `crates/rav1g` | the decoder: Rust host modules, API, `capi` feature for the C ABI (`include/rav1g.h`) |
| `crates/rav1g-sys` | the types with a fixed shape, in Rust (the records the shaders read, the state of the host, the enums of the bitstream, the perf and stage dump types; [Own types, no libaom headers](#own-types-no-libaom-headers)), and the shader bytecode table (`shaders.txt`, `src/shaders.rs`): Rust that `build.rs` writes, one `include_bytes!` per shader ([No C in the library](#no-c-in-the-library-2026-11-19)) |
| `testing/shader_cache/shaders.py` | compiles and validates DXIL with DXC. `RAV1G_SHADER_DIR` names its build: `crates/rav1g-sys/build.rs` embeds the files DXC wrote (`dx/shaders/dxil/<name>.dxil`) |
| `tools/rav1g-dec` | command-line decoder for conformance, md5 and stage dumps |
| `tools/rav1g-header` | writes `rav1g.h` from `crates/rav1g/src/capi.rs` with `cbindgen`, or checks it |
| `tools/rav1g-tables` | prints the host's copies of tables and inline functions of libaom's headers, for `testing/tables_check` (Linux; [Own types, no libaom headers](#own-types-no-libaom-headers)) |
| `libav1/` | the shaders (`dx/shaders`), `dx/av1_perf.h` (the records of the timing run and of the stage dumps, for the test player) and, until 0.8.0-alpha.3, `dx/intra_v2_sched.h` (for the intra check; now in `testing/intra_check`), and what is left of libaom: the 17 C files and 75 headers that the shader checks of `testing/` compile as the reference, the readers of the test player include, or `crates/rav1g/build.rs` and the tests read as text. Nothing of it is compiled into the decoder |
| `testing/` | the test player (C++, on `rav1g.h`), the conformance scripts, the host checks of the shaders |

Dependencies: `windows` (D3D12/DXGI bindings), `cc` (for the C++ of `rav1g-dec` and for rav1d's assembly; the library compiles no C), `cbindgen` (`bindgen` until 2026-11-14). Edition 2024, stable Rust.
Target `x86_64-pc-windows-msvc`, and the UWP target for the console build of the test player.

## Requirements

Agreed on 2026-11-12, in addition to the steps above:

- **Linux-native builds, no wine.** Everything except the UWP test player builds on Linux with ordinary
  tools: `cargo xwin` (clang and lld with the Windows SDK and C runtime headers and libraries that `xwin`
  fetches) for `x86_64-pc-windows-msvc`, the C parser through `cc` the same way, and the shaders with DXC's
  native Linux release. The UWP test player is C++/CX and stays an MSVC build in CI, as does the MSIX
  packaging. Running the decoder still needs D3D12 (WARP in CI, or the console).
- **Signed DXIL.** DXC builds the decoder shaders for `cs_6_0`, with `-O3` by default
  and `-Od` for `intra_main_legacy` and `intra_main_hbd_legacy`. The console accepts
  Shader Model 6.4 at most, with waves of 64 lanes and no native 16-bit operations or
  `[WaveSize]`. WARP uses waves of 4.
  The `shader-pick` experiment adds DXC `-Od` bytecode for driver diagnostics.
  The FXC listing scan for overlapping DXBC register writes is on branch `fxc-sm5`.
  Console md5 comparisons exercise the driver's DXIL code generation.
  [Shader Model 6 feasibility](gpu-av1-decoder.md#shader-model-6-feasibility-2026-11-12)
- **A GPU backend boundary.** The host talks to the GPU through one internal interface (buffers, pipeline
  states, dispatch, barriers, fences, timestamps, readback). Phase 1 implements it for D3D12 only; a
  Vulkan backend (SPIR-V from the same HLSL through DXC; Linux, Android, macOS via MoltenVK, and
  conformance on Linux runners with Mesa's lavapipe) is a later phase and must not need a rewrite.

## Testing

- **Every push:** the existing workflow plus `cargo build`/`cargo test` on Windows, the conformance set
  decoded by `rav1g-dec` on WARP (md5 against dav1d/AOM), and the host shader checks.
- **Equality with the C++ reference:** CI also builds `warp_decoder` from a pinned commit of
  branch `cpp` and compares frame hashes, stage dumps and buffer plans. [Equality reference](#equality-reference)
- **Console:** after steps 4 and 5, the md5 set (8-bit and 10-bit, hidden frames, film grain, global
  motion, layers, size changes, scaled references, superres) and `-gputime` timing against `v0.3.0`.
- **Local (optional):** `cargo xwin` cross-builds for Windows from Linux; running under wine with
  vkd3d-proton gives a third D3D12 implementation for quick checks, not a replacement for WARP in CI.

## Equality reference

The pinned C++ decoder provides a second check beyond the frame md5 references from dav1d and AOM.
The Rust decoder's DXC `cs_6_0` shaders and the C++ decoder's FXC `cs_5_0` shaders must produce
the same decoded samples and matching stage dumps under the existing two-parser comparison.

- **What is compared** (job `rust-equal`): `rav1g-dec` of the pushed commit against `warp_decoder` of the
  C++ decoder, both on WARP, with the same scripts, streams and task lists. CI compares the md5
  of every output frame, the stage dumps of `testing/conformance/dump_tasks.txt`, and the device
  buffer plans from the MEMORY lines. The stage-dump comparator accounts for differences in
  the parser record layouts. The GPU prediction list checks also compare against the C++ decoder
  and the Rust CPU lists. [The host pool and the queues](#the-host-pool-and-the-queues-2026-11-13)
- **Where the C++ decoder comes from** (job `cpp-reference`): branch `cpp` at the commit that
  `CPP_REFERENCE_COMMIT` of `.github/workflows/build.yml` names, built with its own project files and
  its own shaders. **The pin is `19ad47b905e73de93dfe3c20cea0f45442a71b2b`** (the head of `cpp` on
  2026-11-15: `df73d8c`, whose `libav1` is the one `main` had when the C++ host was removed, with the
  two shader changes both branches got that day: the last term of `flat` in `loopfilter_vert_hbd.hlsl`
  (`e583067`; [gpu-av1-decoder.md](gpu-av1-decoder.md#dxc-experiment-2026-11-15)), and the size of an
  entry of the mode info grid as a constant of the three shaders that read it, which the C++ host sets
  to 8 and the Rust host to 4 (`736393d`, `c55087e`, `19ad47b`;
  [memory.md](memory.md#the-mode-info-grid-in-four-bytes-a-unit))).
- **The pin is bumped on purpose**, in the workflow and in this section, when a change that both decoders
  have (a shader, the C of the parser) has landed on both branches. A change on `main` alone that leaves
  the output as it is needs no bump.
- **Shader build provenance.** Each decoder is checked against the headers from its own
  compiler run. The equality gate compares the two decoders' outputs and buffer plans.

## Branches

- `main`: the DXC/Shader Model 6 Rust decoder. `cpp`: the C++ decoder (tag `v0.3.0`), C++ fixes and experiments. `original`:
  upstream, frozen.
- `fxc-sm5` (2026-11-19, at `c1de272`, the release `v0.4.0-alpha.2`): the last decoder whose shaders are
  all FXC `cs_5_0` (Shader Model 5, D3D11-compatible bytecode). Frozen: no further work is planned there,
  and a push to it starts no CI (a run is still possible by hand). Main targets D3D12 on Xbox
  Series X|S with DXC and Shader Model 6. The original Xbox One gives a
  UWP app only D3D11 feature level 10.1 (no `cs_5_0` compute), so no AV1 on it from this decoder.
- A fix to something both branches share (shaders, the C parser, the test player, the conformance set,
  the CI scripts) is made on `cpp` and merged into `main`, and the pin of the equality reference moves to
  it. The C++ host exists on `cpp` only; a fix to it is ported to the Rust host by hand, and the
  conformance set and the equality reference catch a missed one.

## Licence and naming

The Rust code is derived from the BSD-2-Clause host and stays BSD-2-Clause with the AOMedia Patent
License 1.0 notices. The crate name `rav1g` is published on crates.io once the Rust API of step 5 is
usable, not earlier (decided 2026-11-12, after step 1: no placeholder release).

## Progress

### Step 1: build skeleton (2026-11-12)

What is in the tree:

| Path | What |
| --- | --- |
| `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml`, `rustfmt.toml` | the workspace: edition 2024, Rust 1.99 (the stable of that day), static C runtime as `warp_decoder` has it |
| `crates/rav1g-sys` | `build.rs` compiles the 79 C and C++ files of `libav1.vcxproj` with `cc` into static libraries and runs `bindgen` on the C interface |
| `crates/rav1g` | today's interface behind types that own what they create: `PipelineCache`, `peek_stream_info`, `Config`, `Decoder` (`decode`, `drain`, the two layer controls), and the process-wide switches of `av1_perf.h` as `unsafe` functions |
| `tools/rav1g-dec` | the command-line decoder: `warp_decoder`'s flags, lines, files and exit codes ([warp-decoder.md](warp-decoder.md#rav1g-dec)) |
| `testing/conformance/compare_md5.py` | the comparison of two conformance runs, md5 per frame and stage dumps |

How the C and C++ are built. `rav1g-sys` reads the list of sources and their per-file optimisation from
`testing/warp_decoder/libav1_sources.props`, the file `sync_sources.py` writes from `libav1.vcxproj` and CI
checks, so the three builds (the library project, `warp_decoder`, cargo) compile the same files: 71 C files,
8 C++ files, `/O1 /Ot`, `/O2` for the seven files the project marks, `/sdl`, no `NDEBUG` (the asserts of the
library stay in, as in the player), `/EHsc` for the C++, whatever the cargo profile is. One difference from
the MSBuild projects at this step: no whole program optimisation (`/GL`), which they switch on. The build
got it later: [The entropy decoder with link time optimisation](#the-entropy-decoder-with-link-time-optimisation-2026-11-12).

**MSVC compiles `av1_mi_push_block` wrongly without `/GL`.** The first cargo build with MSVC (toolset
14.51.36231) decoded 2 of 251 streams right, with another md5 from run to run, while the same sources built
by MSBuild (`warp_decoder`) and by clang-cl (the Linux build) decoded all of them. Found by building
variants on a throwaway branch: everything at `/Od` passes; `prediction.cpp` alone at `/Od` passes; of its
functions only `av1_mi_push_block` matters; for that file `/O1` without `/Ot` passes and so does `/Ob0`,
while `/O1 /Ot`, `/O2`, `/Ob1`, without `/sdl`, with `/GS-`, `/Oy-` or `/d2SSAOptimizer-` fail. The stage
dumps of a good and a bad build differ first in the prediction block records of a key frame, and a print of
the block lists shows why: the wavefront iteration of the intra blocks comes out too high (23 instead of 13
iterations for the first frame of the 66x66 vector), so blocks are counted into the lists of other
iterations. The listing of the bad build (`/FAs`) has the cause: in the loop over the transform blocks of an
intra block (`for (int x = x_start; ...)`, luma) the compiler keeps `subblk_w = 1 << txw` in a stack
temporary that it loads at the top of the loop and stores only after the load; nothing initialises it before
the first iteration. The first transform block of every call therefore takes its width from whatever the
stack holds, which decides how many neighbours above it are looked at and its top right flag. The source is
well defined at that point (`const int subblk_w = 1 << txw;` in the loop body), so this is the compiler.
A second, independent analysis of the same builds came to the same temporary and the same first differing
buffer.

The fix is in the source, because the MSBuild builds compile the same loop and only happen to get it right
with `/GL`: `subblk_w` and `subblk_h`, which do not change inside the loops, are declared once per plane in
front of them (`prediction.cpp`, luma and chroma; made on `cpp`, commit 1eebffe, and merged). The settings
stay `/O1 /Ot` in every build. For one commit (eb69620) `rav1g-sys` instead compiled `prediction.cpp`
without `/Ot` under MSVC, which decodes the set right as well (run 43244241029: 250 of 251, the one being
`svc-L2T1-2`, which failed the same way in `warp_decoder` of that run and passes alone); that is gone again. To keep in mind with a new
toolset: the conformance run is what found it, and it runs for every build.

Seen on the way, and not part of the port: decoded as the eleventh stream of a process, behind the ten
8-bit vectors `av1-1-b8-00-quantizer-00` to `-09`, the 10-bit vector `av1-1-b10-00-quantizer-00.ivf` came
out wrong from its first frame, with `warp_decoder` and with `rav1g-dec` alike, with one thread and with
four, in seven of seven passes each (run 43245926770). In the order of the conformance manifest it was
right. Resolved on 2026-11-12 (dda14c7 on `cpp`, merged): `gen_pred_blocks.hlsl` read the filter-intra flag
of a block together with two bytes of struct padding behind it in the mode info record, and a decoder that
got the memory of a destroyed decoder found other bytes than 0 there. `svc-L2T1-2` behind `svc-L2T1`, the
failure taken for one of slow runners, was the same read
([gpu-av1-decoder.md](gpu-av1-decoder.md#padding-of-the-mode-info-record-2026-11-12)). The bindings of
step 2 gave the audit its ground: the layout of `MB_MODE_INFO` as the C compiler has it, and since then a
layout test (`mode_info_padding_is_where_the_shaders_mask_it`) that fails when the padding of the record
moves (bytes 93 and 114 to 115 today).

Shaders. The build takes the FXC bytecode headers the other builds take: `RAV1G_SHADER_DIR` names the
directory whose `dx/shaders/h` has them (what MSBuild gets as `/p:Rav1gPrebuiltShaders`; in CI the `normal`
output of `.github/actions/shaders`), and the build stops with a message when it is not set or has no headers.
CI checks with `shaders.py verify` that `rav1g-dec.exe` holds the bytecode of this run's headers, byte for
byte, as it does for the player and `warp_decoder`. The feature `uavsync` defines `RAV1G_UAVSYNC` for a build
from the headers of that variant. (Since 2026-11-19 the directory is `dx/shaders/dxil` with the DXIL
files themselves: [No C in the library](#no-c-in-the-library-2026-11-19).)

`rav1g-dec` is Rust for what the program does itself: arguments and task lists, the D3D12 device (the `windows`
crate), the pool of readback buffers behind the output callbacks, the md5 of a frame, the comparison with a
reference, the decode loop with the change of decoder for a new sequence, the timeout, the `RESULT` lines. It
calls the C++ that the test player uses for the rest, behind a C interface of its own
(`tools/rav1g-dec/shim`): the stream readers of `testing/common` with libwebm, the summary of the timing run
(`perf_stats.h`), the stage dump files (`stage_dump.h`), the capability report and the Shader Model 6 test,
and `warp_decoder`'s crash line. `-sm6test` has its DXC shaders when the build is given
`RAV1G_SM6TEST_SHADER_DIR`.

CI (`.github/workflows/build.yml`), next to the unchanged `conformance` job with `warp_decoder`:

- `rust` (Windows, MSVC): `cargo build --release`, the shader check, `cargo test`, `-sm6test`, then the
  conformance set, the order check (`order_check.py`: streams one after the other in one process, nothing
  decoded again alone), 137 streams with `-poisonmi` and the same with `-poisonbuf`, the timing smoke test
  and the stage dumps with `rav1g-dec`. With the workflow's `experiments` input also the whole set with
  `-interfast`, with `-poisonbuf` and with both.
- `rust-equal`: `compare_md5.py` on the artifacts of `conformance` and `rust`. Every stream of the manifest
  must be in both runs with the same md5 file, byte for byte, and the stage dumps of the frames in
  `dump_tasks.txt` must compare equal.
- `shader-headers` (Windows; `shader-bytecode` since 2026-11-19): the headers of the Shaders step as an
  artifact, for the Linux build.
- `rust-cross` (Linux, `ubuntu-26.04` like the other Linux jobs): `cargo xwin build --release --target
  x86_64-pc-windows-msvc`, that is clang-cl and
  lld-link with the SDK and C runtime xwin fetches (kept in the Actions cache), and the shader check on the
  program it built.
- `rust-cross-run` (Windows): the conformance set with the program of the Linux build.

Result (run 43247143678, commit 0fde9ab; Rust 1.99.1 in both builds):

| | |
| --- | --- |
| Gate: `rav1g-dec` (cargo, MSVC) on WARP | 251 of 251 streams pass, 2.0 min |
| Gate: md5 per frame against `warp_decoder` | equal for 251 of 251 streams, 1005 frames |
| Stage dumps against `warp_decoder` | equal for the 7 streams of `dump_tasks.txt` |
| `rav1g-dec` of the Linux build on WARP | 251 of 251 on the second attempt; the first had `svc-L2T1-2` wrong behind `svc-L2T1` and right alone, then known as the failure of slow runners, which `warp_decoder` had in run 43244241029; it was the padding read fixed in dda14c7 |
| `-sm6test`, timing smoke test, stage dump script | pass with `rav1g-dec`; the Shader Model 6 lines are those of `warp_decoder` (9 pass, 5 pipeline states refused by WARP) |
| Shader check | the bytecode of this run's headers is in both programs (93 of 97 headers, the count of `warp_decoder`) |
| `cargo build --release` on the Windows runner | 70 s; the job 5.6 min |
| `cargo xwin build --release` on the Linux runner (`ubuntu-26.04`, clang 21.1.8) | 66 s; the job 1.6 min with the xwin cache (10 min for the first run, which fetched 1.2 GB) |
| Time of a run | still set by the `conformance` job (8.5 to 11.5 min); `rust-equal` adds 20 s behind it. About 11 runner minutes more per push |

The Linux build needed no change to the sources. clang-cl stops at two things MSVC compiles: the thread
function `aom_thread.h` hands to `CreateThread` returns `unsigned int` where a `DWORD` is wanted
(`-Wincompatible-function-pointer-types`), and the host takes the address of temporaries such as
`&CD3DX12_RESOURCE_BARRIER::Transition(...)` in the argument list of a call (`-Waddress-of-temporary`, 47
places). `rav1g-sys` turns both back into warnings for clang-cl only. The C++ standard library of the MSVC
runtime wants Clang 19 or newer.

### Step 2: bindings for the shared structs (2026-11-12)

`crates/rav1g-sys` has a second set of bindings, the module `shared`, from `av1/common/blockd.h` and
`mv.h`: the structs that cross a boundary.

| Struct | Bytes | Who shares it |
| --- | --- | --- |
| `MB_MODE_INFO` with `PALETTE_MODE_INFO`, `WarpedMotionParams`, `INTERINTER_COMPOUND_DATA`, `FILTER_INTRA_MODE_INFO`, `int_mv`, `MV` | 224 | the entropy decoder writes the mode info pool; `gen_pred_blocks.hlsl` and the loop filter shaders read it as `StructuredBuffer<MB_MODE_INFO>` (`dx/shaders/mode_info.h`, `ModeInfoSize`) |
| `PredictionBlock` | 16 | the prediction block records `gen_pred_blocks.hlsl` writes and the prediction shaders read |
| `InterWarpBlock` | 48 | the same for warped blocks |
| `tx_block_info_gpu` | 16 | the transform block records the entropy decoder writes for the inverse transform shaders |
| `PredictionBlockSortingInfo` | 8 | the sort keys of the block lists |
| `tx_block_info`, `av1_tile_data` | 24, 264 | entropy decoder and host: a transform block on the host side, and a tile's cursors into the buffers of a pipeline slot (coefficients, block records, block index list, block maps) |

Layout tests (`crates/rav1g-sys/src/layout_tests.rs`, run by `cargo test` in the `rust` job, on Windows with
MSVC):

- **Bindings against the C compiler of the build.** bindgen computes layouts with libclang and asserts them
  when the bindings compile, which says that Rust agrees with clang. The decoder is compiled by MSVC, so
  `build.rs` also writes a C file with `sizeof`, `__alignof` and `offsetof` of every probed struct and
  field, compiles it into the library with the compiler that builds the decoder, and writes the same table
  from the bindings; the test compares the two entry by entry. The fields are read from the bindings, so
  none is left out: 23 structs (the 13 above and 10 of the C interface that `rav1g` and `rav1g-dec` fill or
  read: `aom_codec_dec_cfg_t`, `aom_image_t`, `av1_decoded_frame_buffer_t`, `av1_perf_frame`,
  `av1_stage_dump` and others) with 245 fields.
- **The mode info record against the shaders' header.** The test reads `dx/shaders/mode_info.h`, lays its
  structs out as a structured buffer does (32-bit words one behind the other) and checks every field of the
  shader's `MB_MODE_INFO` against the C struct: same offset and size, and where the shader reads several C
  fields as one word (`block_type` is `sb_type`, `partition` and the two `ref_frame`; `tx_info` is
  `tx_size`, `skip`, `skip_mode`, `segment_id`; and so on) those fields follow each other byte by byte.
  `ModeInfoSize` must be the size of the C struct.
- **Record sizes**: the numbers above, which are also the record sizes of the stage dump format.

All three pass on the Windows runner with MSVC (run 43247143678), and in the Linux build run under wine.

Not bound: `libav1/dx/types.h`. It is the C++ host's own header (COM pointers, `std` containers, the frame
and slot structures), not a C header that bindgen could read as one, and nothing outside the host includes
it. Its records that reach the GPU are written by shaders (`InterBlock` is the 16-byte `PredictionBlock`
record) or are constant buffer structs defined inside the `.cpp` files (`GenBlockData`, `GenLfData`,
`LoopfilterData`). They get Rust definitions and tests against the C++ in step 3, with the module that
owns each.

Deviations from the design above, and why:

- **No `crates/rav1g-shaders` yet.** The shaders stay FXC bytecode headers included by `av1_compute.cpp`
  until the DXC switch, which has its own gate (console tests). The crate comes with that switch.
- **The equality check compares with `warp_decoder` of the same commit**, not of tag `v0.3.0`: until step 3
  the C++ on `main` is the reference (`v0.3.0` plus what was merged from `cpp` since), and the job that builds
  it exists. Building the reference from the tag starts when the first C++ file is replaced.
- **`bindgen` runs from step 1**, on the C interface (`aom_decoder.h`, `aom_codec.h`, `aomdx.h`,
  `av1_perf.h`): the wrapper needs those types. Step 2 adds the layouts shared with the GPU and their tests.
  Four entry points that are macros in C (`aom_codec_dec_init`, `aom_codec_control`) are functions in
  `crates/rav1g-sys/helpers.c` (deleted 2026-11-14 with the C of libaom's decoder).
- **`rav1g-dec` still links test program C++** (see above). It leaves with the stages that replace it;
  decision 2 keeps the `-gputime` and `-dumpstages` entry points as they are until step 4.
- **Nothing is published or reserved on crates.io**; the manifests say `publish = false` until step 5
  (see Licence and naming).

### Step 3: leaf modules (2026-11-12)

How a module replaces a C++ file, the same for every module of this step:

- **The cargo build leaves the file out** (`REPLACED_BY_RUST` in `crates/rav1g-sys/build.rs`) and has its
  functions in Rust, in `crates/rav1g/src/host`, one module per file. The `extern "C"` functions of the
  file are Rust functions of the same names (`#[unsafe(no_mangle)]`), so the entropy decoder and the
  programs call them as before.
- **Glue for the C++ callers.** Most of the host's functions have C++ linkage: member functions
  (`av1_memory_allocator::create_buffer`), functions the other C++ files declare themselves
  (`av1_idct_run(Av1Core *)`), functions with a printf format (`av1_log`). For those the cargo build compiles
  a file of the same name in `crates/rav1g-sys/glue`, which defines each as a call of an `extern "C"`
  function `rav1g_*` of the Rust module (the two log functions print their line first: stable Rust cannot
  define a C function with a variable argument list). The glue goes with `av1_core.cpp` in step 4.
- **The structs stay those of the C++ host until step 4**, which owns them (`Av1Core`, the data of a
  pipeline slot, the allocator inside the host pool). Rust reads and writes them in place through a third
  set of bindings, the module `host` of `rav1g-sys`: bindgen reads `host.hpp` (`dx/types.h` and the other
  headers of `libav1/dx`) as C++ with the settings of the build. A `ComPtr` is eight opaque bytes there,
  the pointer, which the `windows` crate borrows as an interface. The layout test of step 2 has a C++
  twin: `build.rs` writes `host_layout_probe.cpp` with the size and alignment of every probed struct of the
  host and the offset and size of each field (private members included), the C++ compiler of the build
  compiles it, and `cargo test` compares it with the table of the bindings
  (`host_bindings_and_cpp_compiler_agree`: 13 structs, among them `Av1Core`, `av1_frame_thread_data`,
  `av1_memory_allocator`, `compute_shader_lib`, `HwFrameBuffer`).
- **Nothing in `libav1/dx` changes.** See the next point.

**The test player on `main` during steps 3 and 4 (decision).** The UWP test player and `warp_decoder` are
MSBuild projects that compile the sources of `libav1.vcxproj`. They keep doing that until step 5: the C++
files a Rust module replaces stay in `libav1/dx`, complete and unchanged, compiled by MSBuild and not by
cargo. They are the C++ decoder of branch `cpp` (a merge of `cpp` reaches them without a conflict), not a
second line of development: a fix to the host is made on `cpp`, merged, and ported by hand to the Rust
module, as [Branches](#branches) says. The files leave the tree when the player links `rav1g.h` (step 5).

The other way, linking the Rust static library into the player now, was not taken. What stands against
it, none of it tried, because trying needs the console and this step has no console runs:

- A UWP app links the DLL C runtime (the VCLibs framework package); this workspace links the static one
  (`+crt-static`, as `warp_decoder` has it). The player would need a second build of the library and of
  the C parser with the other runtime.
- The standard library of `x86_64-pc-windows-msvc` imports Win32 functions without regard to what an app
  container offers (`ntdll`, `userenv`, `ws2_32`, `bcryptprimitives`). The target made for that,
  `x86_64-uwp-windows-msvc`, is tier 3 and needs a nightly compiler to build the standard library, which
  the design rules out.
- An import the console does not have shows only on the console.

Consequences, both deviations from the design above:

- The C++ files do not leave `libav1/dx` in steps 3 and 4 (the Layout table says they do). What step 3
  removes is their part in the cargo build; the line counts below are of that.
- The equality check keeps comparing with `warp_decoder` of the same commit, which stays the whole C++
  decoder. The design had it move to `warp_decoder` of tag `v0.3.0` with the first replaced file; with the
  C++ sources in the tree that is not needed, and the reference follows the fixes merged from `cpp`.

**The GPU backend boundary** starts in `crates/rav1g/src/gpu`: the host modules do not call D3D12
themselves, they use the types of that module (`Device`, `BufferRef`, later the pipeline layouts, the
pipelines and the recording of commands), which the one backend, `gpu/d3d12.rs`, provides. No traits: a
second backend would provide the same types and methods under the same names, chosen at build time, and a
frame's recording costs no indirect call. The interface is written in terms a backend with descriptor
sets can serve (who reads and writes a buffer instead of a heap type; binding slots in the order read
buffers, written buffers, constant blocks, inline constants instead of root parameters). Fences,
timestamp queries and readback stay in the C++ of `av1_core.cpp` and join in step 4.

A local test loop came with this step: `rav1g-dec` of the Linux build decodes under wine with wine's
D3D12 (vkd3d) on Mesa's lavapipe, the "third D3D12 implementation" of [Testing](#testing). The 244 vectors
of AOM pass there in two minutes. CI on WARP stays the gate.

| Module | C++ out of the cargo build | Rust | Glue | Notes |
| --- | --- | --- | --- | --- |
| 1. Allocator and log lines | `av1_memory.cpp` (356 lines), `vp9dx_linear_allocator.cpp` (121) | `host/log.rs` (156), `host/memory.rs` (534), `gpu/mod.rs` (93), `gpu/d3d12.rs` (227); tests included | `glue/av1_memory.cpp` (98) | see below |
| 2. Queues | `av1_thread.cpp` (151) | `host/thread.rs` (406) | `glue/av1_thread.cpp` (53) | see below |
| 3. Shader library, constant tables | `av1_compute.cpp` (759) | `host/compute.rs` (729), `host/tables.rs` (167); `gpu/mod.rs` and `gpu/d3d12.rs` grow to 114 and 509 | `glue/av1_compute.cpp` (231, of which 93 includes and 93 table lines) | see below |
| 4. Inverse transform stage | `transform.cpp` (141) | `host/transform.rs` (159), `host/core.rs` (123); `gpu/d3d12.rs` grows to 669 | `glue/transform.cpp` (18), `glue/av1_core_calls.cpp` (22) | see below |
| 5. Loop filter, CDEF, superres, loop restoration, film grain, output copy | `loopfilters.cpp` (1,226) | `host/loopfilter.rs` (303), `host/postfilter.rs` (587), `host/film_grain.rs` (448), `host/output.rs` (327); `host/core.rs` grows to 236, `gpu/d3d12.rs` to 743, `gpu/mod.rs` to 152 | `glue/loopfilters.cpp` (42), `glue/av1_core_calls.cpp` grows to 37 | see below |
| 6. Prediction | `prediction.cpp` (1,590) | `host/blocks.rs` (1,125), `host/prediction.rs` (1,285), `host/intra_v2.rs` (366); `host/tables.rs` grows to 363, `host/core.rs` to 270 | `glue/prediction.cpp` (29), `glue/av1_core_calls.cpp` grows to 45 | see below |

Module 1, allocator and log lines:

- Same sizes and decisions: a device buffer is rounded up to 256 bytes, a request of the host pool to 32
  with its offset a multiple of the alignment asked for, the planning allocator counts the same way (unit
  tests hold the arithmetic against that of the C++), the descriptors are handed out in the same order, the
  heap, flags and initial state of each memory type are those of the C++, and the "MEMORY ..." lines have
  the same text.
- `-poisonmi` and `-poisonbuf` fill where the C++ filled: a buffer right behind its creation, the
  constants of a stage when they are handed out.
- `vp9dx_linear_allocator.cpp` has no Rust: nothing calls it (`la_init`, `la_allocate`, `la_free` have no
  caller in the decoder, the player or the tools). Neither has `upload_helper` of `av1_memory.cpp`, for the
  same reason.
- The budget guard (the decision of `av1_create_gpu_decoder` whether the decoder fits what the application
  has left) is in `av1_core.cpp` and moves with step 4. It decides on the numbers of this module's planning
  allocator, which are unchanged.
- A number with one decimal that lies exactly between two (0.25 MiB) prints as the lower even one from
  Rust, as from the C runtime of the MSVC build; the runtime that `xwin` fetches prints it rounded up in
  the lines the C++ still writes. Seen in one line of the Linux build (`inter_mask_lut 0.3 MiB`), not a
  difference between Rust and C++.

Module 1 on CI (run 43286946982, commit c76576f): `rav1g-dec` 251 of 251 on WARP, the order check and the
137 streams with `-poisonmi` and with `-poisonbuf` pass, md5 per frame and stage dumps equal to
`warp_decoder` of the commit (`rust-equal`), 251 of 251 with the program of the Linux build, the test player
builds; `D3D12 DEVICE REMOVALS: 0` in every pass of the three decoders. The bindings of the C++ host are
made on the Windows runner with the libclang it has, and the C++ layout probe, compiled by MSVC, agrees
with them.

Module 2, queues:

- `DataPtrQueue` (a ring of 100 pointers) and `DataPtrQueueMT` (the ring behind a lock, with a condition
  to wait on) stay the C++ structs: they sit inside `Av1Core` and the shader library, and `av1_core.cpp`
  takes the lock of some of them itself. So the lock stays what `aom_thread.h` makes of a pthread mutex and
  condition on Windows, a critical section and a condition variable inside the struct, and the Rust takes
  and wakes them with the same calls. A Rust owner of the queues (channels, `Mutex` and `Condvar`) comes
  with step 4.
- Same behaviour, including what is odd about it: the ring starts at its first slot again whenever it
  runs empty, `MTQueuePush` does not wait when the ring is full, and a pop of an empty queue does nothing.
- Unit tests: the order of the ring across its wrap, and a thread that takes 1000 items another pushes.

Module 2 on CI (run 43289148532, commit 8991bd0): the same gates as module 1, all met; `D3D12 DEVICE
REMOVALS: 0` in every pass.

Module 3, shader library and constant tables:

- **The library** is still the C++ struct `compute_shader_lib`, because the frame pipeline reads its
  pipeline states and root signatures. Rust creates it, zeroed as its constructor left it, as the first
  field of a value of its own that also holds the threads; the handle of
  `av1_create_pipeline_cache_handle` points to that value, and Rust releases its 97 pipeline fields and 16
  layouts when the handle is destroyed. The 16 layouts and the 93 pipelines were created in the order of the
  C++, so the number in the log line of a pipeline that failed was the same; since 2026-12-22 the pipelines
  have an order of their own (`compile_rank`), and the line names the shader.
- **The bytecode** is in the FXC headers, which a C++ file has to include: the glue does and hands them
  over as a table by name. The program holds the same 93 of the 97 headers as before (CI checks the
  bytes).
- **The threads** are `std::thread`s at the priority the C++ gave them, and take their tasks by a shared
  counter, not from a `DataPtrQueueMT`. With that the fallback of the C++ is gone (pipelines on the
  calling thread when tasks and threads did not fit the queue of 100 entries; 93 and at most 6 did). A
  thread count below 0 counts as 0 (the C++ started no thread and created nothing). A creation that fails
  releases what it made (the C++ leaked the library).
- **The constant tables** (`av1_upload_luts`: random register of the film grain for luma and chroma, the
  Gaussian sequence, the wedge and inter-intra masks, the warp filter) are computed by the same
  arithmetic; unit tests hold the random register against the C++ function as it was written. The staging
  buffers are zeroed before they are filled. The C++ left the bytes it did not write as the heap gave
  them: behind the Gaussian sequence, and behind chroma masks smaller than 64 bytes.
- **Tables of the C and C++ sources** that Rust needs a copy of are in `host/tables.rs`, each with a test
  against its source: `block_size_wide`, `block_size_high` and `ss_size_lookup`, which are `static` in a
  header, against the bytes the C compiler of the build has (`rav1g_sys::c_table`, a table probe next to
  the layout probe); the Gaussian sequence against the text of `av1_compute.cpp`, for as long as that file
  is in the tree. Tables that are `extern` in the C headers (`warped_filter`, `wedge_params_lookup`,
  `ii_weights1d`, `ii_size_scales`) are read where they are.
- **The backend boundary** got the pipeline layouts (`LayoutDesc`: read buffers, written buffers,
  constant blocks, inline constants), the compute pipelines, and `Device::upload`, the blocking copy of
  constant data into buffers.

Module 3 on CI (run 43292284538, commit 6b764d1, with the merge of `cpp` 4b92364 under it): the same
gates, all met; `D3D12 DEVICE REMOVALS: 0` in every pass.

Module 4, the inverse transform stage (`av1_idct_run`), the first stage that records commands:

- **Order of the suggested list changed:** film grain is not a file of its own. `av1_filmgrain_run` is
  part of `loopfilters.cpp` and is called by the output copy of the same file, so it moves with module 5,
  as a Rust module of its own. Module 4 is `transform.cpp` alone.
- **The recording of commands** joins the backend boundary: `Commands` (the layout and the pipeline of
  the next dispatches, buffers and constant blocks at the binding slots, inline constants, dispatch, the
  barrier behind dispatches that wrote a buffer the next ones read). A place in a buffer is a
  `BufferLocation`, in D3D12 the GPU virtual address a root descriptor takes. The calls on the command
  list are those of the C++, one for one and in its order.
- **`host/core.rs`** has what the stages share: the command list, buffers, pipelines and layouts of the
  C++ structs as the types of the boundary, and the constants of a stage
  (`ComputeCommandBuffer::Alloc`: the next piece of the frame's upload memory, 256-byte steps, the fill of
  `-poisonbuf` when it is handed out). A stage writes the fields of a record one by one through a
  pointer, as the C++ did, and no others: what a record holds besides is part of what `-dumpstages`
  compares between the two decoders.
- **Calls into `av1_core.cpp`** (the timestamp behind a stage, the stage dumps) go the other way through
  `glue/av1_core_calls.cpp`, which gives those C++ functions `extern "C"` names.
- Tables: `tx_size_wide` and `tx_size_high` are copies with a test against the header; the scan orders
  (`av1_idct_scans`) are read where they are.

Module 4 on CI (run 43294200425, commit 6018f42): the same gates, all met (251 of 251, md5 of 1005 frames
and the stage dumps of 7 streams equal to `warp_decoder`); `D3D12 DEVICE REMOVALS: 0` in every pass.

Module 5, everything of `loopfilters.cpp`, as four Rust modules:

- `host/loopfilter.rs`: the deblocking filter (`av1_loopfilter_gpu`: the two shaders that list the edges,
  the vertical edges in two passes, in one since 0.9.0-alpha.8, the horizontal ones in one, or split by
  `-lfhsplit`).
- `host/postfilter.rs`: CDEF (`-cdefv1` or the default shader), superres, loop restoration, and
  `av1_cdef_looprestoration`, which orders them and moves the frame between the slot's frame buffer, the
  frame's own buffer and the back buffer.
- `host/film_grain.rs`: the grain parameters, the scaling functions and the random offsets of the grain
  blocks, and the three dispatches of the synthesis.
- `host/output.rs`: the output image and the copy into it (`av1_postprocess_copy_output`).

What is kept, call for call: the order of the dispatches and of the barriers, the fields written into
every record of constants (and no others), the lists the CPU writes for CDEF and loop restoration, the
layouts `-dumpstages` writes. In particular:

- **The unit fields of loop restoration** (25c85ca): a plane without restoration still gets a unit grid
  of one unit and the offset 0 in its record, so that no reader computes an address from what an earlier
  frame left there. The comment that says why went along.
- **Film grain copies its parameters from one record into the next** by reading them back from the upload
  memory, bytes the stage did not write included, as the C++ did (`data->params = gen_data->params`). The
  second record is part of what `-dumpstages` compares, so it has to hold the same bytes.
- **The output of a frame is two Rust functions with the glue between them.** When the application gives
  no output image the C++ raised the decoder's error with `aom_internal_error`, which leaves the decode
  call with a `longjmp` when the caller has set one up. A `longjmp` must not pass a Rust function, so the
  glue raises the error, between the call that asks for the image and the call that records the copy.
  When the error returns, the frame goes on without an image, as before.
- Unit tests hold the scaling function and the random register of film grain and the layout of the output
  image against the C++ arithmetic as it was written.
- The backend boundary got state transitions, copies between buffers, and the copy of a plane from a
  buffer into a texture of the application (`TextureRef`, `TextureSource`).

Checked before the push on the local decoder (wine, vkd3d, lavapipe): the 244 vectors of AOM plain, with
`-poisonbuf`, with `-cdefv1`, with `-lfhsplit 1` and `-lfhsplit 2`; and two synthetic streams with frame
size changes and with superres, 64 frames each, md5 equal to the C++ build of CI.

Module 5 on CI (run 43298091378, commit 3592709): the same gates, all met (251 of 251, md5 of 1005 frames
and the stage dumps of 7 streams equal to `warp_decoder`, the constants and lists of the stages among
them); `D3D12 DEVICE REMOVALS: 0` in every pass.

Module 6, everything of `prediction.cpp`, as three Rust modules:

- `host/blocks.rs`: `av1_mi_push_block`, which the tile threads call for every block the entropy decoder
  has decoded: the prediction blocks of the block counted into the lists of its tile, their places in the
  lists written behind the block's index base, the wavefront iteration of every intra transform block, the
  work counters of `-gputimedetail`. It is an `extern "C"` function of the entropy decoder's interface, so
  the C calls the Rust without glue.
- `host/prediction.rs`: the shader that writes the block records (`av1_prediction_gen_blocks`: the counts
  of the lists turned into where each list starts, the tile with the most iterations moved to the front),
  the passes of inter prediction with the lists of `-interfast`, the reconstruction, intra prediction along
  its wavefront or by the schedule of `-intrav2` (`av1_prediction_run_all`), the borders
  (`av1_inter_ext_borders`), and the dispatch counters of the inter breakdown.
- `host/intra_v2.rs`: the schedule of `-intrav2` (`intra_v2_place`, `intra_v2_sort`,
  `intra_v2_next_dispatch` of `dx/intra_v2_sched.h`, which stays for the host check
  `testing/intra_check`).

What is kept: the lists and the order of every index a block writes, the dispatches with their inline
constants and the barriers between the passes, the pipeline set only when it changes, the fields of the
records. In particular:

- **The loop the MSVC miscompilation hit** (1eebffe): the width and height of a transform block in 4x4
  units are computed once per plane, in front of the loops over the transform blocks, in luma and in
  chroma. In Rust that is where they would be written anyway; the comment says what happened to the C++.
- The wavefront step that luma and chroma share (the highest iteration of the units a block reads, plus
  one; the block's iteration written along its right and bottom edge) is one function, inlined into both.
- The inline constants of the reconstruction have five words the shader does not read. The C++ passed
  what its stack held there; Rust passes zeros.
- Inline functions of the C headers that the hot path needs are ported, not called through a wrapper
  (`is_interintra_pred`, `scale_chroma_bsize`, `av1_get_tx_size` with `av1_get_max_uv_txsize`,
  `av1_extract_interp_filter`, `get_ref_frame_buf`); `has_top_right` and `has_bottom_left`, which are
  functions of the entropy decoder, are called as before.

Tests that came with it (21 unit tests in `rav1g` now, run by `cargo test` on Windows with MSVC):

- **Function probes.** The C layout probe has the ported inline functions as real functions
  (`rav1g_sys::probe`), and the tests call both sides over all block sizes, modes and references.
- **The schedule of `-intrav2` against the C++ header.** The C++ probe has the three functions of
  `intra_v2_sched.h`; a test places the same few thousand blocks through the Rust port and through the
  header on frames of one and of several regions and compares the cell maps, the region lists, the sorted
  lists and every dispatch cut from them.
- **Tables.** 16 more tables that are `static` in the C headers (block and transform size tables, the
  subpel filters, the distance weights, the smooth weights) and the five of `av1_compute.h` (the list
  place of a block size, the overlapped prediction mask, the intra mode parameters) are Rust copies, each
  compared byte for byte with what the C or C++ compiler of the build has. The copies were written by a
  program that includes the headers, not by hand.
- The distance weights of compound prediction and the relative distance of order hints against the C++
  arithmetic as it was written.

Checked before the push on the local decoder: the 244 vectors of AOM plain, with `-interfast`,
`-interfastlists`, `-intrav2`, `-poisonbuf`, `-gputimedetail` and with four threads. `-intraopt` is no
check there: with the optimised intra shader that D3D12 implementation gives other frames in every run,
with the C++ build as with the Rust one (three runs of each on one stream, six different results).

Module 6 on CI (run 43304735545, commit 63a9e5f, with the merge of `cpp` 3b469c0 under it): the same gates,
all met: `rav1g-dec` 251 of 251 on WARP, the order check, 137 of 137 with `-poisonmi` and with
`-poisonbuf`, md5 of 1005 frames and the stage dumps of 7 streams equal to `warp_decoder` of the commit,
251 of 251 with the program of the Linux build, the timing smoke test with its counter checks, the test
player builds; `D3D12 DEVICE REMOVALS: 0` in every pass of the three decoders. `-interfast` runs with
`warp_decoder` in CI (251 of 251) and ran with `rav1g-dec` on the local decoder.

**CPU time of the recording, Rust against C++** (run 43307000147 of a throwaway branch: three programs
built from one checkout on one Windows runner, each stream decoded five times by each in turn with
`-gputime -t 4` on WARP; microseconds per frame, the median frame of a run, the lowest of the five runs).
`warp_decoder` is the MSBuild build with whole program optimisation; "C++ host" is `rav1g-dec` of the
commit before step 3 (a3719fc), the cargo build with the host in C++; "Rust host" is `rav1g-dec` of
63a9e5f.

| Timer | 2160p 8-bit, 20 frames | | | 1080p 10-bit, 16 frames | | | 720p 8-bit, 40 frames | | |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| | `warp_decoder` | C++ host | Rust host | `warp_decoder` | C++ host | Rust host | `warp_decoder` | C++ host | Rust host |
| record (all stages) | 43 | 44 | 42 | 264 | 265 | 219 | 160 | 157 | 134 |
| rec_gen_blocks | 29 | 30 | 28 | 30 | 30 | 29 | 27 | 28 | 28 |
| rec_idct | 6 | 5 | 6 | 21 | 20 | 21 | 15 | 13 | 14 |
| rec_pred | 8 | 8 | 7 | 37 | 36 | 37 | 33 | 32 | 31 |
| rec_loopfilter | 9 | 9 | 9 | 9 | 9 | 9 | 9 | 9 | 8 |
| rec_cdef_lr | 1 | 1 | 1 | 163 | 163 | 119 | 80 | 79 | 55 |
| rec_borders | 1 | 1 | 1 | 1 | 1 | 1 | 1 | 1 | 1 |
| rec_copy | 7 | 6 | 7 | 19 | 18 | 13 | 6 | 5 | 6 |
| entropy_sum (tile threads, with `av1_mi_push_block`) | 2922 | 3295 | 3310 | 6865 | 7327 | 7378 | 4264 | 4580 | 4571 |

- The recording in Rust costs what it cost in C++, stage by stage, and less where the CPU writes lists
  for a stage (CDEF and loop restoration: 119 against 163 microseconds at 1080p). The tile threads, which
  call `av1_mi_push_block` for every block, take the same time with the Rust function as with the C++ one
  (+0.5 %, +0.7 %, -0.2 %; the runs of one program differ by more).
- The frame of the 2160p stream is intra coded with few blocks, which is why its recording is short; a
  first run with 8 frames of it and means instead of medians (run 43304936153) had a single frame of
  several milliseconds in most runs of all three programs and said nothing.
- **Not from this step, but it shows here:** the cargo build of the entropy decoder is 7 to 13 % slower in
  the tile threads than the MSBuild build (`entropy_sum`: 3295 against 2922, 7327 against 6865, 4580
  against 4264), with the C++ host as with the Rust host. The C is compiled without whole program
  optimisation (`/GL`), which the MSBuild projects switch on and cargo cannot use. The test player links
  the MSBuild library today; when it links the Rust static library (step 5) this is what the console
  timing against `v0.3.0` will see, unless the C gets link time optimisation another way (clang-cl with
  LTO, or the entropy decoder stays an MSBuild library). Done since:
  [The entropy decoder with link time optimisation](#the-entropy-decoder-with-link-time-optimisation-2026-11-12).
- The console timing of the recording counters is the main session's.

Step 3 in numbers: 4,344 lines of C++ in 7 files left the cargo build (`av1_core.cpp`, 2,453 lines, is
what it still compiles of the host); the Rust host is 7,092 lines in 15 files of `crates/rav1g/src/host`
and 895 in `crates/rav1g/src/gpu`, tests and comments included; 516 lines of glue in 7 files stand
between the two until step 4.

**What step 4 inherits.**

- `av1_core.cpp` is the frame pipeline and everything that owns something: the creation of a decoder
  with the budget guard and the plan of its buffers, the pipeline slots and the pool of frame buffers,
  `av1_setup_frame` and the other functions the entropy decoder calls (`dx/av1_core.h`), the command buffer
  of a frame from prepare to commit, the completion thread and its fences, the output images and
  show-existing copies, the timestamps and CPU timers of `-gputime`, the stage dumps, `-asyncclear`.
- With it go the glue (`crates/rav1g-sys/glue`), the C++ bindings (`rav1g_sys::host`, `host.hpp`) and the
  C++ probes; the structs the stages read through pointers today (`Av1Core`, `av1_frame_thread_data`,
  `ComputeCommandBuffer`, the allocator, the queues, the shader library) become Rust types that own their
  buffers, pipelines and locks, and the `unsafe` of the stage functions shrinks to the calls of the C
  entropy decoder and of D3D12. `av1_tile_data` and the mode info stay C structs: the entropy decoder
  writes them.
- The backend boundary still lacks what `av1_core.cpp` does with D3D12 itself: the device and queues,
  command allocators and lists, fences, timestamp queries, readback and the copies of the stage dumps.
- The functions that write a record of constants field by field can take a zeroed record once both
  decoders are no longer compared stage dump by stage dump, or once the comparison leaves the unwritten
  bytes out.
- `aom_internal_error` leaves the decode call with a `longjmp`. The functions of step 4 that the entropy
  decoder calls and that raise it (`av1_setup_frame`: a frame the decoder was not created for, no frame
  buffer) need the same care as the output copy got in module 5: the error is raised from C, not from
  under a Rust frame.

### The entropy decoder with link time optimisation (2026-11-12)

The cargo build compiles the C of the entropy decoder (and the C++ that is left) for link time
optimisation, as the MSBuild projects do with `/GL` and `/LTCG` (commit 1face0c):

- **MSVC** (the build on Windows): `/GL` for every file, `/LTCG` at the link of `rav1g-dec` and of the
  tests (`/LTCG:incremental` since 2e890b2, which is what the MSBuild projects link with and makes faster
  code of the entropy decoder: [tile decode time at the end of step 4](#tile-decode-time-at-the-end-of-step-4)).
- **clang-cl** (the build on Linux, `cargo xwin`): `-flto` (full LTO; `lld-link` compiles the bitcode).
- `RAV1G_C_LTO=off` builds without, `thin` with ThinLTO under clang-cl: for measurements.

Why the first attempt with `/GL` ended in LNK1120 (unresolved externals): cargo copies a static library
of a build script into the `.rlib` of its crate, and rustc writes the symbol table of that archive
itself. It cannot read an object of `/GL`, which is the compiler's intermediate language and not COFF, so
the table had none of the C functions and the linker did not find them; `/LTCG` at the link changes
nothing about that. The libraries now go to the linker as `lib.exe` (or `llvm-lib`) wrote them
(`cargo:rustc-link-lib=static:-bundle=...` with the output directory as a search path), for both
compilers: what rustc reads of clang's bitcode would depend on its LLVM being as new as clang's.
`link.exe` restarts with `/LTCG` when it meets a `/GL` object, so a link without the flag works too (the
tests of the `rav1g` crate link that way); the two build scripts pass it.

The source fix for the MSVC miscompilation of `av1_mi_push_block` (1eebffe) is not touched by this: that
function is Rust in the cargo build, and the set decodes right with `/GL` (251 of 251, below).

**Tile decode time** (`entropy_sum` of `-gputime -t 4` on WARP, run 43312178597 of a throwaway branch: six
programs from one checkout on one Windows runner, the three clang-cl programs built on a Linux runner of
the same run; each stream decoded five times by each program in turn; microseconds per frame, the median
frame of a run; first number the lowest of the five runs, in brackets the mean of the five; the percentage
is of the lowest against `warp_decoder`):

| Program | 2160p 8-bit, 20 frames | 1080p 10-bit, 16 frames | 720p 8-bit, 40 frames |
| --- | ---: | ---: | ---: |
| `warp_decoder` (MSBuild, `/GL`) | 3068 (3169) | 6855 (6986) | 4308 (4366) |
| cargo, MSVC, no LTO (before) | 3436 (3508), +12.0 % | 7360 (7528), +7.4 % | 4664 (4724), +8.3 % |
| cargo, MSVC, `/GL` and `/LTCG` | 3138 (3229), +2.3 % | 7091 (7154), +3.4 % | 4484 (4497), +4.1 % |
| cargo, clang-cl, no LTO (before) | 3250 (3334), +5.9 % | 6860 (7024), +0.1 % | 4337 (4390), +0.7 % |
| cargo, clang-cl, ThinLTO | 3157 (3204), +2.9 % | 6893 (6987), +0.6 % | 4321 (4383), +0.3 % |
| cargo, clang-cl, full LTO | 3006 (3067), -2.0 % | 6607 (6763), -3.6 % | 4128 (4194), -4.2 % |

- **MSVC:** `/GL` takes the gap from 7 to 12 % down to 2 to 4 % (2 to 3 % by the means). The rest has the
  same sign on all three streams, so it is not noise, though the runs of one program differ by 2 to 3 %.
  What the MSBuild program has and this one cannot: its whole program optimisation covers the host too,
  where the function the tile threads call for every block (`av1_mi_push_block`) was C++ and is Rust
  here, behind a boundary the optimiser does not cross. Not measured: how much of the rest that is.
- **clang-cl:** without LTO it was already at the MSBuild program's speed on two of the three streams; with
  full LTO it is 2 to 4 % faster than the MSBuild program on all three. ThinLTO gains little over none.
  Full LTO is the default there: the C is 71 files and the link of the program takes a few seconds.
- Conformance with the `/GL` program and with the ThinLTO program in that run: 251 of 251 each; the
  layout and table tests pass against the `/GL` build of the C. The full LTO program runs the set in the
  `rust-cross-run` job of every push.
- For step 5 (the player links the Rust library and the C): objects of `/GL` are what `link.exe` of the
  player's build takes (with the 2 to 4 % above); bitcode of clang needs `lld-link` for the link of the
  player; a parser library built by MSBuild stays possible. The console timing decides.

### Step 4: frame pipeline (2026-11-12)

`av1_core.cpp` (2,453 lines) is one file, so the cargo build cannot leave it out part by part the way
step 3 left out files. For the parts of this step it compiles `crates/rav1g-sys/glue/av1_core_rest.cpp`
instead: the text of `av1_core.cpp` without what Rust has, with the Rust called through `extern "C"`
functions. `libav1/dx/av1_core.cpp` itself stays whole and unchanged for the MSBuild projects. The rest
file shrinks with every part and goes with the last; so do the glue, the C++ bindings and the C++ probes.

The parts, each green on CI before the next:

| Part | Out of the C++ rest | Rust | Notes |
| --- | --- | --- | --- |
| 1. Creation and release | the buffer plan (`av1_allocate_buffers`), the memory query, the budget guard and `av1_create_gpu_decoder`, the "MEMORY" summary, `av1_allocate_pbi`, the pool of frame buffers, `av1_destroy_gpu_decoder` (826 lines) | `host/create.rs` (1,424 with tests); `gpu/d3d12.rs` grows to 937 | see below |
| 2. Timers and stage dumps | the timers, timestamps and the record of a frame of the timing run (`-gputime`, `-gputimedetail`), the switches `av1_set_perf_callback`, `av1_set_perf_detail`, `av1_set_inter_fast`; the stage dumps (`-dumpstages`) (505 lines) | `host/perf.rs` (507), `host/stage_dump.rs` (536), `host/rest_calls.rs` (126, until part 4); `host/core.rs` 242; `gpu/d3d12.rs` grows to 1,054 | see below |
| 3. A frame on the decode thread | `av1_setup_frame` with the slot, the clears of `-asyncclear`, the back buffer, the references, the palette buffer and the coefficient layout; the other functions the entropy decoder calls (`av1_setup_macroblockd`, `av1_setup_sec_data`, `av1_setup_ext_coef_buffer`, `av1_intra_palette`, `av1_reallocate_frame_buffer`, `av1_release_fb_callback`, `av1_sequence_fits_decoder`, `av1_setup_context_buffers`); the command buffer from prepare to commit; `av1_decode_frame_gpu`; the switches `av1_set_async_clear`, `av1_set_intra_v2`, `av1_shader_variant` (825 lines) | `host/frame.rs` (1,341 with tests), `crates/rav1g-sys/host_entry.c` (47); `gpu/d3d12.rs` grows to 1,106 | see below |
| 4. Behind the submission | the completion thread with the fences, the return of frame buffers and slots, the clear of `-asyncclear`, the output images and their queue (`get_output_frame`), `av1_drain_gpu_decoder`, `av1_decode_sef` (show-existing copies) (297 lines) | `host/completion.rs` (341); `host_entry.c` grows to 58 | see below |
| 5. The structs | the glue file with the shader bytecode (222 lines of C++), the C++ bindings (`host.hpp`), the C++ layout, table and function probes | `host/types.rs` (509), `crates/rav1g-sys/shader_table.c` (217), `parser.h` and the module `rav1g_sys::parser` | see below |

Part 1, creation and release:

- **Same plan, same decisions, same lines.** The requests of the buffer plan are made in the order of
  the C++ with its integer arithmetic, once for the plan that only counts and once for the allocator
  (`CHECK_RESULT` is the macro `request!`). The budget guard asks the application's callback, waits for
  memory the system may still be returning in steps of 20 ms for as long as the answer grows (2 s at
  most, 300 ms without a gain of 1 MiB), and refuses or accepts with the text of the C++. The lines that
  are put together in a buffer of 640 bytes in the C++ (`snprintf`) are cut where it cut them.
- **The struct is still the C++ one** (`Av1Core` in the host pool of the application, zeroed). The C++
  constructor of the allocator is called through the rest file as long as C++ calls its virtual functions;
  what the destructor of `Av1Core` released (the interfaces of the slots and of the output contexts, the
  command list, the queue and the device, in that order) is released by hand.
- **The backend boundary** got what the pipeline owns: the device of a decoder that is given none (the
  first hardware adapter), the direct queue, command allocators, the command list, fences and their
  events.
- **A check of the lines in CI.** `testing/conformance/memory_lines.py` decodes a few streams in ten decoder
  configurations (sizes, bit depths, slots, low memory parts, the buffers of `-intrav2` and `-interfast`)
  with `-v` and keeps the decoder's "MEMORY" lines; the `conformance` job does it with `warp_decoder`, the
  `rust` job with `rav1g-dec`, and `rust-equal` wants the two sets equal line for line. Left out are the
  lines about the adapter's video memory, which differ from run to run, and one number: the size of the
  host pool, which counts from the first address of the application's memory that is a multiple of 256
  and so depends on where the program's allocator put that memory (32 bytes less in `rav1g-dec` than in
  `warp_decoder`; what is in use of the pool is the same and is compared).
- **`rav1g-dec -budget <MiB>`** gives the decoder a budget callback with a fixed answer, so the guard can be
  run on a desktop (`warp_decoder` has no such flag: its decoder is created without a callback).
- Tests: the cut of a line as `snprintf` cuts it, the slots and frame buffer counts of a configuration,
  the guard margin against the header.

Part 1 on CI (run 43319362547, commit 3358766): `rav1g-dec` 251 of 251 on WARP, the order check, 137 of
137 with `-poisonmi` and with `-poisonbuf`, md5 of 1005 frames and the stage dumps of 7 streams equal to
`warp_decoder` of the commit, 251 of 251 with the program of the Linux build; `D3D12 DEVICE REMOVALS: 0` in
every pass of the three decoders. The run is red for one thing, the new comparison of the "MEMORY" lines:
all ten cases were equal but for the size of the host pool named above, which the comparison leaves out
since the next commit.

**The budget guard against the C++** (run 43319488920 of a throwaway branch, where `warp_decoder` got the
same `-budget` flag): four decoder configurations (1080p 10-bit with 2 and with 4 slots, 2160p 8-bit, 16x16)
with eleven budgets each from 0 to 4000 MiB, 44 creations by each program. Every decision is the same,
with the same lines: refused after the wait of 300 ms in which the answer did not grow ("no longer
growing"), with the `MEMORY REFUSED` line and the task ending in an error; accepted with the same sum of
device buffers and margin; and the decoder that was then created has the same buffers.

Part 2, timers and stage dumps:

- **Ahead of the frame setup and the completion thread**, which use both: with these two in Rust the
  later parts call Rust, and the C++ rest calls them through `host/rest_calls.rs`, a module of `extern "C"`
  names that goes with the rest file. The calls of the stages into `av1_core.cpp`
  (`glue/av1_core_calls.cpp`) are gone: `host/core.rs` calls the Rust.
- **Timers.** The CPU timers of the frame that is being built are counters the tile threads add to as
  well; Rust uses them as atomics in place. The callback and the two switches are atomics. A frame's
  record is put together as before: the snapshot of the CPU timers taken at submit, the timestamps read
  back behind the frame's fence, each difference counted to its stage, and to its section and dispatch of
  the inter breakdown.
- **Stage dumps.** The callback and the frame list are behind a lock (the C++ had four globals that the
  decode thread and the completion thread read without one). The text of a layout is a `CString`.
- **The backend boundary** got timestamp queries (the heap, a timestamp at a point of the list, the
  resolve into a readback buffer, the frequency of a queue) and readback buffers (creation, the copy
  destination, a read of the first bytes).
- Checked before the push on the local decoder: the 244 vectors; the stage dumps of the first four frames
  of seven vectors (key and inter frames, 10-bit, film grain, two layers, a size change, intra-only
  frames, a show-existing frame) written by the build before this part and by this one, equal by
  `stage_dump.py compare`; the lines of `-gputime`, `-gputimedetail` and `-gputimeisolate -interfast`, the
  same lines with other numbers.

Part 2 on CI (run 43321473278, commit 07e4930): all jobs green: `rav1g-dec` 251 of 251, the order check,
137 of 137 with `-poisonmi` and with `-poisonbuf`, md5 of 1005 frames and the stage dumps of 7 streams
equal to `warp_decoder`, the "MEMORY" lines of the ten configurations equal, the timing smoke test with
its counter checks on the Rust timers, 251 of 251 with the program of the Linux build; `D3D12 DEVICE
REMOVALS: 0` in every pass.

Part 3, a frame on the decode thread:

- **`aom_internal_error` is raised by C.** Two functions of this part can end with the decoder's error,
  which leaves the decode call with a `longjmp` when the caller has set one up: `av1_setup_frame` (no
  palette buffer; no room for the coefficients of a frame with very small tiles) and `av1_decode_frame_gpu`
  (no output image). A `longjmp` must not pass a Rust function, so both are C functions now
  (`crates/rav1g-sys/host_entry.c`) that call the Rust in parts (`rav1g_setup_frame_begin`, `_coefs`, `_end`;
  `rav1g_decode_frame_record`, `_submit`) and raise the error between two parts. When the error returns
  (no jump set up) the next part runs, as the C++ went on behind the call. The glue that did this for the
  output copy alone is only used by `show_existing_frame` now, which is C++ until part 4.
- **The functions the tile threads call** (`av1_setup_macroblockd` once per tile, `av1_intra_palette` per
  palette block, the two that switch a tile to the share of a second slot) are `extern "C"` Rust
  functions the C calls directly, with the integer arithmetic of the C++ for every cursor a tile gets.
- **The frame setup** keeps its order: the slot, the clears (or the reason to skip one with `-asyncclear`),
  the schedule of `-intrav2`, the back buffer, the counts of the frame's buffer and of its references
  under the lock of the pool, then the palette buffer with its budget check and its "MEMORY" lines.
- **The command buffer**: reset of the slot's allocator and of the list, the constants from the start of
  the slot's upload memory; at commit the resolve of the timestamps, close, execute, the signal of the
  slot's fence and its event, and the snapshot of the CPU timers. The backend boundary got those calls
  (`CommandAllocator::reset`, `CommandList::reset` and `close_quietly`, `Queue::execute` and `signal`,
  `Fence::set_event`).
- The allocator no longer needs its C++ constructor: no C++ calls its virtual functions any more.
- Tests: the stamp of the intra schedule, a scaled reference, and the constants that the bindings do not
  carry over against the headers (`MAX_MB_PLANE`, `REF_INVALID_SCALE`, `TRANSLATION`,
  `YV12_FLAG_HIGHBITDEPTH`, the guard margin of a buffer).
- Checked before the push on the local decoder: the 244 vectors plain, with `-poisonbuf -t 4` and with
  `-intrav2 -interfast -asyncclear -t 4`; the stage dumps of seven vectors equal to those of the build
  before part 2; the unit tests of the crate under wine.

Part 3 on CI (run 43323944247, commit 76d8862): all jobs green, the same gates as part 2; `D3D12 DEVICE
REMOVALS: 0` in every pass.

Part 4, behind the submission:

- **The completion thread** is a `std::thread` (the C++ had the `pthread_create` of `aom_thread.h`, a
  `CreateThread`); its handle is kept in the decoder, and the drain pushes the item that ends the thread
  and joins it. What the thread does per work item is unchanged, in its order: the wait for the frame's
  fence, the stage dumps, the record of the timing run, the frame buffers back to the pool under its lock
  with one wake of a waiting decode thread, the second slot and then the slot back to their pools (the
  clear of `-asyncclear` in between), the output image to the application's notification or to the queue
  that `get_output_frame` reads, the timing callback, the work item back to its pool.
- **`av1_decode_sef`** is C that calls two Rust parts, like `av1_decode_frame_gpu`: the application is
  asked for the output image in the first, the error for a missing image is raised by the C, and the copy
  is recorded and submitted in the second.
- **No C++ is left of the host in the cargo build** but one file of glue, `glue/av1_compute.cpp`, which is
  the table of the shader bytecode (the FXC headers are C++ only in that they need a typedef). The rest
  file, `host/rest_calls.rs` and four glue files are gone.
- Checked before the push on the local decoder: the 244 vectors plain, with `-poisonbuf -t 4`, with
  `-intrav2 -interfast -asyncclear -t 4 -slots 4` and with `-gputimedetail -slots 3 -poisonmi`; the stage
  dumps of seven vectors (a show-existing frame among them) equal to those of the build before part 2; the
  lines of the three timing modes; a refused creation (`-budget 5`), which releases a decoder that never
  had a completion thread; the unit tests of both crates under wine.

Part 4 on CI (run 43325739898, commit a53221e): all jobs green, the same gates; `D3D12 DEVICE REMOVALS:
0` in every pass.

Part 5, the structs:

- **The structs of the host are Rust's own** (`host/types.rs`): the decoder, a pipeline slot, the command
  buffer of a slot, the allocator with its buffer descriptors, the shader library, the queues, the
  schedule of `-intrav2`, the records of the timing run and of the stage dumps, and the numbers of the
  block lists. They keep the names and the fields they had, so the stages read them as before. A field
  that was a COM pointer is the interface or the backend type that wraps it, or none (`Option`); the
  locks and conditions are those of Windows that `aom_thread.h` made of pthread ones.
- **Same layouts, on purpose** (`repr(C)`, and an assertion on the sizes of the decoder and of the
  allocator, 67,384 and 7,296 bytes). Both lie in the host pool of the application, whose size the memory
  query reports: with the sizes of the C++ structs a configuration takes the same host memory from both
  decoders, an application's pool fits either, and the "MEMORY" lines of the two stay equal (CI holds
  them against each other). And a decoder is created zeroed, which is a valid value of every field.
- **What the entropy decoder shares with the host stays C and is bound as C**: `parser.h` and the module
  `rav1g_sys::parser` (bindgen in C mode) have `AV1Decoder`, `AV1_COMMON`, `MACROBLOCKD`, the state of a
  tile thread, the frame buffer descriptions (`YV12_BUFFER_CONFIG`, `HwFrameBuffer`, `HwOutputImage`), the
  tile's cursors, the enums and limits of the bitstream and the tables the host reads. The layout probe of
  step 2 covers them: 11 more structs, 34 in all with 619 fields, each size, alignment and offset as the
  C compiler of the build has it. The decoder is a pointer the entropy decoder never looks behind
  (`struct Av1Core *`).
- **No C++ in the library.** The table of the shader bytecode is C (`shader_table.c`: the FXC headers need
  one typedef). The build script compiles C only; the C++ files of `libav1/dx` are skipped by name, and a
  C++ file of the project that is not one of them stops the build.
- **Gone with the C++:** `rav1g_sys::host` and `host.hpp`, the C++ layout probe of 13 structs, the probe of
  the `-intrav2` scheduler and its test against `dx/intra_v2_sched.h` (the header is C++; the Rust port is
  held by the conformance runs with `-intrav2`), the C++ table probe. The five tables of `dx/av1_compute.h`
  are still tested against the header, by reading its text, as the Gaussian sequence is.
- **Left as it was:** the queues are still the ring of 100 pointers behind a critical section, and the
  inter breakdown and the tile counters of the timing run are still memory of the C runtime. `extern "C"`
  functions named `rav1g_*` that only Rust calls now (the allocator, the queues, the stages) keep that
  form. All three are for the clean-up that comes with the Rust API of step 5, when `Decoder` owns the
  state.
- Checked before the push on the local decoder: the unit tests of the three crates under wine (29, 4 and
  6 tests; the layout test with 34 structs and 619 fields), the 244 vectors plain and with the three
  flag sets of part 4, the stage dumps of seven vectors equal to those of the build before part 2, the
  "MEMORY" lines of five streams as before.

Part 5 on CI (run 43328398581, commit 97722ee): all jobs green: `rav1g-dec` 251 of 251 on WARP, the order
check, 137 of 137 with `-poisonmi` and with `-poisonbuf`, md5 of 1005 frames and the stage dumps of 7
streams equal to `warp_decoder`, the "MEMORY" lines of the ten configurations equal, the timing smoke
test, 251 of 251 with the program of the Linux build, the unit tests (29, 4 and 6; the layout test with
MSVC as the C compiler); `D3D12 DEVICE REMOVALS: 0` in every pass of the three decoders. The same commit
with the workflow's `experiments` input (run 43328491590): the whole set again with `rav1g-dec` and
`-interfast`, with `-poisonbuf` and with both, 251 of 251 each, 0 device removals.

Step 4 in numbers: `av1_core.cpp` (2,453 lines) is `host/create.rs`, `frame.rs`, `completion.rs`,
`perf.rs`, `stage_dump.rs` and `types.rs` (4,676 lines with tests and comments) and 59 lines of C
(`host_entry.c`). The Rust host is 11,590 lines in 21 files of `crates/rav1g/src/host` and 1,267 in
`crates/rav1g/src/gpu`. The 516 lines of glue, the C++ bindings and the C++ probes of step 3 are gone.

#### CPU time of the recording at the end of step 4

Run 43328488394 of a throwaway branch: `warp_decoder` (MSBuild) and `rav1g-dec` of 97722ee from one
checkout on one Windows runner, `rav1g-dec` of the Linux build (clang-cl) of the same run; each stream
decoded five times by each program in turn with `-gputime -t 4` on WARP; microseconds per frame, the
median frame of a run, the lowest of the five runs. 2160p first: it is the size that is not fast enough
yet, and what speed is judged by.

| Timer | 2160p 8-bit, 20 frames | | | 1080p 10-bit, 16 frames | | | 720p 8-bit, 40 frames | | |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| | `warp_decoder` | Rust, MSVC | Rust, clang-cl | `warp_decoder` | Rust, MSVC | Rust, clang-cl | `warp_decoder` | Rust, MSVC | Rust, clang-cl |
| record (all stages) | 44 | 42 | 42 | 272 | 228 | 230 | 162 | 142 | 140 |
| rec_gen_blocks | 28 | 28 | 28 | 30 | 31 | 31 | 30 | 30 | 30 |
| rec_idct | 6 | 6 | 6 | 21 | 22 | 23 | 16 | 16 | 17 |
| rec_pred | 8 | 7 | 7 | 37 | 38 | 37 | 33 | 32 | 32 |
| rec_loopfilter | 9 | 9 | 8 | 9 | 9 | 10 | 9 | 9 | 9 |
| rec_cdef_lr | 1 | 1 | 1 | 165 | 120 | 128 | 81 | 61 | 58 |
| rec_borders | 1 | 1 | 1 | 1 | 1 | 1 | 1 | 1 | 1 |
| rec_copy | 6 | 7 | 7 | 20 | 17 | 17 | 7 | 7 | 7 |
| submit | 270 | 271 | 262 | 979 | 984 | 985 | 864 | 875 | 864 |
| setup (with the wait for a slot) | 259,057 | 259,125 | 263,938 | 807,431 | 807,312 | 811,144 | 64 | 64 | 66 |
| memset (the clears of a frame's setup) | 396 | 393 | 401 | 118 | 118 | 117 | 61 | 60 | 61 |
| frame (decode thread, setup to submit) | 269,249 | 270,037 | 269,594 | 810,810 | 810,820 | 814,628 | 2,785 | 2,930 | 2,793 |

- The frame pipeline in Rust costs what it cost in C++: the recording as after step 3 (less where the CPU
  writes lists), the submit, the clears and the setup the same. On WARP the setup of a 2160p or 1080p
  frame is the wait for a pipeline slot, that is for the GPU work of the frame two before it, in all
  three programs.
- The decode thread of the 720p stream takes 5 % longer in the MSVC program (2,930 against 2,785): it
  decodes tiles itself, and that is the tile decode time of the next section.

#### Tile decode time at the end of step 4

`entropy_sum` (the time of the tile threads, with the block lists) is where the two builds of the Rust
decoder differ from each other and, the MSVC one, from `warp_decoder`. Three runs of throwaway branches,
each with all its programs on one Windows runner and seven rounds; microseconds per frame, the median
frame of a run, the lowest of the seven runs, in brackets the mean of the seven; the 2160p stream was
decoded twice per run, at the start and at the end.

**1. Step 3 against step 4** (run 43330704655; `rav1g-dec` of 1face0c, the build before step 4 with the
same link time optimisation, and of 97722ee):

| Stream | `warp_decoder` | Rust, MSVC, before step 4 | Rust, MSVC, step 4 | Rust, clang-cl, step 4 |
| --- | ---: | ---: | ---: | ---: |
| 2160p, first pass | 1710 (1790) | 1726 (1818), +0.9 % | 1932 (2022), +13.0 % | 1752 (1830), +2.5 % |
| 2160p, second pass | 1651 (1690) | 1685 (1721), +2.1 % | 1841 (1915), +11.5 % | 1635 (1682), -1.0 % |
| 1080p 10-bit | 4132 (4718) | 4337 (4699), +5.0 % | 4483 (4846), +8.5 % | 4130 (4468), 0.0 % |
| 720p | 2623 (2724) | 2671 (2815), +1.8 % | 2832 (2948), +8.0 % | 2549 (2643), -2.8 % |

The MSVC program of step 4 was 9 to 12 % slower on the 2160p stream than the one before step 4 on that
runner (3 % at 1080p, 6 % at 720p), and the clang-cl program was not.

**2. Part by part** (run 43333372366, another runner, a slower one; `rav1g-dec` of each part of step 4,
MSVC):

| Stream | `warp_decoder` | before step 4 | part 1 | part 2 | part 3 | part 4 | part 5 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2160p, first pass | 3149 | 3302 | 3357 | 3284 | 3425 | 3265 | 3417 |
| 2160p, second pass | 3174 | 3312 | 3433 | 3247 | 3376 | 3325 | 3413 |
| 720p | 4353 | 4578 | 4647 | 4520 | 4495 | 4493 | 4519 |

On this runner step 4 is 3 % slower than the build before it on the 2160p stream and 1 % faster at
720p, and no part stands out: the parts lie within 5 % of each other without an order (part 2 and part 4
are faster than the build before step 4, part 1 and part 3 slower). So the difference of the first run
is not the cost of one piece of Rust: it comes and goes with the machine and with small changes of the
program.

**3. What it is, as far as it is known** (the analysis is GPT 6.1 Sol's, from the two programs of run
43328491590 and from its own runs 43332697462 and 43334799404):

- It is not a call that got slower. `warp_decoder` calls `av1_mi_push_block` out of line as well; the
  function the tile threads call for every block is the same instruction stream in the build before step
  4 and in step 4; all 60 C files of the entropy decoder are compiled at the link in both; both clear with
  the `memset` of the C runtime. The large clear of a tile's block map (7.5 MB at 2160p) happens once, in
  the first decoded frame, not per frame.
- 85 to 90 % of the gap at 2160p is in the C of the entropy decoder itself (parsing and tile setup 2229
  against 2100 microseconds with timers added for the purpose; the loop over the block lists 143 against
  131). And MSVC made other code of that C in the cargo link than in the MSBuild link: `decode_partition`
  5144 bytes against 2532, the symbol decoder `od_ec_decode_cdf_q15` 694 against 590, its standard variant
  520 against 300.
- **The link mode.** The MSBuild projects link with `/LTCG:incremental`, cargo linked with `/LTCG`; the
  code generator of the link is not the same in the two modes. With `/LTCG:incremental` the three
  functions have the sizes and the instructions of `warp_decoder`.

**4. The link variants side by side** (run 43337492684; `head` is 97722ee):

| Stream | `warp_decoder` | Rust, MSVC, `/LTCG` (head) | Rust, MSVC, `/LTCG:incremental` | the same with Rust `lto = "fat"`, one codegen unit | Rust, clang-cl |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2160p, first pass | 2957 (3039) | 3198 (3254), +8.2 % | 3065 (3133), +3.7 % | 3184 (3298), +7.7 % | 2956 (3080), 0.0 % |
| 2160p, second pass | 2954 (3004) | 3163 (3229), +7.1 % | 3064 (3146), +3.7 % | 3167 (3208), +7.2 % | 2925 (3004), -1.0 % |
| 1080p 10-bit | 6830 (6882) | 7057 (7173), +3.3 % | 6967 (7071), +2.0 % | 6939 (6989), +1.6 % | 6662 (6745), -2.5 % |
| 720p | 4257 (4311) | 4403 (4450), +3.4 % | 4346 (4383), +2.1 % | 4330 (4382), +1.7 % | 4161 (4226), -2.3 % |

- **`/LTCG:incremental` is adopted** (commit 2e890b2; on CI in run 43341601469 with every gate of part
  5 met and 0 device removals): 3 to 4 % less tile time at 2160p (3065 against 3198, 3064 against 3163),
  1 % less at 1080p and 720p. The link leaves `rav1g_dec.iobj` (7.4 MB) and
  `rav1g_dec.ipdb` (1.2 MB) in the output directory of the program's build script under `target`; a build
  after a change of the program's Rust relinks in 3 s. `RAV1G_C_LTO=off` still builds without.
- **Rust `lto = "fat"` with one codegen unit is not adopted.** On top of the incremental link it takes
  the gain at 2160p back (3184 and 3167: where the plain link was), gives 0.4 % at 1080p and 720p, and
  makes the recording slower (all stages 242 against 218 microseconds at 1080p, CDEF and loop restoration
  lists 134 against 113). In run 43332697462, on the plain link and with timers added, it had been the
  fastest at 2160p; next to the incremental link it is not.
- **clang-cl** (the Linux build, full LTO of the C) is at the speed of `warp_decoder` at 2160p and 2 %
  faster at the other two sizes, in every run. It is the build to look at for the player's library in
  step 5.

**5. What is left, and not explained.** With the incremental link the MSVC program is still 3.7 % slower
than `warp_decoder` in the tile threads at 2160p and 2 % at the other two sizes. The same C, compiled
at the link by the same compiler in the same mode, next to a host that is Rust instead of C++: the
program around the C is another one, and so is what the optimiser sees of the functions the C calls
(in `warp_decoder` they are C++ it compiles too; here they are calls out of the code it knows). How much
of the 3.7 % that is, and how much is where the code landed, is not known. The 12 % of run 43330704655
was this plus the link mode plus that runner; the run that measured the parts on another runner shows
how much of it moves with the machine. Not tried, for later: `/O2` for `entdec.c`, `decodeframe.c` and
`decodetxb.c`, profile guided optimisation, and the Rust and the C in one LTO unit under clang
(`-Clinker-plugin-lto`).

#### What step 5 needs

- **The interface.** `rav1g::Decoder` exists as a thin owner of the C interface (`aom_codec_*`); step 5
  makes it the safe API of the design (a device and a queue or none, a temporal unit in, frames out as
  resources with fences, the settings) and generates `rav1g.h` with `cbindgen`. `Config::memory_available`
  is the budget callback of this step in raw form.
- **Which toolchain builds the library the player links.** The tile threads are the CPU limit at 4K, and
  the three choices differ there: C objects of MSVC `/GL`, linked by the player's `link.exe` with
  `/LTCG:incremental` (3.7 % behind the MSBuild library at 2160p in the last run); the clang-cl build with
  full LTO (level with it or ahead), which needs `lld-link` for the link of the player, or objects of
  clang without LTO (at 2160p 6 % behind in run 43312178597); or the entropy decoder as the MSBuild
  library it is today, with the Rust host as a second library. The console timing decides.
- **The C runtime.** The workspace links the static runtime (`+crt-static`); a UWP app links the DLL
  runtime of the VCLibs framework package. The player needs the C and the Rust built for that runtime.
- **The app container.** The standard library of `x86_64-pc-windows-msvc` imports Win32 functions without
  regard to what an app container offers; `x86_64-uwp-windows-msvc` is tier 3 and needs a nightly compiler
  to build the standard library. What the host uses of `std` is threads (the completion thread, the
  pipeline threads of the shader library), a lock, formatting and the allocator; an import the console
  does not have shows only on the console.
- **The host pool.** The decoder still lies in memory the application hands over, sized by the memory
  query, with the layouts of the C++ structs. When `Decoder` owns its state that can go (the queues as
  Rust queues, the inter breakdown and tile counters as Rust allocations, the `rav1g_*` functions that
  only Rust calls as plain functions); the "MEMORY" lines about the host pool then change, and the
  comparison of the lines in CI with them.
- **The C++ sources.** `libav1/dx/*.cpp` leave the tree when the player links the Rust library; with them
  go `warp_decoder`'s copy of the host, the `rust-equal` job in its present form, and the tests that read
  `av1_compute.cpp` and `av1_compute.h`.
- **Console tests for the parent:** the md5 set (8-bit and 10-bit, hidden frames, film grain, global
  motion, layers, size changes, scaled references, superres), `-gputime` against `v0.3.0` with the tile
  threads and the decode thread first, creation and release of 15 decoders in a row with the budget guard
  (the lines of the guard and of the release are those of the C++), a refused creation, a decode error
  between setup and submit (the slot is taken back), `-asyncclear`, `-slots 3` and `4`, `-lowmem`.

Seen on the way, not part of the port: on the local decoder (wine, vkd3d, lavapipe) a decoder without
the shared back buffer (`-lowmemparts 0`) gives wrong frames for 147 of the 244 vectors, with the C++
frame pipeline as with the Rust one; on WARP the same configuration decodes right (the case
`1080p-10bit-nolowmem` of the "MEMORY" lines passes its md5 check with both programs). Not looked into.
(2026-12-22: 41 of the vectors, a 16x64 one among them, are right in this configuration;
[memory.md](memory.md), "Only with the shared back buffer".)

### Step 5: Rust API and C ABI (2026-11-12)

Three parts: what an application in an app container needs of the library (the C runtime, the imports),
the two interfaces, and the UWP test player on the Rust library.

#### Part 1: the C runtime and the app container

**The C runtime.** The programs of the workspace link the static runtime (`+crt-static` in
`.cargo/config.toml`); a UWP app links the DLL runtime of the VCLibs framework package. The library for
such an application is built with the target feature switched off, in a target directory of its own so
that the two builds do not replace each other:

```
CARGO_ENCODED_RUSTFLAGS=-Ctarget-feature=-crt-static<0x1f>--cfg<0x1f>windows_slim_errors
RAV1G_C_LIB_DIR=<directory>
cargo build --release -p rav1g --lib --features capi,app-container --target-dir target/app-container
```

- `cc` compiles the C with `/MD` when the target feature is off (it reads `CARGO_CFG_TARGET_FEATURE`), so
  the build script needs no switch of its own. Nothing changes for `rav1g-dec`.
- `CARGO_ENCODED_RUSTFLAGS` (flags separated by the byte 0x1f) and not `RUSTFLAGS`: with plain cargo
  either replaces the flags of `.cargo/config.toml`, but `cargo xwin` 0.23.1 adds the flags of that file
  behind those of `RUSTFLAGS`, and the static runtime wins. The encoded variable is the same everywhere.
- `--features app-container`: the C is compiled with `WINAPI_FAMILY=WINAPI_FAMILY_APP`, which is what
  MSBuild defines for `libav1.vcxproj`: the headers of the Windows SDK then declare only what an app
  container application may call, so the C cannot use anything else.
- The crate is a `staticlib` as well as an `rlib`: `rav1g.lib`. The two libraries of the C
  (`rav1g_c.lib`, `rav1g_c_speed.lib`) are not in it (link time optimisation: see "The entropy decoder
  with link time optimisation"); `RAV1G_C_LIB_DIR` names a directory the build copies them to. An
  application links the three.
- Which runtime DLL the program then imports from is decided by its link: with the import libraries of
  the player's MSBuild environment (the `store` directory of the toolset) it is `vcruntime140_app.dll`.

Since 2026-11-19 the library has no C ([No C in the library](#no-c-in-the-library-2026-11-19)):
`RAV1G_C_LIB_DIR` and `rav1g_c.lib` are gone, an application links `rav1g.lib` alone, and the feature
`app-container` no longer changes what is compiled.

**The app container.** The question was whether the standard library of `x86_64-pc-windows-msvc`, which
does not care about app containers, can be in a UWP app, or whether the tier-3 target
`x86_64-uwp-windows-msvc` (nightly, `-Zbuild-std`) is needed. Answer: the stable target is used. The
analysis of the imports is GPT 6.1 Sol's (which component brings which import, what the linker does with
them, what is known about the console), from a DLL that has the interface of the library linked with
`lld-link /appcontainer`; the numbers below are of the same link with the functions of `rav1g.h`.

- **Linked the way cargo links (the Rust library first): 48 functions from `kernel32.dll`**, two from
  `ntdll.dll`, one from `oleaut32.dll`. The C++ player imports from none of the three: its Win32
  functions come through the API sets that `WindowsApp.lib` names (`api-ms-win-core-*.dll`).
- **Where the 48 come from.** Not from the standard library: it declares its functions by name and takes
  them from whatever import library the link has. They come from the `windows` crates
  (`windows-link` 0.2.1), which always declare their functions as raw imports (`raw-dylib`) of a named
  DLL, for every function of every module that is enabled, used or not: the `rav1g.lib` that was looked
  at has 1,032 such import members, 365 of them for `kernel32.dll`. The linker looks for a function first in the library whose
  object asked for it, so a call of the standard library, of the C or of the C runtime that is in
  `rav1g.lib` finds the `kernel32.dll` member there before it looks at `WindowsApp.lib`.
  `/NODEFAULTLIB:kernel32.lib` changes nothing: the members are in `rav1g.lib` itself.
- **`WindowsApp.lib` in front of the libraries of the decoder removes all 48, with `lld-link`.** The same
  functions then come from the API sets. `lld-link` takes a function from the first library on its
  command line that has it.
- **`link.exe` does not work that way**, and it is what links the player. It looks for a function first
  in the library whose object asked for it, then in the libraries behind that one, then from the start
  of the command line. With `WindowsApp.lib` in front the player's program still imported 41 functions
  from `kernel32.dll` (throwaway run 43352281782): those that have an import member in `rav1g.lib`, and,
  with `kernel32.lib` on the line behind the decoder's libraries, those of the standard library that
  have none. So two things are done for a link with `link.exe`:
  `testing/uwp_imports/prune_import_members.py` takes the import members for desktop DLLs out of
  `rav1g.lib` (967 of 1,356 members: `kernel32.dll` 365, `dbghelp.dll` 193, `advapi32.dll` 158,
  `pdh.dll` 101 and ten more DLLs; those for `d3d12.dll`, `dxgi.dll`, the API sets and
  `bcryptprimitives.dll` stay), and the player's link has `WindowsApp.lib` right behind the decoder's
  libraries: `rav1g.lib`, `rav1g_c.lib`, `rav1g_c_speed.lib`, `WindowsApp.lib`, then `ntdll.lib`,
  `userenv.lib` and `kernel32.lib` for functions of the standard library that are in the objects the
  linker loads and not in the program it writes (file and pipe calls of `ntdll.dll`, the home directory
  of `userenv.dll`, `QueryDosDeviceW` of `kernel32.dll` since Rust 1.100).
- **`--cfg windows_slim_errors`** takes the one import from `oleaut32.dll` out (`GetErrorInfo`, the
  extended error text of `windows-result`; it is in `WindowsApp.lib`, so it was no risk, only one DLL
  more).
- **What is left: two functions of `ntdll.dll`, `NtWriteFile` and `RtlNtStatusToDosError`.** The standard
  library writes the message of a panic to the standard error handle with them. `panic = "abort"` does
  not remove them. `ntdll.dll` is in every process, and Microsoft's dependency checker for console titles
  lists it among the DLLs of the core system; whether a program in the console's app container may
  import from it by name is not documented, and is what the console test of the packages answers.
- **Four API sets the C++ player does not import from** come with the standard library's panic output and
  backtrace: `api-ms-win-core-console-l1-1-0` (`GetConsoleMode`, `GetConsoleOutputCP`, `WriteConsoleW`),
  `api-ms-win-core-string-l1-1-0` (`MultiByteToWideChar`, `WideCharToMultiByte`),
  `api-ms-win-core-libraryloader-l1-2-1` (`LoadLibraryA`) and `api-ms-win-core-string-obsolete-l1-1-0`
  (`lstrlenW`). All four are names of `WindowsApp.lib`.
- Not in the program although the library has objects that name them: `userenv.dll`, the other file and
  pipe functions of `ntdll.dll`, `bcryptprimitives.dll` (the random seed of hash maps).
- **Why `kernel32.dll` matters.** It is not only a rule of the store's certification: a native component
  whose imports named `kernel32.dll` did not load on the console in a published case of 2016, and loaded
  once the imports went through the API sets. Nothing public says that the app system of the console has
  a `kernel32.dll` with the exports of the desktop.

**The check** (`testing/uwp_imports`; the checker and the first list are Sol's): `check_imports.py` reads
the normal and the delayed imports of a linked program and holds the DLLs against
`player-dlls-allow.txt`: the DLLs of the C++ player, the four API sets above, and of `ntdll.dll` the two
functions and nothing else. `kernel32.dll` and the desktop runtime (`vcruntime140.dll`) are not in the
list. The `rust-cross` job builds the library as above with clang-cl, links it with
`testing/uwp_imports/link_probe.sh` into a DLL with the 32 functions of `rav1g.h`, `WindowsApp.lib` first,
and checks that DLL (99 functions of 30 DLLs; the desktop runtime is allowed there, the Linux build has no
other). The player job checks the programs of its packages.

**The fallback, should the console refuse the two imports from `ntdll.dll`** (approved for the console
build of the player; not built now): the UWP target on a pinned nightly compiler, with the standard
library built from source and panics that abort without a message:

```
rustup toolchain install nightly-2026-11-13 --profile minimal --component rust-src --component rustfmt
RUSTFLAGS="-Ctarget-feature=-crt-static -Zunstable-options -Cpanic=immediate-abort --cfg windows_slim_errors"
cargo +nightly-2026-11-13 build --release -p rav1g --lib --features capi,app-container \
  -Zbuild-std=std,panic_abort --target x86_64-uwp-windows-msvc
```

Sol linked that library the same way: 81 functions of 25 DLLs, none from `kernel32.dll`, `ntdll.dll`,
`userenv.dll`, `oleaut32.dll` or `bcryptprimitives.dll`. It costs the panic message and the backtrace (a
panic ends the program at once), and a compiler that is not stable. The console build is what the
decoder is for (hardware decoding on devices with a small GPU; a desktop PC has software decoders), so
this is no loss elsewhere: the desktop build, `rav1g-dec` on WARP, is the test harness of CI and stays
on whatever compiler the library needs.

#### Part 2: the Rust interface and the interface for C

**`rav1g`, the Rust interface** (`crates/rav1g/src/lib.rs` and `device.rs`, `decoder.rs`, `output.rs`,
`switches.rs`, `error.rs`):

| Type | What |
| --- | --- |
| `Device` | a D3D12 device, the direct queue the decoders submit to, and the compute pipeline states of the decoder on that device. `Device::new` makes its own (the first hardware adapter), `Device::with_d3d12` takes the application's device, with its queue or without. A decoder keeps a handle of its device, so the three live as long as a decoder needs them |
| `Settings` | the frame size and bit depth, tile threads, pipeline slots, `LowMemory` (the memory reductions as a set), the buffers of `intra_v2` and `inter_fast`, packed 10-bit output, the operating point, the output of all layers, and `memory_available`, the budget callback as a closure. `Settings::memory_requirements` is the memory query |
| `Output` | the application's side of the output, a trait: `image` gives an `OutputImage` for a frame that will be shown (a buffer with its mapping, one texture per plane, or both), `frame` gets the `Frame` when the GPU has written it, `unused` gets an image back that was not written, `end_of_frames` follows a drain |
| `Frame` | the image back, the size, bit depth and kind of the frame, the value passed with its temporal unit, `plane` (the rows of a plane in the mapped buffer) and `d3d12_fence` (the fence of the command list that wrote the frame, and its value) |
| `Decoder` | `new` (a device, settings, an output), `decode` (a temporal unit and a value for its frames), `drain`, the two layer controls; dropped, it waits for its frames and releases |
| `switches` | the process-wide choices of the test programs (CDEF and intra shaders, the fast inter path, the clears, the experiments, the fill pattern of the debugging runs), and the timing records, the stage dumps and the log as closures |
| `Error`, `ErrorCode` | the kind of an error, its text and what the decoder said about it; `ErrorCode::NeedsReconfigure` for a sequence the decoder does not fit |

- **Nothing unsafe is asked of the caller** but one promise: `OutputImage::buffer` is `unsafe` because the
  mapping it is given must stay valid while the decoder has the image. The decoder holds a reference of
  every resource of an image from `image` to `frame` (the C interface took pointers and trusted the
  application). The switches are safe functions: they are atomic values, and what a change in the middle
  of a frame costs is a wrong frame, not memory.
- **Frames with fences.** A frame is handed over when its command list has completed, as before: the
  completion thread waits for the fence of the frame's slot and then calls the output. `Frame::d3d12_fence`
  gives that fence and the value it reached. Nothing has to wait on it today; it is part of the frame so
  that the interface stays when a later step hands frames over ahead of their completion.
- **Underneath** the decoder is still created and driven through the entry points of the entropy decoder
  (`aom_codec_dec_init`, `aom_codec_decode`: C, part of the parser), and lies in a host pool that
  `Decoder` allocates; both are private to the crate now (`rav1g::sys` is hidden from the documentation).
  The GPU backend boundary is as it was: the interface names D3D12 in the methods that are about D3D12
  (`with_d3d12`, `d3d12_device`, `d3d12_fence`, the resources of an image), and `crates/rav1g/src/gpu`
  got one accessor (the fence of a slot as the interface of the backend).

**`rav1g.h`, the interface for C** (`crates/rav1g/src/capi.rs`, feature `capi`): the Rust interface
behind C types, 32 functions. `rav1g_device_create` (the application's `ID3D12Device *` and queue, or
null for the decoder's own), `rav1g_peek_stream_info`, `Rav1gSettings` with the output callbacks
(`get_image`, `frame`, `unused`, `end_of_frames`) and the budget callback, `rav1g_decoder_create`,
`_decode`, `_drain`, `_destroy`, the layer controls, `rav1g_memory_requirements`, the switches
(`rav1g_set_*`), `rav1g_last_error` and the decoder's error texts. `Rav1gStatus` has the numbers of
`ErrorCode`.

- `crates/rav1g/include/rav1g.h` is written by cbindgen from `capi.rs`
  (`cargo run -p rav1g-header`), is in the tree, and CI fails when it is not what the source gives
  (`cargo run -p rav1g-header -- --check` in the `rust-cross` job). The tool builds for the machine it
  runs on; it is not one of the default members of the workspace.
- The records of the timing run and of the stage dumps (`av1_perf_frame`, `av1_stage_dump`) are named
  in `rav1g.h` and defined in `dx/av1_perf.h`, as before: they are the instrumentation of the test
  programs, and the entropy decoder writes into them.

**`rav1g-dec` uses the interfaces and nothing else** (no `aom_codec_*`, no `rav1g::sys`): its task is
written once (`tools/rav1g-dec/src/library.rs`) against either interface. By default it uses the Rust
interface; with **`-capi`** it uses the functions of `rav1g.h` (device, settings, the output callbacks,
frames, switches, log), which is what the player will call. CI decodes the whole conformance set both
ways.

Checked before the push on the local decoder (wine, vkd3d, lavapipe): the 244 vectors through the Rust
interface and through `rav1g.h`, each plain and with flag sets (`-intrav2 -interfast -asyncclear -t 4
-slots 4`; `-gputimedetail -slots 3 -poisonbuf -t 4`, with `-capi` also `-interfast -asyncclear`), 244
of 244 every time; a refused creation (`-budget 5`).

Parts 1 and 2 on CI (run 43350624092, commit 43cbb24): all jobs green: `rav1g-dec` 251 of 251 on WARP
through the Rust interface and 251 of 251 through `rav1g.h` (`-capi`), the order check, 137 of 137 with
`-poisonmi` and with `-poisonbuf`, md5 and stage dumps equal to `warp_decoder`, the "MEMORY" lines equal,
251 of 251 with the program of the Linux build, the header check, and the app container probe of the
Linux build (99 functions of 30 DLLs, of `ntdll.dll` the two); `D3D12 DEVICE REMOVALS: 0` in every pass.

#### Part 3: the UWP test player on the Rust library

**The player uses the decoder through `rav1g.h` and nothing else** (`testing/player_common/decoder.cpp`,
`decoder.h`, `decoder_creator.cpp`): `rav1g_device_create` on its device and queue where it created the
pipeline cache, `Rav1gSettings` with its output callbacks and its budget callback where it filled
`aom_codec_dec_cfg_t`, `rav1g_decoder_decode` and `_drain`, the frame as `Rav1gFrame`, the switches as
`rav1g_set_*`. Every flag is where it was (md5 save and check, `-gputime` with its breakdowns, the budget
guard and `-noguard`, `-slots`, `-lowmem`, `-lowmemparts`, `-asyncclear`, `-intrav2`, `-interfast`,
`-dumpstages`, `-try10x3`, the layers, the reconfiguration in the middle of a stream), and the log lines
are the same but for these:

- **`LIBRARY <text>`**, new, once per launch before the pipeline states: what is behind `rav1g.h` in this
  package (`rav1g_version`). A timing log says which library it is of.
- **The host pool belongs to the decoder.** It was a `std::vector` of the player, freed at the next
  creation with the line `MEMORY app after the host pool was released`; now the decoder allocates it at
  its creation and frees it when it is destroyed, in front of `after the decoder was destroyed`. The line
  is gone; the `MEMORY` lines of the decoder itself are unchanged.
- A creation that fails logs `Failed to initialize decoder: decoder creation failed: <kind>: <the
  decoder's MEMORY line>` (the text of `rav1g_last_error`; one "decoder creation failed:" more than
  before).
- Gone from the player: the output paths that polled `aom_codec_get_frame` (compiled out since the
  callbacks came, `rav1g.h` has no such call). And `-try10x3` with an 8-bit stream no longer treats the
  8-bit frames as packed when it hashes or saves them (`Rav1gFrame::packed_10x3` is true for packed
  frames only; the image description of the C++ library said "packed" for the decoder, not the frame).

**Three packages of one run**, the same player code and the same package identity (`Av1GpuTestPlayer`,
so LocalState carries over), to be timed against each other on the console:

| Artifact | Version | Behind `rav1g.h` | `LIBRARY` line |
| --- | --- | --- | --- |
| `rav1g-testplayer-x64-<run id>` | `0.2.<run number>.0` | the C++ library of the solution (`libav1`, the host of `libav1/dx`), through `testing/player_common/rav1g_libav1.cpp`: the reference | `libav1, the C++ host (the reference build), behind rav1g.h` |
| `rav1g-testplayer-rust-msvc-x64-<run id>` | `0.2.<run number>.2` | the Rust library as a static library; the C of the entropy decoder compiled by MSVC with `/GL`, and by the player's link with `/LTCG:incremental` together with the player | `rav1g 0.4.0-dev, the Rust host; entropy decoder: MSVC, /GL, DLL runtime` |
| `rav1g-testplayer-rust-clang-x64-<run id>` | `0.2.<run number>.3` | the Rust library as `rav1g.dll` in the package; the C compiled by clang-cl (the runner's, 20.1.8) with full link time optimisation, linked with the Rust by `lld-link` | `rav1g 0.4.0-dev, the Rust host; entropy decoder: clang-cl, full LTO, DLL runtime` |

A higher revision installs over a lower one. Revision 1 is the uavsync package of the experiments input,
as before.

- **The reference package is the C++ library behind the same header.** `rav1g_libav1.cpp` has the
  functions of `rav1g.h` on `aom_codec_*` and `av1_*`: the calls the player made itself, in the same
  order. It is compiled into the player only when no Rust library is given, and goes with the C++ host.
  So the three packages differ in the library and in nothing of the player.
- **The static library** (`/p:Rav1gRustLib=<directory>` for `uwp_common.vcxproj` and
  `uwp_dx12_player.vcxproj`): built as in part 1 with MSVC, `rav1g.lib` without its import members for
  desktop DLLs, and linked as described there.
- **The clang build is a DLL** (`/p:Rav1gRustDll=<directory>`), a deviation from "the player links the
  static library". The C of clang with link time optimisation is LLVM bitcode, which `link.exe` cannot
  read. `lld-link` can, but it cannot link the player: tried in throwaway run 43355979785 with the
  clang build as a static library and the player's objects compiled without `/GL` (which `lld-link`
  cannot read either), `lld-link` 20.1.8 took the two options of a C++/CX link that write the Windows
  metadata of the program's classes for files (`could not open '/WINMD'`, `could not open
  '/WINMDFILE:...'`): it does not have them. So `lld-link` links the Rust and the C into
  `rav1g.dll` (`cargo rustc --crate-type cdylib`), with `WindowsApp.lib` first (the `LINK` variable,
  which `lld-link` reads in front of its arguments), `/APPCONTAINER`, the import libraries of the app
  runtime (the `store` directory of the toolset), and with nine functions of the C exported next to
  those of `rav1g.h`, which the player's stream readers call (`aom_uleb_decode`, `aom_read_obu_header`,
  `aom_img_*`, `aom_codec_error*`, `aom_codec_av1_dx`). The code of the tile threads is the same as in a
  static link: the C and the Rust host are one link unit, and the player calls into it once per temporal
  unit. The clang of the Windows runner (20.1.8) is not the clang of the Linux build that was measured
  on WARP; the console timing is of this one.
- **Checked for every package in the player job:** the bytecode of this run's shader headers is in the
  program (in `rav1g.dll` for the third: 93 of 97, the four without a pipeline state left out by the
  linker as in the C++ build), the Shader Model 6 test shaders are in the program, and the imports
  (`testing/uwp_imports/check_package.py`): the C++ program 267 functions of 37 DLLs; the program with
  the static Rust library 306 functions of 48 DLLs, of `ntdll.dll` the two; `rav1g.dll` 95 functions of
  29 DLLs, of `ntdll.dll` the two, and its program 285 functions of 36 DLLs (`rav1g.dll` among them).
  None imports from `kernel32.dll` or from the desktop runtime.
- **Not removed yet:** `libav1/dx/*.cpp`, `warp_decoder` and the `rust-equal` job stay until the Rust
  packages have been checked on the console; so does the host pool as it is.

Part 3 on CI (run 43354668049, commit 1394527): all 14 jobs green. The player job (5 min) has the three
packages, versions 0.2.113.0, 0.2.113.2 and 0.2.113.3, each with the checks above. `rav1g-dec` 251 of 251
on WARP through the Rust interface and 251 of 251 through `rav1g.h`, the order check, 137 of 137 with
`-poisonmi` and with `-poisonbuf`, md5 of every frame and the stage dumps of 7 streams equal to
`warp_decoder`, the "MEMORY" lines of the ten configurations equal, the timing smoke test, 251 of 251
with the program of the Linux build; `D3D12 DEVICE REMOVALS: 0` in every pass of the three decoders.
The throwaway runs of the player job on the way: 43351827977 (`QueryDosDeviceW` unresolved), 43352281782
(41 functions from `kernel32.dll` with `link.exe`), 43352944468 (`rav1g.dll` not allowed for its own
program), 43353543992 (green).

**First console result, and a fix (2026-11-12).** The package with the static Rust library (0.2.116.2)
starts and decodes with matching md5: the two imports from `ntdll.dll` load. The reference package
(0.2.116.0) did not work: `rav1g_libav1.cpp` wanted a command queue from the application, the player
gives the decoder its device and no queue (the decoder always made its own), so the launch had no
pipeline states; and the player then sat idle instead of ending the launch. Both are fixed: the
reference takes a device without a queue, as the Rust library does, and a launch that cannot create its
pipeline states says so and ends. Nothing of the Rust packages changed. That path had only been
compiled, so CI runs it now: **`warp_decoder -playersmoke <directory>`** runs the decoder code of the
player (`testing/player_common`: the task file, the creation with a device and no queue, the output
pool, the md5 check) through `rav1g.h` on the C++ library, on WARP, with four tasks (8-bit, 10-bit with
three slots, a stream that changes its size with `-r -lowmem`, two layers with `-gputime -asyncclear`);
each has to end with `MD5 is OK`, the log must have no error line, and the launch has to end (the
`conformance` job).

Two more fixes of the same day. The build of `warp_decoder` with the player's sources did not link (run
43361580570): the player's `decoder.cpp` and the library's `decoder.c` wrote the same object file; the
player's has a name of its own there now. And a bug of the player that the console found, in both
libraries and on `cpp` as well (fixed there, 8cd1c73, and merged): the memory a destroyed decoder leaves
charged to the app, which the budget guard counts as available to the next creation, was forgotten
behind every creation, also one that was refused, so the next, smaller decoder was refused too although
it would have fit. It is kept until a decoder exists.

#### Console results of step 5 (2026-11-12)

The packages: 0.2.117.0 (the C++ reference behind `rav1g.h`, run 43361580570, with the fix of the device
without a queue), 0.2.116.2 (the Rust library, C of MSVC) and 0.2.116.3 (the Rust library as `rav1g.dll`,
C of clang) of run 43356992112. App mode, no presentation.

- **All three start and say which library they have** (`LIBRARY` line). The two imports from
  `ntdll.dll` load on the console: the stable target stands, the nightly UWP target is not needed.
- **The md5 set**: 15 clips, 15 decoders in a row through the budget guard in one launch: 15 of 15 with
  matching md5 on each of the three packages.
- **Memory** (the same on all three): `-slots 3` refused as it should be (814.1 MiB needed, about 800
  left); `-lowmem -slots 3` decodes, md5 matching; `-lowmem -slots 4` refused (813.2 against about 799
  left); `-slots 4` on a 1080p clip and `-lowmem` on an 8-bit 4K clip decode, md5 matching. One wrong
  refusal, on all three and so the player's: the default configuration behind the refused creation was
  refused with 535 to 546 MiB left where the memory the decoder before had left would have made it fit;
  that is the bug of the memory credit above, fixed since. Not tested: a decode error between setup and
  submit (no stream that makes one).
- **Timing**, `-gputime`, the mean of two runs, milliseconds per frame; C++ reference / Rust with the C
  of MSVC / Rust with the C of clang:

| Clip | Timer | C++ | Rust, MSVC | Rust, clang |
| --- | --- | ---: | ---: | ---: |
| `j4k40` (4K 10-bit, 1 tile) | tile threads (entropy, wall) | 42.64 | 42.31 (-0.8 %) | 40.99 (-3.9 %) |
| | decode thread | 50.26 | 49.47 | 48.07 |
| | wall per output frame | 52.55 | 51.69 | 50.29 |
| | GPU busy | 18.55 | 18.45 | 18.45 |
| | record | 2.46 | 2.13 | 2.12 |
| `t40x1ld` (4K 10-bit, SVT-AV1 low delay, 1 tile) | tile threads (entropy) | 34.71 | 34.77 (+0.2 %) | 34.21 (-1.4 %) |
| | decode thread | 43.46 | 43.30 | 42.76 |
| | GPU busy | 12.07 | 12.05 | 12.05 |
| | record | 1.58 | 1.47 | 1.47 |
| `fg4k_300` (4K, 8 tile columns) | tile threads (entropy, sum) | 29.96 | 29.70 | 28.72 (-4.1 %) |
| | wall per output frame (GPU-bound, 18.7 busy) | 23.58 | 23.56 | 23.49 |
| `a1_8b4k_300` (4K 8-bit) | tile threads (entropy) | 10.18 | 10.19 | 10.03 |
| | GPU busy | 7.24 | 7.24 | 7.24 |

- **The Rust library with the C of MSVC is at the speed of the C++ library** on the console: the 3.7 %
  of the tile threads that the MSVC build was behind on the runners of CI ("Tile decode time at the end
  of step 4") do not show there (-0.8 % and +0.2 % at 4K).
- **The C of clang is 1.5 to 4 % faster in the tile threads** than either, on every clip.
- **The recording is 7 to 14 % faster in Rust** (2.13 against 2.46 ms on `j4k40`, 1.47 against 1.58 on
  `t40x1ld`), as on WARP. The GPU does the same work in the same time with all three.
- The gate of phase 1 is met: byte-identical output, and the speed of the C++ decoder or better.

**Decided on these results:** the default package of the player becomes the build with the C of clang
(the DLL), the static build with the C of MSVC stays as the alternative, and the C++ reference package
is built for one more round, until the fix of the memory credit is checked on the console; then the C++
sources leave the tree.

#### Review of the player and of `rav1g.h`, and decode errors (2026-11-12)

GPT 6.1 Sol reviewed the player's port to `rav1g.h`, the C++ library behind the header and the Rust
behind it, and found eleven things besides the two the console had found. All eleven hold against the
code and are fixed; those the player has on `cpp` as well were fixed there first (df73d8c) and merged.

| | Finding | Fix |
| --- | --- | --- |
| 1 | A readback buffer that cannot be allocated was handed out without memory; the md5 or file writer then read a null plane (`frame_outs.cpp`; `cpp` too) | the image request fails |
| 2 | The md5 check indexed past a reference that is shorter than the output, took a missing or empty reference for no error, and returned "no errors" for a task that ended with a decode error behind matching frames (`cpp` too) | all three are failures of the check |
| 3 | `-queue_size 0`, and 1 with presentation, wait for an image for ever (`cpp` too) | refused: at least 2, or 1 with `-nopresent` |
| 4 | Two threads waiting for the pipeline states of one device: the second could return while the workers still ran, because the first had taken the workers out and joined them without the lock (`host/compute.rs`) | the lock is held through the join; test with two waiters and a blocked worker |
| 5 | `std::thread::spawn` panics when the system gives no thread, and a panic in a function the C calls ends the process (`host/compute.rs`, `host/completion.rs`) | `spawn_thread` returns the error: a pipeline library with a failure, or the decoder's memory error raised by the C entry; test with a spawn that is made to fail |
| 6 | An exception of the output pool's allocation behind a successful creation left a decoder nothing released (`cpp` too) | the pool is constructed before the decoder is created |
| 7 | A decoder was reused for a task whose `-try10x3` or `-noguard` differs from what it was created with (`cpp` too) | both are part of what a decoder was created with |
| 8 | `-save_md5` with packed 10-bit output hashed the packed words, read past the row, and did not check against itself (`cpp` too) | it hashes the unpacked samples, as the check does |
| 9 | `rav1g_libav1.cpp` freed the pipeline states with the application's device handle while decoders still used them; `rav1g.h` says they live as long as a decoder | a decoder holds a reference of its device |
| 10 | A launch without a task file, or with an empty one, sat idle (`cpp` too) | it ends; CI runs that case |
| 11 | The reason of a failed creation was one buffer for the process, written without a lock: two creations on two threads could read each other's reason, and `rav1g_last_error` is filled from it (`host/log.rs`) | it is per thread; test with two creating threads |

**Decode errors.** A stream whose tile data is cut short fails behind the setup of its frame and before
its submission, which is the path that takes a pipeline slot back. The console had it right on all
three packages (the task ends, the next one is right). CI has it now, with streams it damages itself
(`testing/conformance/cut_tile.py`, `cut_tile_check.py`; [warp-decoder.md](warp-decoder.md),
"A decode error in the middle of a stream"), and the conformance set has a stream with eight tiles and
three key frames for it (`syn-tiles-10b-1080p.ivf`), its first with more than one tile.

- **`-continue_on_error`** (the player, and `rav1g-dec`): a decode call that fails does not end the
  task; the same decoder gets the next temporal units, as an application would do it. Nothing had to
  change in the decoder for it: the frame setup takes back what an unsubmitted frame holds. Measured on
  the local decoder with the eight-tile stream cut at temporal unit 5: two decode errors (unit 5, and
  unit 7, which predicts from the missing frame's state), 38 of 40 frames out, the 5 frames before the
  damage and all 24 from the key frame at unit 16 on with the reference md5.
- **`rav1g-dec -keep_going`**: a task that ended with a decode error is followed by the next task in
  the same process, for these checks.

On CI (run 43366744476, commit c70c031; `cpp` df73d8c in run 43365079589): all jobs green. 252 of 252
streams in every pass of the three decoders (the set has the eight-tile stream now), 0 device removals.
The decode error checks on WARP give what the local decoder gave, with `rav1g-dec` through the Rust
interface, through `rav1g.h`, and with the player's decoder code on the C++ library: the one-tile
vector fails with `Failed to decode tile data` behind 1 right frame, the eight-tile stream with
`Truncated packet or corrupt tile size` behind 5; the stream behind each is right; with
`-continue_on_error` 38 of 40 frames come out of the eight-tile stream (2 decode errors), the 5 before
the damage and the 24 from the next key frame on right, and the appended whole stream is right behind
6 decode errors of the vector. The three new unit tests run in the `rust` job. The packages of the run
are 0.2.121.0, 0.2.121.2 and 0.2.121.3.

**What was asked of the console test** (the parent's, for the record): first whether the two Rust
packages start at all (the two imports from `ntdll.dll`; the `LIBRARY` line is the first sign of life of
the library), then the md5 set with each, then `-gputime` on the 2160p clips, the three packages one
after the other with the same tasks: the tile threads (`entropy_sum`) and the decode thread first.

### Phase 1 complete: the C++ host leaves `main` (2026-11-13)

The console had confirmed step 5 (the md5 set 15 of 15 with every package, the Rust library at the speed
of the C++ one or faster, the fix of the memory credit, decode errors ending their tasks cleanly, and
`-continue_on_error` on package 0.2.121.3: the frames before a cut and all frames of an appended
undamaged stream are those of the reference, no hangs). So the C++ of the decoder was removed from this
branch, in two commits (2a15694, 27fe25d) and a third for the first part of the clean-up (f7aafaa).

**Removed** (23 files, 13,576 lines):

| What | Files | Lines |
| --- | --- | ---: |
| The D3D12 host: `libav1/dx/av1_core.cpp`, `prediction.cpp`, `loopfilters.cpp`, `av1_compute.cpp`, `av1_memory.cpp`, `av1_thread.cpp`, `transform.cpp`, `vp9dx_linear_allocator.cpp` | 8 | 6,797 |
| The headers only they used: `libav1/dx/av1_compute.h`, `av1_memory.h`, `av1_thread.h`, `types.h`, `vp9dx_linear_allocator.h`, and `libav1/d3dx12.h` | 6 | 2,513 |
| The MSBuild library project: `libav1/build/libav1.vcxproj` and its filters | 2 | 1,934 |
| `testing/warp_decoder`: the desktop program on that library, its project, its source list and the script that wrote it | 6 | 1,974 |
| `testing/player_common/rav1g_libav1.cpp`: `rav1g.h` on the C++ library | 1 | 358 |

With them went the reference package of the player, the `conformance` job as it was, the check that
`libav1_sources.props` matches the project, and the two unit tests that held Rust tables against the text
of `av1_compute.h` and `av1_compute.cpp`.

**Kept in `libav1/dx`:** `av1_core.h` and `av1_perf.h` (C: the functions between the parser and the host
and the switches and records of the applications; the parser, the bindings and the test programs include
them), `intra_v2_sched.h` (the C++ model of the schedule of `intra_v2.hlsl` that the intra check runs the
shader with; the decoder's schedule is `host/intra_v2.rs`, ported from it), and the shaders.

**What read the removed files reads something else:**

- `crates/rav1g-sys/c_sources.txt` lists the 71 C files and the 7 compiled at `/O2`; `build.rs` read
  them from `libav1_sources.props`. The same files with the same settings. (The list and the files
  left `main` on 2026-11-14: docs/phase2-rav1d.md, "The libaom sources leave `main`".)
- `testing/shader_cache/shaders.py` takes every `.hlsl` file of `libav1/dx/shaders` as a shader and
  builds `intra_main` and `intra_main_hbd` with `/Od`, which is what the `FxCompile` items of the project
  said (checked: the same 97 names and flags). The keys of the shader cache, and so the bytecode, did
  not change: `rust-equal` finds the 97 shaders of this branch and of `cpp` the same.
- `testing/intra_check/run.sh` writes the table of the intra modes and the masks of the neighbours a
  mode reads from the Rust host (`host/tables.rs`, `host/blocks.rs`) instead of from the C++.
- The tables that came from `av1_compute.h` and `av1_compute.cpp` (`OBMC_MASK`, the `INTER_BLOCK_*`
  tables, `INTRA_MODE_SHADER_PARAMS`, `GAUSSIAN_SEQUENCE`) have their only copy in `host/tables.rs`.
- The solution has the player and `uwp_common`; the player project links the Rust library that
  `/p:Rav1gRustDll` or `/p:Rav1gRustLib` names and stops with a message without one.

**The equality reference** is `warp_decoder` of branch `cpp` at the pinned commit df73d8c
([Equality reference](#equality-reference)); it replaces the `warp_decoder` of the same commit.

**The player's code on the Rust library in CI.** `warp_decoder -playersmoke` ran the decoder code of the
test player on the C++ library only. That code (`testing/player_common`) is compiled into `rav1g-dec` now
and `rav1g-dec -playersmoke <directory>` runs it through the functions of `rav1g.h` that the `rav1g`
crate has: the files and functions of the packages, on WARP, with nothing of the C++ host
([warp-decoder.md](warp-decoder.md#the-test-players-decoder-code)). `testing/conformance/player_smoke.py`
has the four tasks and the launch without a task file, `cut_tile_check.py --player-smoke` the decode
errors and `-continue_on_error`. Two addresses of temporaries in `frame_outs.cpp`, an extension of MSVC
that clang refuses, are named variables, so the build on Linux compiles the player's code as well.

**Packages.** Two per run ([test-player.md](test-player.md#the-packages-of-a-run)):
`rav1g-testplayer-x64-<run>`, version `0.2.<run>.0`, is the default: the Rust library as `rav1g.dll`
with the C compiled by clang-cl with full link time optimisation
(`testing/uwp_dx12_player/build_rav1g_dll.ps1`). `rav1g-testplayer-msvc-x64-<run>`, `0.2.<run>.2`, is the
static build with the C of MSVC. Revision 1 stays the uavsync package of the `experiments` input: it was
not a thing of the C++ host (a shader variant), and is now the default build with the uavsync shader
headers and the `uavsync` feature of the crates. The check of the imports runs on each.

**The jobs of a push now:** `player` (the two packages), `conformance-streams`, `rust` (`rav1g-dec` with
MSVC: the set through the Rust interface, through `rav1g.h` and with `-interfast`, the player's decoder
code, the decode errors, the order check, `-poisonmi`, `-poisonbuf`, the timing smoke test, the stage
dumps, the MEMORY lines, the Shader Model 6 test; with the `experiments` input the experiment flags, the
whole set with poisoned buffers and a build with the uavsync shaders), `cpp-reference`, `rust-equal`,
`shader-headers`, `rust-cross`, `rust-cross-run` (the set and the player's decoder code with the program
built on Linux), and the host checks of the shaders. The `-interfast` pass of the whole set, which ran
with `warp_decoder` only, runs with `rav1g-dec` on every push. (Since 2026-11-13 `rust` is the build,
and its checks are in jobs behind it that run side by side: `rust-conformance`, `rust-parser-c`,
`rust-switches`, `rust-parsers-equal`; `rust-cross-run` is two jobs.
[warp-decoder.md](warp-decoder.md#the-jobs-of-a-push).)

**On CI** (run 43371188041, commit 27fe25d, all 14 jobs green at the first attempt):

- 252 of 252 streams with `rav1g-dec` of the MSVC build through the Rust interface, through `rav1g.h`
  and with `-interfast`, and with the program built on Linux; 137 of 137 with `-poisonmi` and with
  `-poisonbuf`; the order check; `D3D12 DEVICE REMOVALS: 0` in every pass.
- Equality with the C++ decoder of `cpp` at df73d8c: the 97 shaders are the same; the md5 of every
  output frame is equal for 252 of 252 streams (1,045 frames); the stage dumps are equal for the 7
  dumped streams; the MEMORY lines are the same in all 10 cases.
- The player's decoder code on the Rust library, MSVC build and Linux build: 4 of 4 tasks `MD5 is OK`,
  the launch ended, also without a task file (`LIBRARY rav1g 0.4.0-dev, the Rust host; entropy decoder:
  MSVC, /GL, static runtime`). The decode errors with it: the tasks of the two cut streams end with
  their errors and the stream behind each is right; with `-continue_on_error` the frames before the
  damage and from the next key frame on are right.
- The packages 0.2.122.0 (`rav1g.dll` and the player: every import from an allowed DLL) and 0.2.122.2.

**The host-pool clean-up, first part** (f7aafaa). The host kept 41 functions of the step-by-step port
as exported C functions (`#[no_mangle] extern "C" rav1g_*`) that only Rust calls; they were symbols of
`rav1g.lib` and exports of `rav1g.dll` next to the functions of `rav1g.h`. 30 are plain `pub(crate)`
functions now, 11 had no caller left and are removed (two helpers and nine queue functions). What C
calls stays exported: the `av1_*` functions of `dx/av1_core.h` and `dx/av1_perf.h` and the `rav1g_*`
parts of `host_entry.c`. No layout changed, so the host pool and the MEMORY lines are as they were and
the comparison with the C++ decoder still holds line for line. `rav1g.dll` is 12 KiB smaller
(3,670,528 bytes). On CI (run 43372543824, commit f7aafaa): all 14 jobs green; against the C++ decoder
again 252 of 252 streams and 1,045 frames with equal md5, 7 of 7 stage dumps equal, the MEMORY lines the
same in all 10 cases; the player's decoder code 4 of 4 in both builds; 0 device removals; the packages
0.2.123.0 (`rav1g.dll` and the player) and 0.2.123.2, every import from an allowed DLL.

**With the `experiments` input** (run 43373753754, commit 38e5838, all jobs green): the uavsync package
0.2.124.1 builds on the Rust library (`rav1g.dll` from the uavsync shader headers, its bytecode in the
DLL, every import allowed), next to 0.2.124.0 and 0.2.124.2; `rav1g-dec` decodes the whole set with
`-lfhsplit 1`, `-lfhsplit 2`, `-intraedgefix`, `-poisonmi`, `-poisonbuf`, `-poisonbuf -interfast` and
`-poisonbuf -intrav2`, and once more built with the uavsync shaders (`SHADERS uavsync`), each time with
the results of `expected.txt`. These passes ran with `warp_decoder` before.

**The program built on Linux** (8dde74a, run 43376471477): `rust-cross-run` decoded the set and ran the player's
decoder code; it now also runs the decode errors in cut streams, the order check, the parts of the set
with `-poisonmi` and `-poisonbuf` and the whole set with `-interfast`, so the build whose C is compiled
by clang, as in the default package, has the checks of the MSVC build. All 14 jobs green; with that
program: 252 of 252, the player's decoder code 4 of 4, the decode errors as with the MSVC build, 5 of 5
sequences of the order check, 137 of 137 with `-poisonmi` and with `-poisonbuf`, 252 of 252 with
`-interfast`, 0 device removals. The packages of this run, the last that changed anything a build reads,
are 0.2.125.0 (`rav1g-testplayer-x64-43376471477`, the default) and 0.2.125.2
(`rav1g-testplayer-msvc-x64-43376471477`). **These are the packages for the console.**

**On the console** (2026-11-13): both packages install over the step-5 packages and log their `LIBRARY`
line (`clang-cl, full LTO, DLL runtime` for `.0`, `MSVC, /GL, DLL runtime` for `.2`). The md5 set, 15
streams in one launch through the budget guard, is 15 of 15 on each, with no error line. `-gputime`, one
run each, ms per output frame, `.0` / `.2`: `j4k40` wall 49.4 / 50.6, decode thread 47.4 / 48.5, parser
40.5 / 41.9, GPU busy 18.4 / 18.4; `t40x1ld` wall 44.5 / 44.9, parser 34.1 / 34.4, GPU 12.1; `fg4k_300` wall
23.6 / 23.6 (GPU-bound); `a1_8b4k_300` wall 18.5 / 18.9. Within a run or two of the step-5 figures above,
the clang build ahead.

**Open after phase 1** (the first and the fourth item are done, see
[The host pool and the queues](#the-host-pool-and-the-queues-2026-11-13)):

- **The switch from FXC to DXC** ([Requirements](#requirements)), and with it `crates/rav1g-shaders` and
  the end of the equality reference.
- **crates.io.** Nothing is published; the crates are `publish = false`.
- Phase 2: [phase2-rav1d.md](phase2-rav1d.md).

### The host pool and the queues (2026-11-13)

The rest of the host-pool clean-up that phase 1 left open, in two commits: 63bac01 (the decoder as
its own allocation, the queues, the allocator) and d260e88 (the memory check).

**What changed.**

- **The decoder is its own allocation.** `Av1Core` lay in the host pool with the size and the layout of
  the C++ struct (67,384 bytes), behind its allocator (7,296 bytes). Nothing C reads it: `dx/av1_core.h`
  declares `struct Av1Core` and the entropy decoder holds a pointer it never looks behind. It is now
  allocated by the host (`Av1Core::new`, `host/types.rs`), with whatever layout the compiler gives it
  and without the fields nothing read; the allocator is a Rust type (`memory::Allocator`) in an
  allocation of its own, because the decoder keeps pointers to its buffer descriptors. What the entropy decoder shares with the host (the frame buffer
  descriptions, the tile data, the mode info) is still C, bound in `rav1g-sys` and held against the C
  compiler by the layout tests there, which did not change.
- **The queues are Rust queues the decoder owns.** `thread::Queue<T>` is a `Mutex<VecDeque<T>>` with a
  `Condvar`: the items in the order they were pushed, a `get` that waits for one, a `push` that wakes
  one waiting thread and never waits itself, as the ring of 100 pointers behind a critical section
  did. Each is created with room for the pool its items come from, so a push allocates nothing. The
  six of them: the free slots, the free output contexts, the free work items, the frames in flight for
  the completion thread (null ends it), the free output images, the finished frames of an application
  without a callback. The pool of frame buffers is `thread::FramePool`, whose lock still guards the
  reference count of every frame buffer, so the frame setup and the completion thread take it around
  their counting as they took the critical section. The lock of a frame's second slot is a std
  `Mutex`. No critical section and no condition variable of Windows is left in the host; std's are
  built on `WaitOnAddress`, which the library imported already (the import checks did not change).
- **The inter breakdown and the tile counters** of the timing run (`-gputimedetail`) are Rust
  allocations (`Option<Box<..>>`, a `Vec` that keeps its memory from frame to frame) and go with the
  decoder; the `malloc` and `free` of the C runtime are gone from the host.
- **Names.** The queue and allocator functions are methods (`Queue::push`, `Allocator::create_buffer`,
  `FramePool::release`); the other plain functions that still had names of the port lost the prefix
  (`idct_run`, `prediction_run_all`, `output_image`, ...), and `poison_constants`, which only Rust
  calls, is no longer exported. The `rav1g_*` names that are left are the functions of `rav1g.h` and
  the parts of `host_entry.c`, which C calls.

**The host pool, before and after.** The pool holds what the entropy decoder is given: the private
data of the codec interface, its state and buffer pool, the contexts, the motion vectors and segment
maps of the frame buffers, the tiles of the slots. It is smaller by the two structs that left it,
74,688 bytes with their rounding, in every configuration; the decoder and its allocator are 69,248
bytes on the heap (the two structs and the storage of the queues).

| Decoder | Host pool in use before | after | The decoder itself |
| --- | ---: | ---: | ---: |
| 3840x2176 8-bit, 2 slots | 19,876,064 | 19,801,376 | 69,248 |
| 4096x2176 10-bit, 2 slots | 21,090,016 | 21,015,328 | 69,248 |
| 1920x1152 10-bit, 3 slots | 7,057,984 | 6,983,296 | 69,248 |
| 1920x1152 10-bit, 2 slots | 6,500,704 | 6,426,016 | 69,248 |
| 1280x768 8-bit, 2 slots | 3,821,344 | 3,746,656 | 69,248 |

**The memory query and the budget guard.**

- `av1_codec_query_memory_requirements` (C, internal) gives the pool, which is what `Decoder::new`
  allocates for it. The query of the interfaces, `Settings::memory_requirements` and
  `rav1g_memory_requirements`, reports all host memory of a decoder as `host_size`: the pool and the
  decoder itself.
- The guard compares the device buffers the creation is about to allocate, and the margin of 48 MiB,
  with what the application says it has left; that did not change, and it stays honest: the pool
  (allocated by `Decoder::new`) and the decoder (allocated first thing in the creation) both exist
  before the callback is asked, so the application's answer already has them. What the decoder
  allocates behind the guard is its device buffers, which are counted, and its D3D12 objects (command
  allocators, the list, fences), threads and the palette buffers (guarded on their own), as before.
  The entropy decoder allocates nothing on the heap ([test-player.md](test-player.md#memory-after-a-decoder-is-destroyed)).
- A new line says what the host memory is, for a created decoder and for one whose creation failed:
  `MEMORY decoder created host memory: host pool 19805536 bytes (18.9 MiB) for the entropy decoder,
  19801376 of them in use; the decoder itself 69248 bytes (0.1 MiB) on the heap, not in the pool; both
  allocated before the budget is asked`. The player's `MEMORY decoder size` line and the `TASK` line of
  `rav1g-dec` say `host memory` where they said `host pool`.

**The comparison with the C++ decoder.** `memory_lines.py` leaves the host pool out: the two numbers
of `host pool N of N bytes (N MiB) in use` in the `decoder created` line are made equal (it left out
the pool's total before, which depends on where the program's allocator puts the pool), and the new
line, which the C++ decoder does not write, is dropped. Why: the pool is smaller in the Rust decoder
by design, as above. Everything else is compared as before, line for line: the device buffers
(number, bytes, by type, per slot, the largest), the frame buffers, the options, the budget decision,
the steps of the release. With that mask the lines of the build before this change and of the build
after it are the same in all ten cases (run 43384492217).

**Speed.** The CPU timers of the build before (0cd1375) and after, both MSVC, the two programs
alternating on one runner, `-gputime -t 4`, on WARP (a CPU rasterizer that takes all four processors
while the tile threads decode, so the entropy timers move with it). Three runs on three runners;
median over the rounds, ms per frame; "p50" is the median frame of a run, "mean" its mean, which at
2160p is one frame of 100 to 190 ms and 14 small ones.

| 3840x2160 8-bit | Run 43387114817, 12 rounds: before | after | | Run 43389306016, 15 rounds: before | after | |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| `entropy_sum` p50 | 1.820 | 1.895 | +4.2 %, slower in 11 of 12 | 2.471 | 2.425 | -1.9 %, slower in 2 of 15 |
| `entropy_sum` mean | 5.970 | 6.123 | +2.6 %, slower in 5 of 12 | 9.283 | 9.420 | +1.5 %, slower in 6 of 15 |
| `record` | 0.055 | 0.053 | -2.7 % | 0.053 | 0.052 | -1.9 % |
| `rec_gen_blocks` / `rec_idct` / `rec_pred` | 0.036 / 0.010 / 0.013 | 0.036 / 0.009 / 0.013 | | | | |
| `rec_loopfilter` / `rec_cdef_lr` / `rec_borders` / `rec_copy` | 0.009 / 0.001 / 0.001 / 0.007 | 0.009 / 0.001 / 0.001 / 0.007 | | | | |
| `submit` | 0.322 | 0.324 | +0.6 % | 0.334 | 0.338 | +1.2 % |
| `memset` | 0.182 | 0.190 | +4.4 % | 0.246 | 0.248 | +0.8 % |
| `setup` without the wait for a slot | 0.187 | 0.194 | +4.0 % | 0.250 | 0.252 | +0.8 % |
| `frame` without its waits | 6.565 | 6.737 | +2.6 % | 9.946 | 10.087 | +1.4 % |

| | 1920x1080 10-bit, 8 rounds (43387114817): before | after | | 1280x720 8-bit, 8 rounds: before | after | |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| `entropy_sum` mean / p50 | 6.055 / 4.872 | 6.113 / 4.947 | +0.9 % / +1.5 % | 3.543 / 2.739 | 3.566 / 2.752 | +0.6 % / +0.5 % |
| `record` | 0.189 | 0.189 | 0 | 0.119 | 0.118 | -1.3 % |
| `submit` | 0.985 | 0.980 | -0.5 % | 0.960 | 0.962 | +0.2 % |
| `memset` | 0.050 | 0.052 | +4.0 % | 0.028 | 0.028 | 0 |
| `frame` without its waits | 3.204 | 3.230 | +0.8 % | 2.378 | 2.389 | +0.5 % |

The recording, the submit and the frame setup are where they were. The entropy decode of the 2160p
stream differs by a few percent between the two programs, and the sign depends on the runner: after
the first of the two runs it looked like a slowdown of 4 % of the median frame (11 of 12 rounds), on
the next runner the new program was the faster one in 13 of 15. That second run also had three
variants of the new program, to find a cause: the entropy decoder's memory put back where it lay in
the pool before (74,688 bytes of padding in front), `Av1Core` with the declared field order
(`repr(C)`), and both. All three were within 2 % of the new program and on the same side of the old
one (median frame 2.412, 2.381, 2.409 ms against 2.425 and 2.471). `memset`, a clear the change does
not touch, moved by as much as the entropy timer in the first run. So nothing the change does is
measurable here; the queues are not on the path of a block (a tile thread takes a queue only when
its frame needs a second slot, once a frame at most). The first run of the three (43384492217, 4
rounds at 2160p) is not in the table: its 2160p means spread from 10 to 16 ms within one program.
One timer is higher in two of the three runs, `notify` (+3 to +9 %): the time of the application's
frame callback, here the md5 of the frame in `rav1g-dec`, code this change does not touch either.
**The console decides**: `-gputime` on the 4K clips against packages 0.2.125.

**The memory check** ([warp-decoder.md](warp-decoder.md#memory-check)) is new with this change and
runs on every push with both builds of `rav1g-dec`: decoders of six configurations created, used and
released eight times over in one process, with the video memory of the adapter and the private bytes
of the process after every release, and the player's decoder code with a model of an app's memory
limit, where a refused creation must not cost the next decoder its credit.

**On CI** (run 43393650551, commit d260e88, all 14 jobs green at the first attempt):

- 252 of 252 streams with `rav1g-dec` of the MSVC build through the Rust interface, through `rav1g.h`
  and with `-interfast`, and with the program built on Linux, also with `-interfast`; 137 of 137 with
  `-poisonmi` and with `-poisonbuf`, with both programs; the order check, the decode errors in cut
  streams and the player's decoder code (4 of 4 tasks `MD5 is OK`) with both; `D3D12 DEVICE REMOVALS: 0`
  in every pass.
- Equality with the C++ decoder of `cpp` at df73d8c: the 97 shaders are the same; the md5 of every
  output frame is equal for 252 of 252 streams (1,045 frames); the stage dumps are equal for the 7
  dumped streams; the MEMORY lines, without the host pool, are the same in all 10 cases.
- The memory check, MSVC build: 40 decoders md5 pass, 8 creations refused and no other; video memory
  0 bytes after every release; the floor of the private bytes at most 12.2 MiB above iteration 4
  (tolerance 40); the releases at most 13.6 MiB above the highest of iterations 1 to 4 (tolerance 96);
  the credit sequence 2 refused, 3 accepted and `MD5 is OK`. The build of Linux: 0 bytes, 4.7 MiB and
  25.8 MiB, the same decisions.
- The packages 0.2.130.0 (`rav1g.dll`, 3,674,112 bytes, and the player) and 0.2.130.2: every import
  from an allowed DLL.

Before that, on a throwaway branch with a cut-down workflow (runs 43384492217, 43387114817,
43389306016, 43392151836): the two builds side by side for the timers above, the measurements the
tolerances of the memory check come from, and that check with three builds that have a known defect,
each of which fails it.

**For the console:** the packages of run 43393650551, `rav1g-testplayer-x64-43393650551` (0.2.130.0,
the default) and `rav1g-testplayer-msvc-x64-43393650551` (0.2.130.2). What
looks different in their logs: `host memory` where the `MEMORY decoder size` line said `host pool`
(the number is the pool and the decoder together); the two numbers of `host pool N of N bytes` in
`MEMORY decoder created`, 74,688 bytes lower than in 0.2.125 for the same configuration; and the new
line `MEMORY decoder created host memory: ...` behind `MEMORY decoder created options`. Every other
MEMORY line has the numbers it had.

**On the console** (2026-11-13; 0.2.130.0 and 0.2.130.2 of that run, and 0.2.131.0, the default package
of run 43422691674 with the same code): the md5 set is 15 of 15 on 0.2.130.2 and twice on 0.2.131.0. The
memory batch gives 4 of 4 md5 with the refusals it should have (`-slots 3`, and `-lowmem -slots 4`) on
both 0.2.130 packages, and the credit is kept. 30 decoders created and destroyed in a row (4K 10-bit,
1080p, 4K 8-bit) are clean on 0.2.130.2, 60 on 0.2.131.0. The line `MEMORY decoder created host memory`
is as described above: the pool 74,688 bytes lower, the decoder 69,248 bytes on the heap. `-gputime` is
what it was with 0.2.125: `j4k40` parser 40.3 ms a frame with the C of clang and 40.8 ms with the C of
MSVC, GPU 18.4 ms; `t40x1ld` 34 to 35 ms. One run of 0.2.130.0 stopped in the middle of a clip with
"Decoding process was terminated by user": the player's window had lost the focus on the console
(someone used it), which is not a defect of the decoder. A follow-up for later: the player logs none of
the Suspending, VisibilityChanged and Closed events; a log line for each would make that case plain.

## Own types, no libaom headers

Started 2026-11-14. The decoder compiles no C of libaom, but its build still reads libaom's headers:
`crates/rav1g-sys/build.rs` runs bindgen over `wrapper.h` (`aom/aom_codec.h`, `aom/aom_decoder.h`,
`aom/aomdx.h`, `dx/av1_perf.h`), `shared.h` (`av1/common/blockd.h`) and `parser.h` (`dx/av1_core.h` and
seven headers of `av1/common`), and a C probe holds the result against the C compiler. That needs
libclang on every machine that builds the decoder and keeps 106 headers in the tree for the sake
of some 60 structs. The plan: the decoder gets Rust types of its own for all of it, bindgen and libclang
leave the build, and the headers are pruned to what the shader checks of CI compile. The output stays
byte-identical; `rav1g.h` does not change.

**Inventory** (the bindings of the Windows build against every name the Rust of `crates/rav1g`,
`crates/rav1g-parse` and `tools` uses; the bindings for Linux differ only in types of the C library,
which the decoder does not use):

| Bindings | Items written | Named by the Rust | With what those hold |
| --- | --- | --- | --- |
| root (`wrapper.h`) | 384 | 147 | 176: 107 constants, 14 structs, 21 functions |
| `shared` (`shared.h`) | 28 | 6 | 24: 9 structs and unions, 15 integer types |
| `parser` (`parser.h`) | 833 | 221 | 414: 170 constants, 114 structs and unions, 7 tables |

- 250 names are written twice or three times (`MB_MODE_INFO` in `shared` and in `parser`, the perf and
  stage dump types in the root and in `parser`), as separate Rust types with the same layout.
- The 21 functions are the test switches and the pipeline cache of `dx/av1_perf.h` and
  `aom/aom_decoder.h`. All are Rust functions of the host now (`#[unsafe(no_mangle)]`); the bindings only
  declare them for the callers in the same crate, which can call them by path.
- The 7 tables (`warped_filter`, `sgr_params`, ...) are `extern` declarations that nothing links: the
  host has the tables in Rust (`host/libaom.rs`, written by `crates/rav1g/build.rs` from the text of the
  C files).
- Of the structs of the host state the Rust names a small part of the fields: `AV1Decoder` 15 of 60
  (1,225,792 bytes as C), `AV1_COMMON` 47 of 138 (71,744 bytes), `MACROBLOCKD` 21 of 58 (15,776 bytes),
  `ThreadData` 6 of 26 (82,336 bytes), `SequenceHeader` 28 of 44, `RefCntBuffer` 15 of 22,
  `YV12_BUFFER_CONFIG` 23 of 29; `BufferPool` and `Av1ColorMapParam` are not used at all. Over all
  structs outside the two groups below about 480 fields go.
- Layouts that must stay as they are, because the bytes leave the Rust host:
  - what the shaders read: `MB_MODE_INFO` (224 bytes, `MB_MODE_INFO` of `dx/shaders/mode_info.h`) with
    `PALETTE_MODE_INFO`, `WarpedMotionParams` (also copied whole into the constants of the inter stage),
    `INTERINTER_COMPOUND_DATA`, `FILTER_INTRA_MODE_INFO` and `int_mv`; `tx_block_info_gpu` (16 bytes, one
    `uint4` of the IDCT shaders);
  - what both the sink of the parser and the host index: `av1_tile_data` (280 bytes; no shader reads it);
  - what the C interface hands out by layout: `av1_perf_frame`, `av1_perf_inter_detail`,
    `av1_stage_dump` and `av1_stage_dump_plane` (the callbacks of `rav1g.h` get them), and the structs
    between `decoder.rs` and the host that were the C interface of libaom (`aom_codec_dec_cfg_t`,
    `aom_image_t`, `av1_decoded_frame_buffer_t`, `av1_out_buffers_cb_t`);
  - `aom_film_grain_t`, which the host compares and copies as bytes.
- The other records of the GPU stages (prediction blocks, loop filter and restoration constants, the
  palette and film grain data) are structs of the host modules already and never were bindings. The
  restoration units (`RestorationUnitInfo`) are host state: the host writes the constants of the loop
  restoration shader from them field by field.

**Steps**, each a commit that is green in CI before the next:

1. The records shared with the shaders and the tile cursors: `crates/rav1g-sys/src/records.rs`,
   `#[repr(C)]` structs with the size, the alignment and every field offset as constant assertions, taken
   from the bindings. In this step the layout probe still holds them against the C compiler once more.
2. The host state (`AV1Decoder`, `AV1_COMMON`, `MACROBLOCKD`, `ThreadData`, the frame buffer
   descriptions, ...): Rust structs with the fields the decoder uses. No layout is kept.
3. Constants, enums, error codes and the perf, stage dump and switch types: Rust definitions with the
   same values; the constant assertions of `capi.rs` and `lib.rs` against `rav1g.h` stay. With this the
   last bindings are gone: bindgen, `wrapper.h`, `parser.h`, the layout probe and its C leave, and the
   tests that held Rust copies of tables and inline functions against the headers with them (a check
   outside of the build holds them since: `testing/tables_check`, below).
4. libclang leaves the CI jobs and the documentation.
5. The headers of libaom are pruned to what is still compiled or read: the shader checks of `testing/`,
   the tables `crates/rav1g/build.rs` reads, and what the shaders include.

`rav1g-sys` stays a crate: `rav1g-parse` needs the records and sits below `rav1g`, and the shader table
(the one C file that is left, with its link time optimisation and the `rav1g_c.lib` the UWP player
links) has its build script there.

**Done** (2026-11-14, commits 1369737, 8f773d9, 4cf5aaa and the two after it):

- `crates/rav1g-sys/src` is five modules of Rust, about 1,500 lines where the bindings were about 7,000
  generated ones: `records.rs` (the records the shaders read and the tile cursors, every size and offset
  asserted), `host.rs` (the state of the host), `bitstream.rs` (enums and limits), `api.rs` (error codes,
  configuration, image, output callbacks) and `perf.rs` (timing run, stage dumps, switches; the records
  that reach the callbacks of `rav1g.h` asserted). Everything is at the top level of the crate; the
  modules `parser` and `shared` are gone, and every type exists once.
- The records were held against the C compiler one last time in the commit that introduced them
  (clang-cl locally, MSVC and clang-cl in CI): the layout probe compared `records.rs` with the structs of
  `blockd.h` field by field. The tests that hold `MB_MODE_INFO` against `dx/shaders/mode_info.h` stay.
- The state of the host lost about 500 fields and every alignment the C asked for. `AV1Decoder`, of
  which the host keeps one for the decoder and one per frame in parse, was 1,225,792 bytes and is 10,656
  bytes. The unions of `YV12_BUFFER_CONFIG` are their array arms (`widths`, `strides`, `buffers`).
- The switches, the timing callback, the stage dumps and the pipeline cache are called by path
  (`crate::host::av1_set_cdef_v2`); they were reached through the declarations of the headers.
- Gone with bindgen: `wrapper.h`, `shared.h`, `parser.h`, the layout probe and its C, the table probe and
  the function probes (`rav1g_sys::c_table`, `rav1g_sys::probe`) with the four tests that held the Rust
  copies of 21 tables and 4 inline functions against the headers. Those copies are held against the
  headers again, outside of the decoder's build (`testing/tables_check`, below). 126 lines of
  `Cargo.lock` (bindgen and what it pulled in), and libclang in four CI jobs; the Linux build of
  `rav1g-parse-check` needs no C compiler.
- libaom's headers: 29 files (7,257 lines) removed, among them `dx/av1_core.h`, the entry points the
  entropy decoder called. What stays was found by compiling: the dependency lists gcc writes for every
  compile of the five shader checks and of `perf_stats_test`, the include closure of the sources under
  `testing/`, `tools/` and `crates/` (the readers of the test player and of `rav1g-dec` include a few
  headers of `aom` and `aom_ports`), and the files that are read as text (`crates/rav1g/build.rs`, the
  tests of `host/frame.rs` and `host/create.rs`, `testing/intra_check/run.sh`). No shader and no header
  the shaders include changed.
- Checked before every push: the Windows cross build, the md5 of the 244 AOM vectors with `rav1g-dec
  -hw` under wine on lavapipe (244 of 244 each time), `rav1g-parse-check` on Linux (244 of 244), the unit
  tests under wine; after the pruning the shader checks with their mutants, `sm6test` and
  `perf_stats_test`.
- On the console (test player 0.2.167, `a4f3530`): md5 15 of 15 in the default output and 15 of 15
  with P010, the D3D11 interop of the two 4K streams OK. No speed lost: the GPU stage sum of a 10-bit 4K
  stream is the same to 0.01 ms (18.86, 18.56, 19.43, 18.56 ms against 18.86, 18.56, 19.42, 18.55 for
  0.2.161); the decode call moves by about 1 % either way (0.15 ms faster on one 4K stream, 0.2 ms
  slower on the other), within what the CPU side varies between packages.

**The copies of tables and inline functions** (`testing/tables_check`, CI job `tables-check`). The host
has copies of 21 tables that are `static` in a header of libaom (`host/tables.rs`: block and transform
sizes, `ss_size_lookup` and its 4:2:0 column as a table of its own, the smooth weights, the weights of
the distance compound, the six tables of interpolation kernels, ...) and ports of four inline functions
(`host/blocks.rs`: `scale_chroma_bsize`, `av1_get_max_uv_txsize`, `is_interintra_pred`,
`av1_extract_interp_filter`). The tests that held them against the headers needed the C compiler in the
decoder's build and left with it. The check that holds them now is outside of that build, on Linux:

- `testing/tables_check/dump.c`, compiled by gcc against the headers of `libav1`, prints every table
  (name, type of a number, count, the numbers) and the result of the functions for a range of inputs:
  every block size for the first two (the second with every subsampling the block size has a plane
  block for), every block size with 25 modes and every pair of references from -1 to 7 for the third,
  every pair of four bits and four words with other bits set for the fourth. 22 tables and 45,180
  results.
- `tools/rav1g-tables` prints the same lines from the copies. They are the host's own files, compiled
  into the program by path through the module `rav1g-parse-check` has for the block lists; nothing of
  the host moved or changed. It depends on `rav1g-sys` alone and builds in seconds.
- `run.sh` compares the two texts; a line that differs fails. With `--mutate` it builds the program 18
  more times from a copy of the workspace, each with one number of a table or one detail of a function
  changed in the host's file, and every one has to be rejected.

No C is part of the decoder's build by this, and no libclang is needed: the C program is built by the
check and nowhere else, and no header that was removed had to come back.

```
sh testing/tables_check/run.sh            # the check
sh testing/tables_check/run.sh --mutate   # and 18 mutated copies of the host's files, which must all fail
```


## No C in the library (2026-11-19)

The last C file of the decoder library was `crates/rav1g-sys/shader_table.c`: 284 lines that included
the bytecode headers of the shader build (`dx/shaders/h/<name>.h`, a `const BYTE` array each, written by
`shaders.py` from DXC's output) and handed them to the Rust host as a table by name. `cc` compiled it
into `rav1g_c.lib`, with the link time optimisation that was chosen for the entropy decoder. It is
replaced by Rust:

- `testing/shader_cache/shaders.py build` keeps the file DXC wrote (`-Fo`) as it is:
  `<root>/dx/shaders/dxil/<name>.dxil`, and `dxil_od` for the `-Od` set of the shader-pick variant. No
  header is written any more. A cache entry holds that file (format 2: the first build after the change
  compiles every shader once), and `report.json` has its `bytecode_sha256` where it had
  `header_sha256`. `shaders.py verify` reads the files, holds each against its hash in the report and
  looks for it in the program, as it did with the arrays of the headers.
- `crates/rav1g-sys/shaders.txt` names the shaders of the table, in the order `shader_table.c` had.
  `build.rs` writes `shader_table.rs` into `OUT_DIR`: `SHADERS`, and `SHADERS_OD` with the feature
  `shader-pick`, one `include_bytes!` per shader. It checks every file first (a DXBC container of the
  length its header gives, with a DXIL part and the validator's hash) and stops with a message for a
  missing or incomplete `RAV1G_SHADER_DIR`, as before. `src/shaders.rs` includes the table;
  `host/compute.rs` reads it where it called `rav1g_shader_table` and `rav1g_shader_table_set`.
- `rav1g-sys` has no `cc` dependency, no `rav1g_c.lib`, no `RAV1G_C_LTO` and no `RAV1G_C_LIB_DIR`. An
  application that links the static library links `rav1g.lib` alone (the player project and
  `testing/uwp_imports/link_probe.sh` do). `tools/rav1g-dec` still compiles the C++ of the test player
  with `cc`, and has its own `RAV1G_C_LTO`.
- `rav1g_version()` says "entropy decoder: rav1d (Rust, assembly), DLL runtime" (or "static runtime")
  where it named the compiler of the C. `rav1g.h` and the ABI are unchanged.

**Byte identity.** `include_bytes!` embeds a file as it is, so nothing stands between DXC's output and
the library but a copy of the file. Three checks hold that: the test
`embedded_bytecode_is_the_file_of_the_shader_build` of `rav1g-sys` (the embedded bytes of every shader
of both sets against the length and hash the build script took from the files, and each a whole signed
container), `shaders.py verify` in CI on every program and package, and the comparison made for the
change: the same sources compiled by the same DXC (1.8, the Linux release) with `shaders.py` before and
after, 128 shaders of the default set and 128 of the set od, every array of the headers equal to its
`.dxil` file; and every DXBC container cut out of `rav1g.dll` and `rav1g-dec.exe` before and after
(cargo xwin builds), the same set in both: 123 in the default build, 239 in the shader-pick build. The
shader-pick programs had 246 before: seven shaders have the same bytes in both sets or as another
shader, and the linker now keeps one copy of each (the programs are 120 KB smaller).

**The two packages.** The default package (`.0`, `rav1g.dll` linked by lld-link) and the alternative
(`.2`, the static library linked by the player's link) were kept apart by what compiled the C: clang
with full link time optimisation, or MSVC with `/GL`. With no C in the library they differ only in the
link: a DLL of its own made by lld-link, or the library's objects in the program, linked by `link.exe`
with `/LTCG:incremental` (which finds no `/GL` objects in the library any more). clang-cl is still named to cargo
for the default package (`CC`), and compiles nothing of the library.

**The language bar** (`testing/language_bar/language_bar.py`) takes the shaders from the bytecode files
the dependency file of `rav1g-sys` names, and has no C: a language without files is not in the bar.

## Estimate

Steps 1-2: about a day. Step 3: two to three days. Step 4: one to two days. Step 5: one to two days.
About a working week to a Rust decoder that is md5-identical on WARP and the console, assuming no large
surprises in step 4.

## Decisions

1. The UWP test player stays C++ in phase 1 and links `rav1g.h`; it is test tooling.
2. `rav1g-dec` keeps the `-gputime` and `-dumpstages` diagnostics from step 1, through the same C entry
   points until step 4 moves them.
3. Minimum supported Rust version: the latest stable when step 1 lands, raised freely.

## Rust 1.100.0 (2026-11-16)

CI is not pinned and installs the latest stable: run 198 (bbce849) built and passed all its jobs with
rustc 1.100.0, and the local native crates (`rav1g-parse`, `rav1g-parse-check`, `rav1g-header`,
`rav1g-sys`) build without a warning on it; Cargo's new `unused_dependencies` lint finds nothing.
What the release notes (rust-lang/rust RELEASES.md, "Version 1.100.0") offer the decoder:

- **Profile-guided optimisation.** `-Cprofile-sample-use` (a profile sampled with `perf`) is new;
  instrumented PGO (`-Cprofile-generate` / `-Cprofile-use`) was stable before and was never tried
  here. The parse threads are 22 ms a 4K frame of rav1d (docs/phase2-rav1d.md), of which the Rust
  part (block and coefficient parsing, branchy code) is what PGO helps; `msac.asm` is assembly and
  does not change. An instrumented `rav1g-dec` run under wine on the local clips gives a profile of
  the same parse code the console runs (the parse does not depend on the GPU). Untried; the output
  cannot change (PGO changes code layout and inlining, not results). The first candidate of the list.
- **Custom allocators** (`std::alloc::Allocator`, `Vec::new_in`): the pools are D3D12 buffers handed
  out by index, not heap memory, so they do not apply. The one heap structure on the hot path, the
  block index list of a tile (`TilePieces::indexes`), is copied at the recording (0.14 MiB a frame);
  an allocator over the mapped buffer would save that copy, well under 0.1 ms. Not worth it.
- **`core::mem::DropGuard`**: tidier cleanup on the error paths of the creation (`create.rs`) and of
  the FFI; no speed or memory. Use when that code is touched.
- **Cargo dependency cooldowns and `[lints.cargo]`**: supply-chain hygiene for the few dependencies
  (`Cargo.lock` is committed); turn on when the manifests next change.
- Not relevant: the 32-bit x86 ABI change, ARM and WASM target changes, the new build-directory layout
  (no script here reads `target/*/deps`), the never type (CI passed).
