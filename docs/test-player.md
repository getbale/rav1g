# Test player

The test player is upstream's `uwp_dx12_player` (`testing/uwp_dx12_player`), built with
this repository's decoder changes. It decodes AV1 files listed in a plain-text args file,
logs timings, and can write or check one md5 per frame. It has been run on Xbox Series
consoles in UWP app mode; nothing in it is console-specific beyond the UWP packaging.

The player is C++ and uses the decoder through the functions of `crates/rav1g/include/rav1g.h`; the
decoder behind them is the Rust library of this branch ([rust-port.md](rust-port.md)). Much of this
document was written while the decoder's D3D12 host was C++: where a section names a C++ file of the
host (`libav1/dx/av1_core.cpp`, `prediction.cpp`, `loopfilters.cpp`, `types.h`, `av1_memory.h`, ...), that
file is in branch `cpp`, and the same code is in the module of `crates/rav1g/src/host` that names it as
its origin. The flags, the log lines and the numbers are those of both. In the same way `warp_decoder`
is the desktop program of the C++ decoder; on this branch that program is `rav1g-dec`
(`tools/rav1g-dec`), which takes the same flags and prints the same lines
([warp-decoder.md](warp-decoder.md)).

## What this repository changes in upstream

Forked from <https://aomedia.googlesource.com/av1-xbox-one> at
`b5c61563b48625c261a8d627cfa928896fd10b13`; upstream's history is kept. The changes since,
one commit each:

- **LocalState paths.** Only the UWP branch of `Decoders::GetAvailablePaths()` in
  `testing/player_common/decoder_creator.cpp` changes. Read and write paths both become
  `Windows::Storage::ApplicationData::Current->LocalFolder->Path`, converted with
  upstream's existing `pstos()` narrow-string helper. The x64 `uwp_common` project
  already compiles this file with `/ZW`, so no entry-point shim is needed.
- **`-gputime` and `-nopresent`**, two player flags for the timing run described under
  [Timing run](#timing-run--gputime-and--nopresent). They touch the test player
  (`testing/common`, `testing/player_common`) and the libav1 D3D12 host (`libav1/dx`,
  plus two timers in `libav1/av1/decoder/decodeframe.c`). No shader, no shader maths
  and no decoded output changes; without the flags the decoder runs as before.
- **Inter breakdown of the timing run**: `-gputimedetail` and `-gputimeisolate` add GPU
  timestamps inside the inter stage and work counters per kind of inter block; see
  [Inter prediction breakdown](#inter-prediction-breakdown--gputimedetail--gputimeisolate).
  `-gputimeisolate` also adds UAV barriers between the dispatches. No shader and no decoded
  output changes; without the flags the command list is what it was.
- **CDEF v2**: a second CDEF compute shader, `libav1/dx/shaders/cdef_filter_v2.hlsl`, and
  see [CDEF v2 run](#cdef-v2-run--cdefv2). It was the default from package 0.2.8.0; v2
  and the upstream shader `cdef_filter.hlsl` (`-cdefv1`) are retired now, and
  `cdef_filter_v3.hlsl` is the only CDEF. A host-side check of it against a scalar
  AV1 7.15 reference lives in `testing/cdef_check`, which is not part of the player build.
- **Intra v2**: a second intra prediction path (`intra_v2.hlsl` with its scheduler), bit-exact
  but slower than the frame-wide wavefront, retired in 0.8.0-alpha.3 with its flag `-intrav2`;
  see [Intra v2](#intra-v2-retired--intrav2). The intra dispatch counters it added to the
  `-gputime` output stay.
- **Intra optimisation A/B**: `-intraod`, which selected intra kernels built with DXC `-Od`, is
  retired. See [Intra optimisation A/B](#intra-optimisation-ab--intraod).
- **Intra prediction**: one shader for both bit depths, `intra_pred.hlsl` and `intra_pred_hbd.hlsl`,
  with a dispatch for each step of the wavefront. See [The intra shader](#the-intra-shader).
- **Pipeline slots and clears**: the number of frames the decoder keeps between CPU decode
  and GPU completion becomes a decoder creation parameter
  (`aom_codec_dec_cfg_t::frame_slots`, player flag `-slots`), and the per-frame clears of a
  slot left the decode thread: first to the GPU completion thread, then (package 0.2.146.0)
  away altogether; see
  [Pipeline slots and clears](#pipeline-slots-and-clears--slots--gpuclear--cpuclear--syncclear).
  The changes are in the host and the test player. No shader changes. Without the flags the
  decoder has two slots and clears no grid of a slot for a frame (the switches that cleared on
  the decode thread, as upstream does, on the completion thread or on the GPU, `-syncclear`,
  `-cpuclear` and `-gpuclear`, are retired). The same section covers
  the `MEMORY` log lines of a decoder creation (what was allocated, and which allocation
  failed) and the decoder's size, which the player takes from the stream (`-nofitsize`
  for the fixed 4096x2176 10-bit).
- **Decoder memory**: the decoder took 754.7 MiB of D3D12 buffers at 4096x2176 10-bit,
  most of a console app's 1 GiB. Two buffers per slot are now only created when they are
  needed (the palette buffer on the first frame that allows screen content tools, and the
  intra v2 buffer of the retired `-intrav2`), there are three more reductions
  (the shared back buffer, on by default, and two that the player flag `-lowmem` adds),
  the sequence header peek behind the decoder's size and `aom_codec_peek_stream_info`
  reads the header correctly (and the bit depth), and a decoder creation that does not
  fit the app's memory limit is refused
  (`MEMORY REFUSED`) instead of losing the D3D12 device. See
  [What the decoder takes](#what-the-decoder-takes), [`-lowmem`](#smaller-decoder--lowmem)
  and [Budget guard](#budget-guard-memory-refused). A host-side check of the peek lives in
  `testing/seq_header_check`.
- **Memory after a decoder is destroyed**: on the console about 350 MiB stayed charged to
  the app after a decoder that had decoded frames was destroyed, and the budget guard then
  refused every later decoder of the launch. The player and the decoder now log the app's
  memory at every step of a task and of the release (`MEMORY app <where>`,
  `MEMORY destroy <step>`), the player waits for the memory to come back before it creates
  the next decoder, and the guard does the same before it refuses; the guard's margin was
  also wrong (it refused the default decoder in a fresh launch) and is re-derived. See
  [Memory after a decoder is destroyed](#memory-after-a-decoder-is-destroyed).
- **Defaults** (package 0.2.8.0): what the console runs proved is what a task without
  flags runs: CDEF v2, a decoder sized for the stream, the shared back buffer. The old
  behaviour has opt-out flags. See [Defaults and opt-out flags](#defaults-and-opt-out-flags).
- **md5 references from dav1d**: `testing/md5ref/make_md5_ref.sh` writes a reference in
  the player's format with ffmpeg and libdav1d; see
  [md5 references from dav1d](#md5-references-from-dav1d).
- **Hidden frames** (package 0.2.9.0): a stream with frames that are decoded but not shown
  at once (alt-refs, shown later with `show_existing_frame`: what most encoders produce)
  stopped after its first frames, because every hidden frame held one of the player's
  output buffers. An output buffer is now taken only for a frame that is output, at the
  moment it is output; see [Hidden frames](#hidden-frames-show_existing_frame). The change
  is in `libav1/dx`; no shader changes, and nothing changes for a stream in which every
  frame is shown.
- **Global motion**: frames with global motion decoded wrongly on the console in upstream.
  The shader for `GLOBAL_GLOBALMV` blocks took the position of the reference that is not
  warped through `scale_value()` of `libav1/dx/shaders/inter_common.h`, which used double
  precision; the console returned 0 from it. `scale_value()` is integer arithmetic now,
  with the same results. A host-side check of the warp shaders against libaom's C code
  lives in `testing/warp_check`. See [Global motion](#global-motion). Only the twenty
  `inter_scale_*` shaders change: those for scaled references, and the one that predicts
  `GLOBAL_GLOBALMV` blocks, which runs only in frames with global motion.
- **Super-resolution**: a frame with superres and CDEF and without loop restoration was
  upscaled from the wrong width in upstream (the visible width of a buffer description that
  nothing had set for the frame). One assignment block in `av1_setup_frame()`; the shader
  is unchanged and has a host-side check against libaom, `testing/superres_check`. See
  [Super-resolution](#super-resolution).
- **Stage dumps**: `-dumpstages` writes the buffer behind every GPU stage of a frame, in the
  player and in `warp_decoder`, and `testing/stage_dump/stage_dump.py` compares two runs. See
  [Stage dumps](#stage-dumps--dumpstages). The decoded output does not change.
- **Inter fast path**: `-interfast` listed the inter blocks with one reference and the averaged
  compound blocks by the fraction of their motion vectors and predicted them with a copy or one
  filter pass where the vector needed no more. Not faster on the console; retired in
  0.8.0-alpha.3, see [Inter fast path](#inter-fast-path-retired--interfast).
- **Experiments**: a second package whose shaders sync all memory at every group sync, for the
  bugs that show on the console only (`-lfhsplit` and `-intraedgefix` are retired). See
  [Experiments](#experiments). Off by default; the output does not change.
- **Shader pick**: in the revision 4 package, `-shaderpick od=<list>,dxc=<list>` selects
  default or `-Od` DXIL per shader for compiler diagnostics.
  [Shader pick](#shader-pick--shaderpick-the-dxc-package)
- **Preparing the pipeline states**: `-prepare <list>` compiles only the named kinds of pipeline
  states at the launch (`8,10,sdr,pq,hlg,grain,superres,scaled,core`), the rest when a decoder needs
  them, or with `all` in the list behind those named; `-preparetest 1|2` is the test of that path.
  [Preparing the pipeline states](#preparing-the-pipeline-states--prepare--preparetest)
- **Layers, new sequences, references of different sizes**: of a temporal unit with spatial
  layers the frame of the highest layer is output (`-alllayers` for every layer's frame,
  `-oppoint <n>` for another operating point), a sequence that does not fit the decoder is
  reported with `AOM_CODEC_NEEDS_RECONFIGURE` and the player replaces the decoder, a warped
  block is clamped to its own reference and a scaled reference is never warped. See
  [Layers and new sequences](#layers-and-new-sequences) and
  [the warp check](#host-side-check-of-the-warp-shaders).
- **Shader cache of the workflow**: the CI builds take the bytecode headers of the shaders
  from one DXC call per shader and variant, cached by content. See [Shader cache of the workflow](#shader-cache-of-the-workflow).
- **Conformance run**: `rav1g-dec` (`tools/rav1g-dec`; `warp_decoder` in the C++ decoder) is
  the decoder as a desktop console program that decodes on the D3D12 WARP software adapter
  and writes or checks one md5 per output frame, and `testing/conformance` runs it in CI over
  AOM's decoder test vectors, cuts of open content and streams encoded in the job, against a
  list of the streams that are known to fail. See [warp-decoder.md](warp-decoder.md).
  `testing/md5ref/make_md5_ref.sh` hashes every frame at its own size.
- **The Rust library** (2026-11-12/13): the D3D12 host of the decoder is Rust, the player
  uses it through `rav1g.h`, and the C++ host is gone from this branch
  ([rust-port.md](rust-port.md)).

## Build

`.github/workflows/build.yml` runs on every push to `main` that touches more than docs, and
on demand. Its `player` job builds the Rust library of the Cargo workspace (`crates/rav1g` with its
interface for C and the C of the parser, for an app container and the DLL runtime) and then
`av1xbox.sln` (the player and `uwp_common`; the player uses the decoder through
`crates/rav1g/include/rav1g.h`) as Release x64 with MSBuild, the `v145` toolset and the
`10.0.26100.0` Windows SDK. The minimum Windows version is overridden to `10.0.17763.0`. The
decoder's compute shaders use DXC `cs_6_0`. MSBuild uses the SDK's DXC for the presentation
shaders (`vs_6_0` and `ps_6_0`). The frozen FXC player and decoder are on branch `fxc-sm5`. An appended
compiler option `/wd4996` suppresses the newer SDK's deprecated `GetDesktopDpi` diagnostic (promoted
to an error by upstream's `/sdl`), without changing the player source.

The solution has no decoder project: the player project links a library that was built before it,
named by one of two properties, and stops with a message when neither is given.

| Property | Library | How it is built |
| --- | --- | --- |
| `/p:Rav1gRustDll=<dir>` | `rav1g.dll` with its import library `rav1g.dll.lib`; the DLL is in the package next to the program | `testing/uwp_dx12_player/build_rav1g_dll.ps1 -Shaders <shader build> -Out <dir>`: `cargo rustc --crate-type cdylib`, linked by lld-link |
| `/p:Rav1gRustLib=<dir>` | `rav1g.lib`, linked statically | `cargo build -p rav1g --lib --features capi,app-container` with MSVC, then `testing/uwp_imports/prune_import_members.py` on `rav1g.lib`; the commands are in the workflow |

Both need `RAV1G_SHADER_DIR`, the directory with the bytecode of the shaders
(`testing/shader_cache/shaders.py build --dxc <dxc>`), and the DLL runtime
(`CARGO_ENCODED_RUSTFLAGS=-Ctarget-feature=-crt-static`, with `--cfg windows_slim_errors`); the
reasons for every part are in [rust-port.md](rust-port.md), step 5.

Before building, the workflow stamps the package identity: name `Av1GpuTestPlayer`,
publisher `CN=Bale Development` (kept from the builds made before this repository existed,
so updates keep the same package family and its LocalState), display name
**rav1g Test Player**, version `0.2.<run number>.<revision>`. A throwaway certificate is created per
run; the upstream committed temporary PFX is not used. Only the public `.cer` is exported.

```sh
gh workflow run build.yml --ref main
gh run list --workflow build.yml --limit 5
gh run watch <run-id> --exit-status
gh run download <run-id> --name rav1g-testplayer-x64-<run-id> --dir rav1g-testplayer
```

### The packages of a run

The packages share the player and package identity. The default and static-library packages
use the same DXC compute shaders. The other revisions are for memory, synchronization, and
shader compiler diagnostics.

| Artifact | Version | Library | Use |
| --- | --- | --- | --- |
| `rav1g-testplayer-x64-<run-id>` | `0.2.<run number>.0` | `rav1g.dll`: Rust, the C compiled by clang-cl with full link time optimisation, linked by lld-link | **the default: use this one** |
| `rav1g-testplayer-msvc-x64-<run-id>` | `0.2.<run number>.2` | linked statically: Rust, the C compiled by MSVC with `/GL` and by the player's link (`/LTCG:incremental`) | the alternative: one program without a DLL of its own; for a comparison of the two compilers |
| `rav1g-testplayer-uavsync-x64-<run-id>` | `0.2.<run number>.1` | the default build with the uavsync shaders | built with the `experiments` dispatch input. [Experiments](#experiments) |
| `rav1g-testplayer-dxc-x64-<run-id>` | `0.2.<run number>.4` | the shader-pick build with the default DXIL and alternate DXC `-Od` bytecode | compiler diagnostics with [`-shaderpick`](#shader-pick--shaderpick-the-dxc-package) |
| `rav1g-testplayer-hevcplayback-x64-<run-id>` | `0.2.<run number>.3` | the programs of the default package, byte for byte; the manifest declares the restricted capability `hevcPlayback` | only for the memory the console gives an app with that capability; see [The two memory pools](#the-two-memory-pools-memory-pools-hevcplayback) |

A higher revision installs over a lower one and keeps LocalState; the default package of a later
run installs over all of them. The log of a launch names its library in a `LIBRARY` line before the
pipeline states, including `shaders: DXC <version> cs_6_0`. Every artifact has the package,
the certificate, `SOURCES.txt`, licences, the build log and the DLL import report. The default
artifact has `rav1g.pdb` and the default DXIL listings. Revision 4 carries the DXIL listings
for both sets in `dxc-shaders/asm/`.

Which to use: the default. On the console (2026-11-12, [rust-port.md](rust-port.md), "Console
results of step 5") both decode the md5 set of 15 clips with matching md5; the build with the C of
MSVC is at the speed of the C++ decoder (-0.8 % and +0.2 % in the tile threads at 4K), the build
with the C of clang 1.5 to 4 % faster than either, and the command recording is 7 to 14 % faster in
Rust with both. The MSVC package is kept so that a difference between the two compilers of the C, in
speed or in behaviour, can be told from a difference in the decoder.

Up to run 121 the revisions meant something else: `.0` was a package with the C++ decoder behind
`rav1g.h` (the reference of the port, artifact `rav1g-testplayer-x64`), `.2` the Rust library with the
C of MSVC (`rav1g-testplayer-rust-msvc-x64`) and `.3` the Rust library as `rav1g.dll`
(`rav1g-testplayer-rust-clang-x64`), which is the default `.0` now. A package with the C++ decoder is
built by the workflow of branch `cpp`. Since 2026-11-14 `.3` is the `hevcPlayback` package of the table.

The artifact `rav1g-testplayer-x64-<run-id>` contains:

- `packages/`: the signed x64 sideload package (MSIX requested; legacy tooling may
  emit APPX), any emitted `Dependencies/x64/` framework packages and sideload helpers.
- `Av1GpuTestPlayer.cer`: this run's public signing certificate.
- `msbuild.log`: normal-verbosity build/package diagnostics, also uploaded on failure.
- `shader-survey/asm/` and `shader-survey/build.json`: DXC listings, compiler arguments, and
  header hashes. `SHADERS.txt` records the bytecode verification against the packaged DLL.
- `sm6test-shaders/`: DXC's listings of the Shader Model 6 test shaders and the report of
  their build; see [Shader Model 6 test](#shader-model-6-test--sm6test).
- `SOURCES.txt`: repository commit, fork point, run URL, toolset/SDK and the commits since
  the fork point.
- `licenses/`: the upstream license and patent notices.

A failed run can still upload diagnostics; only use a package from a successful run.

The run has more jobs. On Linux, `cdef-check`, `warp-check` and `intra-check` run the
host-side comparisons of the CDEF shaders, of the warp shaders with libaom and of the intra
paths, and `sync-check` runs every shader with group memory under an adversarial thread
schedule ([below](#host-side-check-of-the-thread-groups)); `intra-check` also runs the self-test of the timing summary, the sequence header
check and the self-test of the [Shader Model 6 test](#shader-model-6-test--sm6test)'s comparisons, and uploads its log as `rav1g-intra-check-<run-id>`. `conformance-streams` (Linux),
`rust` (Windows, the build) and the jobs behind it (`rust-conformance`,
`rust-switches`, `rust-clears`, `rust-frames`, `rust-dumps-equal`) are the conformance run: `rav1g-dec`, the decoder as a
desktop program, decodes AOM's test vectors and other streams on the WARP software adapter of the
runner and compares the md5 of every frame, and runs the decoder code of this player on the same
library (`rav1g-dec -playersmoke`); `rust-cross` builds the same program on Linux and
`rust-cross-run` and `rust-cross-run-switches` run it; `cpp-reference` and `rust-equal` hold its output against the C++ decoder of branch `cpp`.
See [warp-decoder.md](warp-decoder.md). The run is green only if all jobs pass.

### Host-side check of the thread groups

Upstream's shaders counted on the 64 threads of a thread group running in lockstep, which is
true on the console and nowhere else
([gpu-av1-decoder.md](gpu-av1-decoder.md#lockstep-reliance-portability-2026-11-11)). The
host checks therefore run a thread group the way D3D12 allows it to run
(`testing/common/group_sched.h`): between two group syncs every thread runs alone, from the
one to the other, in an order drawn anew every time; a plain `GroupMemoryBarrier()` does
nothing and is counted; and the group memory records, element by element, who read and wrote
it since the last group sync. A thread that reads what another thread wrote since then, or
changes what another read or wrote since then, is a race, reported with the shader and the
source line of both accesses, whatever order the threads were run in. A group sync that not
all threads of the group reach is an error, and so is a group that does not end.

The CDEF, intra, deblocking, restoration and warp checks fail on a race, a plain barrier or
a sync error as they do on a wrong frame. `testing/sync_check` covers other shaders with group
memory, including the cooperative transforms, inter prediction and shared film grain apply.
The shader sources are turned into C++ by
`testing/sync_check/to_cpp.py` (line numbers are kept), and run on generated input (constants,
block records and buffers shaped so that every path is taken and two groups never write the
same words). Every case runs twice with two thread orders and must write the same bytes. It
has no reference output: whether a picture is right is the business of the conformance run.

```sh
sh testing/sync_check/run.sh             # the check
sh testing/sync_check/run.sh --mutate    # and, for every group sync, a copy of its shader with
                                         # that sync turned into a plain barrier: all must be
                                         # rejected for a race
sh testing/sync_check/run.sh --shaders <dir>   # the shaders of another directory
```

In the original check, 53 of 58 shaders from rav1g 7ff22d5 failed.
The current mutation run reports

```text
sync_check: 49 shaders, 11834 thread groups: no race in group memory, every group sync reached by all threads,
no plain group memory barrier, output independent of the thread order
sync_check: 93 mutants, each with one group sync turned into a plain barrier: 91 rejected for a race, 0 because they did not end, 2 pass as listed (group syncs of upstream that order nothing)
```

No run can hang: the scheduler ends a thread group that makes more group syncs, or a thread
that makes more group memory accesses between two, than any shader comes near (a shader with
a race can take a loop bound from garbage), every run of a check has a timeout, and an
interrupted script ends its processes and removes its files.

## Install with Device Portal

1. Put the console in Developer Mode, open its Windows Device Portal, and use the
   Apps installation page to add the downloaded `.msix` (or `.appx`/bundle if emitted).
2. Supply `Av1GpuTestPlayer.cer` as the certificate and every required x64 framework
   package from the emitted `Dependencies/x64/` directory. Do not select another
   architecture's dependencies. If no dependencies were emitted, inspect the package
   dependencies/build log rather than assuming all required frameworks are installed.
3. Install **rav1g Test Player**, keep its Dev Home app type set to **App**, not Game,
   and launch it once to initialize LocalState.
4. Stop the player before editing its inputs. A new workflow run uses a new throwaway
   certificate; if an update is rejected because signing trust changed, remove the old
   package and install the new package/certificate. Back up its LocalState files before
   uninstalling.

The workflow never deploys to, launches on, or benchmarks a console.

## Inputs and logs in LocalState

Use Device Portal's file explorer, choose **LocalAppData** as the known folder, and
select the installed `Av1GpuTestPlayer` package. Under its **LocalState** folder,
create `args/` and `streams/`, upload your local test streams, and write a plain-text
`LocalState\args\args_av1.txt`. No stream or server location is embedded in the build.

The log has one `LIFECYCLE ...` line for every lifecycle event of the app (`Activated`,
`Suspending`, `Resuming`, `VisibilityChanged: the window is visible` or `not visible`, `window
Closed`), and `LIFECYCLE the window is not visible: the decode is stopped and the app ends` when
the player ends its task list for that reason. A decode that stops with `Decoding process was
terminated by user` right behind such a line was stopped by the window losing the screen (another
app in front, the system UI, the console going to sleep), not by a decode error.

Each non-comment line is one upstream task, for example:

```text
-i <stream path> -t 6 -frate -1 -limit 600 -progress
```

For a file uploaded as `LocalState\streams\sample.ivf`, use this concrete line:

```text
-i /streams/sample.ivf -t 6 -frate -1 -limit 600 -progress
```

`CParameters::Parse()` in `testing/player_common/cmd_parser.cpp` prefixes **both**
`-i` and `-dir` values with `read_path`; it concatenates the strings without adding
a separator. Therefore start the stream/directory value with one `/` or `\`, as in
the example. A plain `streams/sample.ivf` would be concatenated incorrectly, and an
absolute drive path would also be prefixed incorrectly. Quote values that contain
spaces. For multiple files, a line such as `-dir /streams -t 6 -frate -1 -limit 600 -progress`
uses the same LocalState root. The parser itself is unchanged.

`-t 6` selects six decoder threads, `-frate -1` requests maximum speed rather than
source-rate pacing, `-limit 600` bounds the task, and `-progress` logs per-frame timings.
Use the same streams, bit depth, resolution, frame count and comparable pacing/thread
settings for any dav1d comparison; this is a test player, not a playback pipeline.

Relaunch the player after uploading the args file. Upstream reads it at startup,
processes the task lines, and normally exits after completing them. Logs are written
to **`LocalState\logs`**; download them through the same Device Portal file explorer.
The log directory is created by upstream's existing logging initialization. An absent
or invalid args file produces diagnostics there, not a file-picker UI. App-mode GPU
availability and performance remain to be measured; upstream's old error text about
Game mode is not evidence that app mode was tested or a reason to change the app type
for these tests.

## Defaults and opt-out flags

The log lines at the start of each task show which defaults and opt-out flags are in effect.

| Setting | Default | Its log line | Other values |
| --- | --- | --- | --- |
| CDEF shader | `cdef_filter_v3.hlsl`, 64×32 luma regions, one skip mask word a region | `CDEF shader: cdef_filter_v3 (default)` | none: `-cdefv3legacy` and `-cdefv1` are retired ([Retired switches](#retired-switches)). |
| CDEF lists | `cdef_lists_v2.hlsl` (indexes and the skip masks of `cdef_filter_v3`), reuses mode info within an 8×8 block | `CDEF lists shader: cdef_lists_v2 (default)` | `-parseopt none` uses the CPU list builder; `cdef_lists.hlsl` runs only for a stage dump of `cdef_info` (the skip flag of every 8x8 block). |
| Direct NV12/P010 output | written by the last postfilter stage of the frame (`cdef_filter_v3_sp_tex`, `upscaling_sp_tex` or `loop_restoration*_sp_tex`) for the planes film grain does not write; `copy_plane_sp_tex_v2` only for a frame without CDEF, superres and loop restoration, and for a show-existing frame | `Direct NV12/P010 output: fused into last postfilter stage (default)` | none: `-outputcopylegacy` is retired. |
| Front of the frame | two dependent steps in front of the transforms: the mode info grid build, then the residual clear, the transform sort, the CDEF lists, the loop filter's edge lists and gen_pred_blocks together (`frame::record_front`) | `Front of the frame: two steps (default)` | none: `-frontmergelegacy` (five steps) is retired. |
| Loop restoration | `loop_restoration.hlsl` on planes with SGR units, `loop_restoration_wiener.hlsl` on Wiener and copy-only planes | `Loop restoration shader: loop_restoration / loop_restoration_wiener (default)` | |
| Decoder size | the stream's largest frame size, rounded up to 128, and 8-bit buffers for an 8-bit stream; see [Decoder size](#decoder-size--nofitsize) | `Decoder size: 3840x2176 10-bit (fit to the stream, default)` | `-nofitsize`: 4096x2176 10-bit for every stream, `Decoder size: 4096x2176 10-bit (fixed, -nofitsize)` |
| Memory reductions | the library's default for the decoder's size: part 1, one back buffer shared by all frames (frame buffer pool 12 → 10), and since package 0.2.186 for a decoder above 1920x1088 part 2, the mode info pool at half (23.9 MiB less at 4K; [memory.md](memory.md#the-wait-of-the-second-frame-in-parse-in-a-pool-at-half-candidate-2)), since 0.2.191 part 32, the frame buffer bound at the recording (24.2 MiB), and since 0.2.193 part 4, the coefficient pool at four fifths (12.0 MiB); no measurable time cost; with parts 2 and 4 the decoder begins with smaller pools still since 0.9.0-alpha.8 (47.7 MiB less) and moves to these when a stream needs them ([memory.md](memory.md#small-pools-first)); see [Smaller decoder](#smaller-decoder--lowmem) | `Low memory parts: default (the library's: 1 shared back buffer, and above 1920x1088 also 2 mode info pool at half, 4 smaller coefficient pool, 32 frame buffer bound at the recording)`; the decoder's `MEMORY decoder created options` line says which pool it is | `-lowmemparts 1`: the mode info pool of the worst case, the default up to package 0.2.185; `-lowmemparts 0`: none, every frame takes its back buffer from the pool (`Low memory parts: 0 (none, -lowmemparts 0)`); `-lowmemparts N`: exactly the parts in `N`; `-lowmem`: all three (`-lowmemparts 7`) |
| Pipeline slots | 2 | `Frame slots: 2` | `-slots 3`, `-slots 4` |
| Parser | the parse pass of rav1d, with its switches `nolfmask`, `tilethread` and (since package 0.2.197) `gpucdef` on | `Parser: the parse pass of rav1d`, `Parser switches (-parseopt): nolfmask tilethread gpucdef` | none since package 0.2.159: the entropy decoder of libaom (`-parser c`) left the decoder; up to 0.2.157 `Parser: the entropy decoder of libaom (-parser c)`; `-parseopt` for the switches; see [Parser](#parser--parser) |
| Clears of a slot | none: the wavefront of intra prediction is kept at the edges of the tiles (since package 0.2.146.0) | `Clears: none needed (intra wavefront at the edges of the tiles)` | none: `-gpuclear`, `-cpuclear` and `-syncclear` are retired; see [Clears](#clears) |
| Intra prediction | frame-wide wavefront with a dispatch a step, whose thread groups have blocks of one size and one kind of prediction (`intra_pred`) | `Intra prediction: intra_pred, blocks of one size and kind in a thread group (default)` | none: `-intrav2` and `-intrasingleedgelegacy` are retired |
| Unscaled single-reference and average/distance compound prediction on size lists | `inter_main_v2` and `inter_compound_v2`, with HBD variants | `Inter shaders: inter_main_v2, inter_compound_v2 (default)` | none: `-interfast` and `-interfastlists` ([motion-class lists and shaders](#inter-fast-path-retired--interfast)) are retired |


On a device that logs `OUTPUT P010 direct` or `OUTPUT NV12 direct`, film grain uses
`film_grain_filter_sp_tex_v2`. The planes that do not get grain are written by the last
postfilter stage; `copy_plane_sp_tex_v2` writes them only where the frame has no
postfilter stage. A frame that no slot of the reference map
takes (`refresh_frame_flags` 0, AV1 7.20) then also skips its frame buffer writes, where
film grain does not read them, and its border extension.

- **`-cdefv2` and `-fitsize` are still accepted** and change nothing: old task lines keep
  working. `-lowmem` is still all three parts. Part 1 is the default at every size, parts 2 and 4 are for
  decoders above 1920x1088; a pool that is too small for a frame grows.
- A flag together with its opposite is refused and the task is skipped: `Invalid arguments
  string. You can't use following args together: "fitsize" "nofitsize"`.
- **The behaviour before package 0.2.8.0** (upstream's CDEF shader, the fixed size, a back
  buffer per frame from a pool of 12) was `-cdefv1 -nofitsize -lowmemparts 0`; `-cdefv1` is
  retired, `-nofitsize -lowmemparts 0` is the rest of it.
- The three settings are decoder creation parameters or process-wide switches that the
  player sets at the start of every task, so tasks with different values can follow each
  other in one args file; the player creates a new decoder where it has to.

**The library's own defaults are the same.** For an application that embeds the decoder:
a zero-initialised `aom_codec_dec_cfg_t` (with the fields an application has to fill:
size, bit depth, host memory, device, pipeline cache, output callbacks) gives two pipeline
slots (`frame_slots` 0), the shared back buffer (`low_memory` 0 is
`AV1_LOW_MEMORY_DEFAULT`; `AV1_LOW_MEMORY_NONE` is how to ask for none, any other value is
taken as the sum of the parts), no intra v2 buffers and no budget guard. CDEF runs through
`cdef_filter_v3.hlsl`, the only CDEF shader. The library has no size of its own:
it is created for the `width`, `height` and `bitdepth` of the configuration, and
`aom_codec_peek_stream_info` gives those of a stream, which is what the player now passes.

`-queue_size` below 2 is refused (below 1 with `-nopresent`): the frame on display stays
held until its replacement arrives, so a pool of one image waits for itself.

**Budget guard with the default decoder**, a 3840x2160 10-bit stream, `-queue_size 4`
(computed from the allocation code; the guard's numbers are under
[Budget guard](#budget-guard-memory-refused)): the default decoder is 3840x2176 10-bit
with two slots and the shared back buffer, **615.7 MiB of device buffers** (639.9 for the
stream's size less one frame buffer of 24.2 MiB; up to 48.3 MiB more for palette buffers
on first use). With the margin of 48 MiB the creation needs 663.7 MiB. In a fresh launch
the app has about 762 MiB left for the decoder (1024.0 - 160.8 in use - 100.9 for the 4
output images), so it is **accepted with about 99 MiB to spare**; before, the default was
681.9 MiB and had 32 MiB to spare. Three slots are 766.1 MiB by default and still
refused (814.1 needed); `-lowmem -slots 3` is 652.6 MiB and accepted. (Package 0.2.8.0
logs 0.1 MiB less for each: the two output contexts of
[Hidden frames](#hidden-frames-show_existing_frame) came with 0.2.9.0.) Not changed: with
the player's default `-queue_size 16` the output pool of a 4K 10-bit stream is estimated
at 403.4 MiB, which leaves about 460 MiB for the decoder, so a 4K task without
`-queue_size` is refused, as it was before. 4K task lines need `-queue_size 4` (or
another small value).

## Retired switches

These flags were A/B switches of a default that the console has confirmed, or experiments that
lost; they are gone with their code paths (and, where `rav1g.h` had them, with interface
version 3, [integration.md](integration.md)). A task line with one of them is an error of the
task in the player and in `rav1g-dec`. The output of the defaults is the same as before (the
per-frame md5 of the conformance set and Argon).

| Flag | What it did | Why it went |
| --- | --- | --- |
| `-cdefv3legacy` (`av1_set_cdef_v3_legacy`) | CDEF through `cdef_filter_v2.hlsl` with the lists of `cdef_lists.hlsl` | `cdef_filter_v3` + `cdef_lists_v2`: 92 → 71 VGPRs, 9728 → 5120 B LDS, 3 → 6 waves a SIMD; neutral alone, and needed for the fused output when CDEF is the last stage; console A/B done |
| `-cdefv1` (`rav1g_set_cdef_v2(false)`) | CDEF through upstream's `cdef_filter.hlsl` | about 52 ms against 5.5 to 7.2 ms (v2) a 4K 10-bit frame on the console ([CDEF v2 run](#cdef-v2-run--cdefv2)) |
| `-outputcopylegacy` (`av1_set_output_copy_legacy`) | the separate `copy_plane_sp_tex_v2` pass for every frame with a direct NV12/P010 image, and the frame buffer and border writes of unreferenced frames | the fused output: 0.4 to 0.9 ms less GPU a 4K60 frame on the console (2026-11-23), one 24.9 MB pass and a barrier less |
| `-frontmergelegacy` (`av1_set_front_merge_legacy`) | the front of a frame in five dependent steps (grid; gen_pred_blocks; residual clear and sort; the edge lists in front of the loop filter; the CDEF lists in front of CDEF), with marks of their own | the merged front: three dependent steps fewer (about 5 us fixed each) and the latency-bound list passes overlapped with the clear; console A/B done |
| `-intralistslegacy` (`av1_set_intra_lists_legacy`) | the intra block lists with the previous loops of `av1_mi_push_block` and four stamped edge arrays | `intra_block_edges`: 90 to 93 % of the cycles of the intra lists (about 1.5 ms of a 4K key frame); console A/B done. The loops stay for the intra step timing and as the reference of `rav1g-parse-check` |
| `-parselistslegacy` (`av1_set_parse_lists_legacy`) | the block lists of a tile counted on its parse thread, superblock by superblock | the lists a superblock row behind the entropy decoder (256 luma rows at a time since 0.9.0-alpha.11): 32.8 → 30.4 ms mean frame wall on `j4k40` (laptop, 4 workers, 2 frames in parse); console A/B done. One parse thread still counts superblock by superblock |
| `-parseopt latelists` (`RAV1G_PARSER_OPTION_LATE_LISTS`) | the block lists of a tile counted in one pass at its end | the lists superblock by superblock since package 0.2.141: 4.7 ms less of a heavy 4K frame on the console |
| `-intraod` (`rav1g_set_intra_opt(false)`) | the conservative intra kernels, `intra_main_legacy(_hbd)`, built with DXC `-Od` | the optimized kernels are faster; the conservative code was a reference of `testing/intra_check` until 0.9.0-alpha.10 |
| `-parseopt gpublists` (`RAV1G_PARSER_OPTION_GPU_PRED_LISTS`) | the inter, warp and reconstruction lists counted by the GPU (`pred_list_count`, `pred_list_scan`, `gen_pred_blocks_gpu`, indirect dispatches) | 4 % slower on the console |
| `-parseopt cleargrid` (`RAV1G_PARSER_OPTION_CLEAR_GRID`) | the mode info grid of a slot cleared for every frame | the grid kept between frames of one size: 4.2 MB a 4K frame the CPU does not write |
| `-parseopt gridcheck` (`RAV1G_PARSER_OPTION_GPU_GRID_CHECK`) | a second grid by the GPU, held against the sink's (`GRIDCHECK`) | the step before the default `gpugrid`, which has no sink grid to hold against; the stage dump `mi_grid` holds the GPU's grid against a decoder whose sink writes it |
| `-lfhsplit 1|2` (`rav1g_set_lf_h_split`), `-intraedgefix` (`rav1g_set_intra_edge_fix`) | the horizontal loop filter in rows of blocks; the 8-bit above edge filter bound of `intra_main.hlsl` | tools of an old console-bug hunt ([Experiments](#experiments)): none changed the console's output |
| `-intrafilterlegacy` (`av1_set_intra_filter_legacy`) | the previous 8-bit filter intra kernel, `intra_filter_legacy.hlsl` (two group syncs, the residual in a separate pass; AV1 7.11.2.3) | retired by the owner's decision (2026-11-27) without a console A/B, for one pipeline state less at `rav1g_device_create`; the packed-pair kernel `intra_filter_prefetch` was already the default (since 0.9.0-alpha.10 filter intra is part of `intra_pred`) |
| `-intrasingleedgelegacy` (`av1_set_intra_single_edge_legacy`) | the angle-specific intra wavefront of `893f8b0` (the wait for both edges of every directional angle) with the prefetch kernels `intra_main_prefetch(_hbd)` for every frame | retired by the owner's decision (2026-11-27) without a console A/B. The single-edge dependencies (AV1 7.11.2.4) shorten the critical path: the D2 peak 1475 → 1329 steps and the 8-bit 2160p sample's 1304 → 1227 in a parse replay. The prefetch kernels stayed for the frames without one-edge angles until 0.9.0-alpha.10, whose shader has no such difference. The switch had no pipeline of its own |
| `-intrav2` (`rav1g_set_intra_v2`, `Rav1gSettings::intra_v2`) | intra prediction through `intra_v2.hlsl` (`intra_v2_hbd.hlsl`, and `intra_main(_hbd)` for its frames with intra block copy), one 384-thread group per 64x64 region with its own schedule and buffers (AV1 7.11.2) | bit-exact but 2.3 to 2.4 times slower on the console ([Intra v2](#intra-v2-retired--intrav2)); retired in 0.8.0-alpha.3, four pipeline states fewer. `rav1g.h` kept the declarations until interface version 4 removed them ([integration.md](integration.md#interface-version-4-rav1g_decoder_flush-the-pipeline-states-on-demand-the-retired-declarations-out)). The shaders and the scheduler were the independent reference of `testing/intra_check` until 0.9.0-alpha.10 |
| `-interfast`, `-interfastlists`, `-interfastmode <n>` (`rav1g_set_inter_fast`, `RAV1G_INTER_FAST_*`, `Rav1gSettings::inter_fast`) | the inter blocks with one reference and the averaged compound blocks listed by the fraction of their motion vectors and predicted by `inter_fast` / `inter_compound_fast` (a copy, one filter pass or two; AV1 7.11.3.4), with room for the lists in the block maps | not faster on the console (the inter stage 7.2 → 9.5 and 11.0 → 12.4 ms on two 4K clips, 10 % less only on a compound-heavy one; [Inter fast path](#inter-fast-path-retired--interfast)); retired in 0.8.0-alpha.3, five pipeline states fewer. `rav1g.h` kept the declarations until interface version 4 removed them ([integration.md](integration.md#interface-version-4-rav1g_decoder_flush-the-pipeline-states-on-demand-the-retired-declarations-out)) |
| `-gpuclear`, `-cpuclear` (`-asyncclear`), `-syncclear` (`rav1g_set_clears`, `rav1g_set_async_clear`) | the wavefront of intra prediction in the slot's grid, cleared for every frame by the GPU, the completion thread or the decode thread | the wavefront at the edges of the tiles since package 0.2.146.0: no clears, 3.5 MB a 4K frame the CPU does not write ([Clears](#clears)) |

## Timing run (`-gputime` and `-nopresent`)

The question for this run: **where does the time per 4K frame go**, and can the GPU
side alone ever fit in 41.67 ms (24 fps)?

| Flag | Effect |
| --- | --- |
| `-gputime` | Per-stage GPU timestamps and CPU timers for every decoded frame, a summary at the end of the task, and a live log line each time the decoder blocks on the player's output buffers. |
| `-output p010`, `-output p010-copy`, `-interop` | The semi-planar output: one NV12 or P010 texture an image, written by the decoder's output pass; with `-interop` the textures are D3D11's and a D3D11 context waits on the decoder's shared fence. Headless. See [Semi-planar output and D3D11 interop](#semi-planar-output-and-d3d11-interop--output--interop). |
| `-displaypass WxH` | The display pass through the interface (`Rav1gSettings::display`, interface version 2; [integration.md](integration.md#the-display-pass-interface-version-2)): with `-output p010` or `-interop`, the frames go through `display_pass.hlsl` into images of WxH (P010 for a 10-bit decoder, NV12 for an 8-bit one, film grain applied first), downscaled by area in display-linear light and tone-mapped to BT.709 SDR (PQ, HLG, BT.2020 SDR; BT.709 SDR scaled only), as Bale's D3D11 stage does after the decoder; the other settings at their defaults (1000-nit peak, 100-nit white). Exactly 2:1 (3840x2160 to 1920x1080), 1:1 (a 4K frame into a 4K image: tone map, no downscale) and 3:2 (to 2560x1440) are the fast paths, other sizes the area loop. The md5 references do not apply. `display` in the stage table is the pass, on every frame (`out=display` in the per-frame lines; `copy_plane` is not dispatched). Log lines `Display pass: WxH depth D dither N (Rav1gSettings::display ...)` and the decoder's `DISPLAY WxH ...`. `-displaydepth 8` writes NV12 (ordered-dithered by default), `-displaydither 1` rounds it, `-displaydither 2` dithers P010 too. Since interface version 3 a PQ frame takes its source peak from its HDR metadata and the input chroma is a Catmull-Rom cubic ([integration.md](integration.md#the-source-peak-and-the-input-chroma-interface-version-3)); the A/B flags `-displayfixedpeak` (the configured 1000 nits whatever the metadata, `av1_set_display_fixed_peak`; Bale's `tonemap-debug fixedpeak`) and `-displaybilinearchroma` (the bilinear chroma of version 2, `av1_set_display_bilinear_chroma`; Bale's `bilinearchroma`) give version 2's image back, and the `Display pass:` line says which is on. A `DISPLAY frame N: source peak P nits` line follows the first frame and every frame whose peak differs from the one before. rav1g-dec has the same flags and `-displaypeak`, `-displaywhite`, `-displaytransform`, `-displaymaxcll` and `-displaymasteringmax` (the application's metadata, `Rav1gDisplay::max_cll_nits`, `mastering_max_nits`). |
| `-nopresent` | Decoded frames go straight back to the buffer pool. Nothing is queued for display and nothing is presented, so the picture stays blank. The render loop sleeps 10 ms per pass. |
| `-gputimedetail` | `-gputime`, and the inter stage broken down: a timestamp behind every section of it, work counters per section. See [Inter prediction breakdown](#inter-prediction-breakdown--gputimedetail--gputimeisolate). |
| `-gputimeisolate` | `-gputimedetail`, and a UAV barrier and a timestamp behind every dispatch of the inter stage and of the reconstruction, so that each has a time of its own. Same output; the stage is slower by what the barriers cost. |

All are off by default, and the player then behaves as before. `-progress` keeps its
existing per-frame lines.

Put both lines in `args_av1.txt`, the `-nopresent` one first (it cannot stall on the
display, so its summary is written even if the second task hangs):

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime
```

For a single timing run with presentation, use the second line alone.

### What is measured

GPU: a D3D12 timestamp query after every stage of the frame's command list, on the
queue the decoder submits to (the player passes no queue, so the decoder creates its
own direct queue; the frequency comes from that queue). The queries are resolved into
a readback buffer as the last command of the list and read only after the frame's
existing fence has completed, so the run adds no wait. A stage's time is its timestamp
minus the previous one, which means **the stage times add up to the first-to-last
span exactly**, and any gap between two stages is counted in the later one.

| GPU stage | What it covers |
| --- | --- |
| `gen_blocks` | prediction block generation; with `-parseopt gpugrid` also the pass in front of it that builds the mode info grid from the records (`mi_grid_build`), which has no mark of its own. With the merged front (the default) it is the whole front of the frame: the grid build, then in one step the residual clear, the transform sort, the CDEF lists, the loop filter's edge lists and gen_pred_blocks; `residual_clear`, `idct_sort`, `lf_gen` and `cdef_lists` have no mark |
| `pred_count`, `pred_scan` | no time any more: the GPU lists of `-parseopt gpublists`, retired with interface version 3 |
| `display` | With `-displaypass WxH` (`Rav1gSettings::display`): the display pass, the frame into the display-size image (downscaled, tone-mapped, quantised), at the end of the frame's command list in place of the output copy; behind `film_grain` on a grain frame. The stage an application shows as its display stage (`AV1_PERF_GPU_DISPLAY`). |
| `residual_clear` | the clear of the residuals: of the 64x64 areas with a block that has some (until 0.9.0-alpha.6 the whole buffer, every frame). With the merged front it has no mark: its time is in `gen_blocks` (as are `idct_sort`, `lf_gen` and `cdef_lists`; their marks went with `-frontmergelegacy`) |
| `idct_sort`, `idct` | transform block sort, inverse transform (all types) |
| `inter`, `recon` | inter prediction (all passes); `recon` adds the residuals of the blocks whose prediction is not final when their inter shader ends (overlapped prediction) and of palette blocks. The other inter blocks get their residuals in the inter shader. |
| `intra` | intra prediction, the whole wavefront loop |
| `lf_gen`, `lf_vert`, `lf_horz` | loop filter: block generation, vertical edges (until 0.9.0-alpha.7 in two dependent passes, now in one), horizontal edges |
| `cdef`, `superres`, `loop_rest` | CDEF, super-resolution, loop restoration |
| `ext_borders` | reference border extension |
| `film_grain` | applies the grain templates to the frame (`film_grain_filter*`) |
| `copy_plane`, `output_copy` | copy shader into the staging area, then the copy into the output buffer or textures. On the direct semi-planar path with the fusion (the default) only frames without CDEF, superres and loop restoration run `copy_plane`: its `mean` is theirs, the time of the fused stores is in `cdef`, `superres` or `loop_rest`; read its `frames` and `avg` columns, and the `output images` line below the table |
| `slot_clear` | no time any more: the clears of `-gpuclear`, retired with interface version 3 |
| `cdef_lists` | the two lists CDEF reads (the default; not with `-parseopt nolfmask,tilethread` or `none`), written from the mode info in front of `cdef` (it is the last line of the table, not where it runs) |

A timestamp records when the GPU reaches that point of the list. Stages that end in a
UAV barrier are cleanly separated. `residual_clear` has no barrier before `idct_sort`,
so read those two together. Stages a clip never uses are shown as `(not dispatched)`.

CPU timers (QueryPerformanceCounter, all in ms per frame):

| Timer | Meaning |
| --- | --- |
| `entropy_wall`, `entropy_sum` | tile (entropy) decode: wall time on the decode thread, and the sum over the tile threads. `sum / wall` is the parallelism actually reached. |
| `sink_lists`, `sink_calls` | with rav1d's parse (not with `-parser c`), parts of `entropy_sum`: see [Switches of the parser](#switches-of-the-parser--parseopt) |
| `sink_grid`, `sink_intra` | with `-parseopt time`: of `sink_calls` the entries of the mode info grid the block calls write, and of `sink_lists` the wavefront and the lists of intra prediction (the part of `av1_mi_push_block` behind the inter blocks' lists); since package 0.2.198. With `-parseopt gpugrid` the parse threads write no grid: `sink_grid` is 0 |
| `record` | recording the frame's command list, waits excluded. `rec_gen_blocks`, `rec_idct`, `rec_pred`, `rec_loopfilter`, `rec_cdef_lr`, `rec_borders`, `rec_copy` split it by host function (`rec_copy` still contains `wait_output` and `wait_image`). |
| `submit` | `Close`, `ExecuteCommandLists`, `Signal` |
| `memset`, `memset_tile` | the per-frame and per-tile memsets on the decode and tile threads; the summary also gives the MB cleared per frame |
| `setup` | `av1_setup_frame`, including its waits and memsets |
| `frame` | decode thread, frame setup to submit done |
| `wait_slot`, `wait_sec_slot` | blocked waiting for a free pipeline slot (see `-slots`): for the frame, and for the second slot a frame takes when its own coefficient or mode info share is too small. High values mean the GPU is behind the CPU. With `-cpuclear` a slot is free only after its clears, so that time is part of the wait. |
| `wait_output` | blocked in the player's output buffer callback (pool of `-queue_size`) |
| `wait_fb`, `wait_image`, `wait_item` | blocked on the reference frame pool, the output image pool, the GPU work item pool |
| `fence_wait`, `gpu_latency` | completion thread: time blocked on the frame's fence, and submit-to-fence time |
| `grain_template` | time to generate the grain templates and write them into the frame's upload buffer (part of `rec_copy`, on the thread that records the frame) |
| `notify` | time inside the frame-ready callback. Up to `v0.9.0-alpha.10` `-progress` wrote two lines of log in it for every frame, 0.4 to 0.9 ms on the console. |
| `async_clear` | completion thread: the slot's clear after the frame's fence. 0 since the slot has no wavefront grid any more (0.9.0-alpha.7). |

### Log lines

All new lines start with `GPUTIME`, in the usual `LocalState\logs` file.

Live, during decoding:

```text
GPUTIME output-buffer wait #3 BLOCKED: pool 4, free 0, held by decoder 3, queued or on display 1
GPUTIME output-buffer wait #3 resumed after 41.7 ms
```

The number is a running count. The first eight waits of a task are logged, and later ones
that take longer than a second (their `BLOCKED` line comes when the second is over); the
summary counts all of them. A paced run waits at every frame: up to `v0.9.0-alpha.10` it
logged each wait, which took the thread that records the frames about a millisecond a
frame. "Held by decoder" are buffers rented for frames that are
output and still in flight: a frame takes its buffer when its output copy is recorded and
hands it to the player when its GPU work is done. A frame that is not shown holds none
(up to package 0.2.8.0 it did, which is how a stream with hidden frames hung; see
[Hidden frames](#hidden-frames-show_existing_frame)). So the number is at most the
pipeline slots plus two (the `show_existing_frame` copies in flight), less one for the
frame that is waiting, and every buffer in it comes back without the decoder needing
another one. "Queued or on display" is the rest of the pool, which the player returns as
it presents (at once with `-nopresent`). A `BLOCKED` line with no `resumed` line at the
end of a log means the task hung right there.

After the last frame, the summary (the first 10 records and the first 10 output frames
are left out as warm-up when the task has more than 20). A record is a decoded frame or
the output copy of a `show_existing_frame`; the copies are counted and averaged in a line
of their own, so that the per-frame lines stay per decoded frame, and they are part of
the "per OUTPUT frame" line. A stream without `show_existing_frame` has no such line:

```text
GPUTIME ==== summary: 300 frames decoded, 300 output; warm-up 10 skipped, 290 measured (232 shown, 58 hidden, 58 show-existing copies, 12 intra), GPU timestamps on 290 ====
GPUTIME show-existing copies: 60 (58 measured): gpu busy mean N.NNN ms, cpu decode thread mean N.NNN ms, blocked mean N.NNN ms; not in the per-frame lines below
GPUTIME target: 24 fps needs <= 41.67 ms per output frame
GPUTIME -- per frame, ms --                          n     mean      p50      p95      max
GPUTIME wall between output frames                ...                                        NN.N fps output
GPUTIME wall between decoded frames               ...                                        NN.N fps decoded
GPUTIME gpu busy (first to last timestamp)        ...                                        NN.N % of wall
GPUTIME gpu stage sum                             ...
GPUTIME gpu idle gap before the frame             ...
GPUTIME cpu decode thread, setup to submit        ...                                        NN.N % of wall
GPUTIME cpu entropy/tile decode, wall             ...
GPUTIME cpu memsets (frame + tile)                ...                                        N.N MB cleared per frame
GPUTIME cpu clears, completion thread             ...                                        N.N MB cleared per frame
GPUTIME gpu clears, end of the command list       ...                                        N.N MB cleared per frame
GPUTIME cleared per frame, bytes: cpu decode and tile threads N, cpu completion thread N, gpu N
GPUTIME blocked, decode thread, all waits         ...                                        NN.N % of wall
GPUTIME cpu of the process: NN.NNN ms a decoded frame (user .., kernel ..), NN.NNN ms an output frame; N.NN processors busy over N.NN s
GPUTIME cpu of the process by cycles: NN.NNN ms a decoded frame, NN.NNN of it in the NN threads there are
GPUTIME cpu of the thread rav1d-worker-2                 5852:   N.NNN ms a decoded frame (by the clock: user .., kernel ..)
GPUTIME cpu of NN other threads: N.NNN ms a decoded frame
GPUTIME per OUTPUT frame (1.00 decoded frames each): wall .. ms, gpu busy .. ms, cpu decode thread .. ms, ...
GPUTIME stage                    frames     mean      p50      p95      max      avg   share
GPUTIME gpu intra                   290    ...
GPUTIME output images 232: fused into the last postfilter stage 180, film grain alone 0; copy_plane 52 (no cdef/superres/loop_rest 52, fusion off 0, no direct texture or show-existing 0); display pass 0
GPUTIME cpu wait_output             290    ...
GPUTIME output-buffer waits: 3, total 120.0 ms, longest 60.0 ms (whole run, warm-up included)
GPUTIME ==== end of summary ====
```

In the stage table, `mean`/`p50`/`p95`/`max` are over the frames that ran the stage,
`avg` spreads the stage over all measured frames (the `avg` column adds up to the
"gpu busy" mean), and `share` is the stage's part of all GPU time.

`cpu of the process` is what the task took of the processors, with all threads of the program
and the driver's (`GetProcessTimes`, `testing/player_common/process_time.h`): the number to
compare when a change is meant to save CPU time. The timers above it are parts, and wall time:
a thread that waits for a processor counts in them. The line covers the whole task, its first
frames included, but not the creation of the decoder. A task that presents looks for a due frame
about every millisecond. Up to `v0.9.0-alpha.8` it did so without a pause, which kept one more
processor busy: 20 ms a frame at 50 frames a second.

The lines behind it say it again **by the cycles the threads ran for** (`QueryProcessCycleTime`,
`QueryThreadCycleTime`), and for each thread, the busiest first; those under 0.01 ms are one line.
Compare these: `GetProcessTimes` is made of samples at the interrupts of the clock, and threads that run
for a fraction of a millisecond at a time fall through them (one film took 25, 28, 29 and 34 ms a frame
in four runs of two builds). The threads of rav1g are `rav1d-worker-<n>` (the parse), `rav1g-submission`
(records and submits the frames), `rav1g-completion` (waits for the GPU and hands the frames over),
`rav1g-pipelines` and `rav1g-pipelines-idle` (create the shaders); those of the player
`player: decode` (the calls of the decoder), `player: window` (presents, 2.6 to 5 ms a frame on the
console) and `player: tasks`. A thread without a name is listed under the module its code starts in:
the reader of the file is `(ucrtbase.dll)`, and the driver and D3D11 have some. A thread that has ended
when the summary is made, as the completion thread has, is the difference between the two numbers of
the first line. Wine has no counts of cycles, and there these lines are missing.

The `output images` line counts how the measured records put their frame into the output
image (`av1_perf_frame::output_path`): written by the last postfilter stage (fused), by film
grain alone, or by the `copy_plane` pass, and why that pass ran: the frame has no CDEF,
superres or loop restoration to fuse into (all strengths zero, common at high bitrates), the
fusion is switched off (no switch does that any more since `-outputcopylegacy`, `-cdefv3legacy` and `-cdefv1` were retired; the count stays), or the
image is not a direct texture (planes, buffer, staged) or the record is a show-existing copy.
The `copy_plane` row of the stage table has the frames of the last three alone.

With `-progress` as well, one line per decoded frame follows the summary. They are
kept in memory during the run and written at the end, so they add no log I/O to the
decode loop:

```text
GPUTIME frame 57 no=57 show=1 sef=0 intra=0 iters=62 iv2=0 idisp=71 ibarr=63 igroups=412 ipasses=412 tiles=4 sec=0 out=fused wall=61.20 busy=38.10 gap=22.40 | gen_blocks=0.31 ... | entropy_wall=18.20 ...
```

`wall` is the time since the previous frame completed, `busy` the first-to-last GPU
span, `gap` the time the decoder's queue sat idle before this frame, `iters` the last
intra wavefront iteration (so the frame ran `iters + 1` of them; -1 without intra),
`sec` whether the frame also took a second pipeline slot, `out` how it wrote its output
image (`none`, `fused`, `grain`, `copy-unfiltered`, `copy-switch`, `copy-other`; see the
`output images` line). `iv2`, `idisp`, `ibarr`,
`igroups` and `ipasses` describe the intra stage, see
[Intra timing fields](#intra-timing-fields). Timers at zero are left out.

`-nopresent` adds one line of its own: frames released and the fps between the first
and the last. If the queue refuses timestamp queries the summary says
`NO GPU TIMESTAMPS` and the CPU timers are still valid.

### How to read it

- **"per OUTPUT frame" is the line to compare with 41.67 ms.** Hidden frames are
  decoded but not output, so an output frame costs more than a decoded one.
- **GPU busy per output frame near or above 41.67 ms**: the shaders themselves are too
  slow; the stage table says which. No host change gets a port to 24 fps.
- **GPU busy well under the wall time, large idle gap, `wait_slot` near zero**: the GPU
  is waiting for the CPU. Look at `entropy_wall`, `record`, `memset` and the blocked
  waits.
- **`wait_slot` high**: the CPU is waiting for the GPU (only two frames can be in the
  pipeline unless `-slots` raises it).
- **`wait_output` high, or output-buffer wait lines**: the player's output pool is the
  limit, which is what `-queue_size 4` in app mode makes likely.
- **`-nopresent` faster than the presenting task**: the difference is presentation
  coupling (buffers held by the display queue, GPU time taken by the swap chain), since
  the decoder does not share a command queue with the swap chain in this player.

### Inter prediction breakdown (`-gputimedetail`, `-gputimeisolate`)

`gpu inter` is one number: 7.7 ms and 19.6 ms per frame on the two 4K clips of the timing
spike. These two flags say what is in it. Both imply `-gputime`; `-gputimeisolate` implies
`-gputimedetail`.

**How the stage is recorded.** `av1_prediction_run_all()` walks the lists of prediction
blocks `gen_pred_blocks` made, one list per kind of block and block size, and dispatches
one shader per kind, one dispatch per size. Luma and chroma blocks of the same kind and
size are in the same list, so there is no time per plane; the counters have the split.
A kind is a *section* here. Three UAV barriers divide the stage into passes, because a
later pass reads what an earlier one wrote into the frame:

| Pass | Sections, in the order of the command list | Ends with |
| --- | --- | --- |
| 1 | `warp` (one reference, warped locally or globally), `single` (one reference), `comp_avg` (two references, averaged or distance weighted), `comp_diff_y` (difference weighted, luma; it writes its mask into the chroma planes), `comp_masked` (wedge), `comp_warp` (two references, one or both globally warped), `chroma_2x2` (the chroma of blocks under 8x8, in 2x2 pieces) | `sync0` |
| 2 | `comp_diff_uv` (difference weighted, chroma: reads the mask), `comp_warp_diff_uv`, `obmc_above` (overlapped prediction from the blocks above, blended into what pass 1 wrote) | `sync1` |
| 3 | `obmc_left` (the same from the left, over the result of pass 2) | `sync2` |

`recon` is the GPU stage behind it and has a barrier of its own. A frame with a reference
of another size runs every section but `warp` and `comp_warp*` through the shaders for
scaled references (`inter_scale_*`); the summary lists those as `<section>/scaled`. The
breakdown of `single` and `comp_avg` is in
[gpu-av1-decoder.md](gpu-av1-decoder.md#inter-prediction-breakdown-and-fast-paths-2026-11-12).
The sections by motion vector class (`single.copy` ... `comp_avg.22`) were those of the retired
[inter fast path](#inter-fast-path-retired--interfast); they keep their places in the record and have
no dispatches.

**What a time means.** A timestamp says when the GPU reaches that point of the list. The
dispatches of a pass have no barrier between them, so the GPU may run them side by side,
and a timestamp between two of them need not wait for the first to finish.

- `-gputimedetail` puts a timestamp behind every section that dispatched something and
  behind each barrier. A section's time is its timestamp minus the one before it: it
  follows the order of submission and **overlaps** with its neighbours in the pass
  (`ovl`). The time of a barrier (`sync`) is what was still running when the last section
  of the pass had been submitted. **Exclusive** (`excl`) are the sums up to a barrier: the
  three passes, and `recon`. No barrier is added; the cost is the timestamps (compare
  `gpu inter` with a plain `-gputime` run).
- `-gputimeisolate` also puts a UAV barrier and a timestamp behind **every dispatch** of
  the inter stage and of `recon`. Each dispatch then runs alone, and every time is
  exclusive, per section and per block size. A UAV barrier only orders, so the frame is
  the same (CI decodes with it against the references). The stage gets slower by what the
  barriers cost: the GPU can no longer overlap the dispatches, and a small dispatch pays
  the fixed cost of a barrier. The summary says how many barriers and timestamps a frame
  got; **the cost of the mode is `gpu inter` + `gpu recon` of the isolate run minus those
  of a plain `-gputime` run of the same clip**, so run all three.

If the sections of the `-gputimedetail` run have about the times of the `-gputimeisolate`
run, the GPU does not overlap them much and the cheaper mode is enough from then on.

**Lines.** After the stage and CPU tables of the summary:

```text
GPUTIME -- inter breakdown (-gputimedetail): 281 frames with an inter stage of 290 measured with the breakdown, 0 of them with scaled references --
GPUTIME excl: between two UAV barriers, an exclusive time (the passes, recon). ovl: ...
GPUTIME timestamps added per frame: mean 9.1 max 12 (no barriers added)
GPUTIME inter counters: the dispatches and the tile threads agree on all 281 frames (block records, samples, luma area)
GPUTIME -- inter times, ms (frames = frames timed; avg = spread over the frames with an inter stage; share = of the inter stage) --
GPUTIME section                  kind   frames     mean      p50      p95      max      avg   share
GPUTIME inter single             ovl       281    ...
GPUTIME inter comp_avg           ovl       270    ...
GPUTIME inter sync0              sync      281    ...
GPUTIME inter pass 1 (to sync0)  excl      281    ...
GPUTIME ...
GPUTIME inter recon              excl      140    ...
GPUTIME inter passes 1 to 3      excl      281    ...
GPUTIME inter stage (gpu inter)  excl      281    ...
GPUTIME -- inter work per frame that has the section (means); ... --
GPUTIME section                  frames  disp  groups  full%  records blocksY blocksUV   kpxY  kpxUV refblk  loadMB footMB  mvMB  ns/px   GB/s
GPUTIME inter single                281   ...
GPUTIME inter blocks per frame: N blocks, N.NNN Mpx luma; of that area: compound N%, OBMC N%, warped N%, wedge mask N%, difference weighted N%, inter-intra N%, scaled reference N%
GPUTIME inter reference fetches (luma area per reference, N.NNN Mpx per frame) by the fraction of the motion vector: none N%, horizontal only N%, vertical only N%, both N% (warped and scaled count as both)
GPUTIME inter filter kernels asked for (same area): horizontal 8-tap N%, 4-tap N%, bilinear N%; vertical 8-tap N%, 4-tap N%, bilinear N%
GPUTIME inter stage per frame: reference bytes loaded N MB, footprint N MB, footprint by motion vector N MB, samples written N MB; loaded/written N, footprint/written N
GPUTIME -- inter dispatches by block size (...) --
GPUTIME section                size     frames  records   groups  full%   ms mean    share  ns/px
GPUTIME list single            4x4         281   ...
```

*Times.* `frames` is the number of frames in which the section has a timestamp, `mean` to
`max` are over those, `avg` spreads the section over all frames with an inter stage (the
`avg` column of the sections and barriers adds up to `gpu inter`), `share` is its part of
the inter stage. `passes 1 to 3` and `stage (gpu inter)` are the same quantity from the
breakdown's timestamps and from the stage's: they must agree. `recon` is not part of the
inter stage and has no share; it is also timed in intra frames that have palette blocks.

*Work*, per frame that has the section:

| Column | Meaning |
| --- | --- |
| `disp`, `groups` | dispatches (one per block size), thread groups of 64 threads |
| `full%` | threads with work of the threads dispatched. The last group of a dispatch is filled up to 64; a frame with many small dispatches wastes lanes here |
| `records` | block records in the lists: one per luma block, two per chroma block (U and V) |
| `blocksY`, `blocksUV` | prediction blocks of the section, counted by the tile threads where they push them; a chroma block is counted once |
| `kpxY`, `kpxUV` | thousand samples predicted: luma, chroma of both planes |
| `refblk` | reference blocks fetched: one per prediction block, plane and reference |
| `loadMB` | estimated reference bytes, from the thread count and bytes read per thread. The unscaled size lists assume both 8-tap passes, giving an upper bound for the default kernels. The scaled estimate uses the largest reference scale step. |
| `footMB` | the references' areas those fetches cover with 8 taps both ways: `(w + 7) x (h + 7)` samples per reference block. What a shader would load that read each reference sample of a block once |
| `mvMB` | the same with the 7 extra only in a direction in which the motion vector has a fraction: what a shader that looked at the vector would have to read |
| `ns/px` | the section's time per sample predicted |
| `GB/s` | `loadMB` per second of the section's time |

`ns/px` and `GB/s` use the section's time in the table above, so they are exclusive only
where that is: for the passes as a whole in a `-gputimedetail` run, for every section and
block size in a `-gputimeisolate` run.

*Blocks.* The inter blocks of a frame by what they use, as shares of their luma area; the
reference fetches by the fraction of the luma motion vector (a block with a vector without
fraction needs no filter in that direction; the shaders filter anyway, with a kernel that
has one tap); and the kernels the blocks ask for (a side of 4 samples takes the 4-tap form).

*The counters line.* The dispatch counters come from the lists the recording walks, the
block counters from the tile threads. They are independent, and they must agree: a luma
block is one record and a chroma block two, the samples are the same, and every inter
block has its luma in exactly one section that is not an overlapped prediction. The
summary says `agree on all N frames` or `DISAGREE on K of N frames` with the first case.
A disagreement means the breakdown is wrong, not the decoder.

*Dispatches by block size.* One line per section and block size (of a record: the chroma
block of a 16x16 is an 8x8), with the frames that had it, records and groups per such
frame, and in a `-gputimeisolate` run its time, its share of the inter stage and its time
per sample. An overlapped prediction's size is the overlap, not the block.

With `-progress` every frame with the breakdown gets a second line behind its own:

```text
GPUTIME frame 57 inter mode=1 scaled=0 blocks=5123 p1=6.412 p2=0.731 p3=0.402 | single=3.102:813:4000 comp_avg=2.000:500:1000 sync0=1.310 obmc_above=0.511:4:100 sync1=0.220 obmc_left=0.251:4:100 sync2=0.151 recon=1.004:4:50
```

`p1` to `p3` are the passes; a section is `name=ms:thread groups:block records`, a barrier
`name=ms`. `mode` is 1 for `-gputimedetail` and 2 for `-gputimeisolate`.

**How to read it.**

- **Which pass, then which section.** The pass times are exclusive in both modes. Inside a
  pass, trust section times only from a `-gputimeisolate` run, or after the two modes
  were seen to agree.
- **`ns/px` across sections** says which shader is expensive for what it produces; **across
  block sizes** (isolate run) whether small blocks cost more per sample than large ones.
  With `full%` it separates "the shader is slow" from "the dispatches are small and
  mostly empty".
- **`loadMB` against `footMB` against `mvMB`** is the room for a shader that reads less:
  the first step down is reuse between the threads of a block, the second is not reading
  margins the vector does not need. `GB/s` says whether a section runs at the speed of
  memory: sections with very different `ns/px` and the same `GB/s` are bound by their loads.
- **`sync` times** well above zero in a `-gputimedetail` run mean the GPU was still working
  through the pass when its last dispatch was submitted, which is overlap at work.
- **The cost of the modes** is in the comparison of `gpu inter` across the three runs. Do
  not take frame rates from a `-gputimeisolate` run.

The counters cost the tile threads a few additions per block and the record of a frame is
kept per frame, so use the flags for runs of a few hundred frames, not for long ones.

**Task lines** (one clip; the plain run first, as the baseline of the same session):

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -gputimedetail
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -gputimeisolate
```

**On WARP.** `warp_decoder` takes the same flags (and `-progress`) and prints the same
`GPUTIME` lines on stdout. WARP is a CPU rasterizer: its times say nothing about a GPU, but
the counters are those of the stream. The conformance job decodes three streams with
`-gputime`, `-gputimedetail` and `-gputimeisolate` against their references
(`testing/conformance/gputime_smoke.py`: a 10-bit 1080p cut, an 8-bit cut with global
motion, and the stream with scaled references) and checks that the plain run has no line
of the breakdown, that the breakdown is there, that the two sides of the counters agree on
every frame, that the numbers are plausible, and that the counters of the two modes are the
same, and that no section by motion vector class (those of the retired inter fast path) is listed.
The breakdowns go into the job summary
and the logs into the conformance artifact (`gputime-smoke/`).

**Console results:** pending.

### Host-side check of the summary maths

The summary code is a plain header (`testing/player_common/perf_stats.h`). A small test,
not part of the player build, checks it:

```sh
g++ -std=c++14 -Wall -Wextra -I libav1 -o perf_stats_test testing/player_common/perf_stats_test.cpp
./perf_stats_test
```

It covers the inter breakdown as well: the tables of both modes, the frames with scaled
references, a frame without an inter stage, a frame without GPU timestamps, and counters
that do not fit together.

### Intra step timing (`-intrasteptime`, `-intrastepmin`)

The intra stage is a chain of wavefront steps: per step a dispatch of the main shader and one of filter
intra (each when the step has blocks for it), then a UAV barrier. A dependent step costs about 30 us on the
console, and the heavy frames have hundreds of them, so the next intra rounds want the cost of a step and
what it depends on from the console itself, not from proxies. The step timing gives it:

| Flag | |
| --- | --- |
| `-intrasteptime <frames>` | time the steps of these frames: a list like `0,3,10-12` (at most 256 frames) of decoder frame numbers, in decoding order from 0, hidden frames included: the `no=` of the `GPUTIME frame` lines of `-gputime -progress` |
| `-intrastepmin <n>` | time the steps of every frame with more than n steps (`0`: every frame with intra) |

Both may be given (a frame is timed if either selects it), with or without `-gputime`. rav1g-dec has the
same flags. The switch is `av1_set_intra_step_timing` of `dx/av1_perf.h` (no change to `rav1g.h`); it
changes no output (CI runs the conformance set with `-intrastepmin 0` against the references).

**What it does.** For a timed frame the host puts a GPU timestamp in front of the first step and one behind
the barrier of every step, in the frame's own command list, resolves them behind the last step, and reads
them back on the completion thread after the frame's fence (`crates/rav1g/src/host/step_time.rs`). A
step's time is its timestamp minus the one before it. What a step holds comes from the host's schedule,
not from the GPU: the records of its ten lists (what the dispatches get), its thread groups and
dispatches, and the transform blocks the tile threads put into it, by plane and kind, counted where the
tiles push their blocks.

**What it costs.** Per timed step one timestamp (an `EndQuery` behind the barrier the step has anyway) and
8 bytes of readback; per timed frame one `ResolveQueryData`. A slot gets its query heap and readback buffer
the first time it times a frame (for 1024 steps or the next power of two, 8 KiB and up). While the switch
is on, the tile threads count every transform block of every frame (a few additions each): which frames
are timed by `-intrastepmin` is known only when the frame is recorded. The lines stay in memory until the
task has drained and are then written to the log, so no log I/O falls into the decode (about 140 bytes a
step). On WARP (CI, the job `rust-switches (steptime)`, 24 frames of the 4K stream `nf-dvbdash-d2-10b-2160p`
with `-gputime` with and without `-intrastepmin 0`, two rounds, run 44877130140) the intra stage took 2.610
and 2.572 ms per frame without the timing and 2.631 and 2.654 ms with it (+2%, within the spread of
WARP), with the same wall time; the console's cost is the same comparison there: a run with the flags
against one without.

**The first step** starts at the timestamp in front of the stage. If the GPU takes a timestamp before what
was recorded in front of it has drained, the first step holds the end of the work before it (lavapipe does
that: its first step is hundreds of ms). The script leaves the first step out of its fit and reports it
apart.

**Lines.** A frame line, then one line per step, behind the task:

```text
STEPTIME frame name=film_a.ivf no=481 show=0 intra=0 bd=10 tiles=1 steps=531 gpu_ms=<ms>
STEPTIME step no=481 i=0 us=<us> groups=6 disp=1 lists=1,0,2,0,0,0,0,0,0,0 y=1,0,0,0,0,0,0,0,0,0,0 c=1,0,0,0,0,0,0,0,0,0,0 fdiag=0
...
STEPTIME 30 frames timed, 8309 steps
```

| Field | |
| --- | --- |
| `no`, `show`, `intra`, `bd`, `tiles` | the decoder's frame number, shown now, key or intra-only, bit depth of the frame buffers (8 or 10), tiles |
| `steps`, `gpu_ms` | the frame's steps, and its first to last timestamp: the whole wavefront |
| `i`, `us` | the step and its GPU time in microseconds |
| `groups`, `disp` | thread groups of its dispatches, and the dispatches: 1 or 2, more in a step with more than 65,535 filter intra blocks |
| `lists` | records of the main shader's lists by block area (64x64, 32x64/64x32, 32x32, 16x32/32x16, 16x16, 8x16/16x8, 8x8, 4x8/8x4, 4x4), then of filter intra; a chroma block is two records (U, V) |
| `y`, `c` | transform blocks of luma and chroma by kind: DC, V/H (angle 90 or 180), zone 1 (< 90 degrees), zone 2 (90 to 180), zone 3 (> 180), smooth (all three), Paeth, CfL, filter intra, intra block copy, inter-intra (`AV1_INTRA_KIND_*`) |
| `fdiag` | the longest serial chain of filter intra in the step: columns + rows - 1 of its largest block in 4x2 units (23 for 32x32), 0 without |

**Console runs.** The task lines of the A/B batches, with the timing added; each is a launch of its own
(the test player's log keeps the lines of every task):

```text
-i /streams/film_a.ivf -frate -1 -limit 1199 -queue_size 4 -progress -nopresent -gputime -output p010 -intrasteptime 476-505
-i /streams/film_a.ivf -frate -1 -limit 1199 -queue_size 4 -progress -nopresent -gputime -output p010 -intrastepmin 400
-i /streams/d2_300.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010 -intrastepmin 0
-i /streams/a1_8b4k_300.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010 -intrastepmin 0
```

`476-505` are the decoder frames behind output frames 478 to 500 of film_a, the heaviest second (hidden
frames 481-483, 489-491 and 497-499 have 450 to 540 steps each): about 8300 steps, 1.2 MB of lines.
`-intrastepmin 400` takes the heaviest frames of the whole film (about 50 frames, 3-4 MB). d2_300 and
a1_8b4k_300 with every frame with intra: about 2.6 MB and 0.9 MB. For the cost of the switch, the same
lines without the timing flags.

**The script.** `testing/steptime/steptime.py` (plain Python 3) reads the lines from any log:

```sh
python3 testing/steptime/steptime.py fit player.log --save console.json   # the cost model, with the fit
python3 testing/steptime/steptime.py report player.log --model console.json --frames 5 --slowest 10
python3 testing/steptime/steptime.py predict --model console.json local.log # a run anywhere: estimates
```

- `fit` fits the time of a step (first steps left out) as a fixed cost, plus a cost per thread group,
  plus a cost per diagonal of the longest filter intra chain, plus a cost for each kind the step has at
  all (a step lasts as long as its slowest group, so a kind adds once, not per block), plus a cost for a
  10-bit frame; non-negative least squares. A term that is the same in every step (one bit depth, a kind
  every step has) cannot be told from the fixed cost and is not fitted. It also fits a frame model,
  `ms = a * steps + b * thread groups + c * dispatches`, the counts of the `GPUTIME frame` lines.
- `report` prints, for the heaviest timed frames, the steps, the median and slowest step times, the share
  of the fixed cost, the time of the steps by what dominates them (by the model), and the slowest steps
  with what they hold.
- `predict` estimates the intra time of each frame on the console with a saved model: from STEPTIME lines
  of a run anywhere (a local run under WARP or lavapipe has the same steps and counts; its times are not
  used), or, without them, from the `GPUTIME frame` lines of `-gputime -progress` (steps, groups,
  dispatches). So a delegate can run a change locally with `-intrastepmin 0` and compare the estimate with
  the same run of main before the console.

`sh testing/steptime/run.sh` is the script's self-test (CI, `testing/precheck.sh`): the parser and the fit
on made-up steps with known costs.

## CDEF v2 run (`-cdefv2`)

In the first timing run, upstream's CDEF shader was the largest GPU stage on 4K
10-bit streams. The 64×64 CDEF v2 shader took 5.5 to 7.2 ms per 4K 10-bit frame
on the console, down from about 52 ms, with identical frame MD5s. The current
default, `cdef_filter_v3.hlsl`, uses 64×32 groups and two lanes per 8×8 block.

Upstream's `cdef_filter.hlsl` (`-cdefv1`) and `cdef_filter_v2.hlsl` (`-cdefv3legacy`) are
retired, with their flags ([Retired switches](#retired-switches)); `-cdefv2` is still
accepted and changes nothing. The task's log says:

```text
CDEF shader: cdef_filter_v3 (default)
```

The rest of this section is the record of the v1/v2 A/B, with the task lines of then.

### What changed in the shader

The default splits 64×64 luma regions into two 64×32 groups that use the same CDEF
strength index. Two lanes share direction search for each 8×8 luma block. The group
copies its portion when both strengths are zero, and skips direction search for blocks
without primary strength. The earlier 64×64 implementation assigned the whole 8×8 block
and its chroma to one lane. The 64×32 groups cut CDEF time from 2.41 to 1.87 ms per
frame in the 4K console run.

### Timing: old against new

Both lines in `args_av1.txt`, same clip, same settings; the only difference is the flag:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv1
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent
```

Compare the `gpu cdef` row of the two summaries' stage tables, then `gpu busy` and the
"per OUTPUT frame" line. Every other GPU stage should be unchanged between the two tasks.

### Same output: md5 of every frame

Upstream's player can write one md5 per decoded frame and check a later run against
that file. First task: the original shader writes the reference. Second task: the new
shader is checked against it. A reference that does not come from this decoder at all is
better where one can be made: see [md5 references from dav1d](#md5-references-from-dav1d).

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -cdefv1 -save_md5 /streams/<clip>.ivf.md5
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -md5_frame_check
```

- `-save_md5` takes a path below LocalState, like `-i`. `-md5_frame_check` takes no
  value and always reads `<stream path>.md5`, so the saved file must have exactly the
  stream's name plus `.md5`, next to the stream.
- Use the same `-limit` in both tasks. The checker does not guard against a reference
  file with fewer frames than it decodes.
- `-save_wrong_yuv <dir>` (with `-md5_frame_check`) writes every frame whose md5 differs
  to `<dir>/<stream>_<frame>.yuv` below LocalState (planar, 16 bits per sample for
  high bit depth, no header), for a pixel diff against the reference decoder. Create the
  directory first.
- **Save and check in separate launches.** Up to package 0.2.6.0 the saver's file was not
  closed when its task ended, so a check task in the same `args_av1.txt` read only the
  first ~8 KB (about 210 frames). Past that point the checker either reported errors with
  an empty expected value (`Avaiting  In real ...`) or crashed without a log line. The
  file is now closed at the end of its task (the task's md5 state is released there, see
  [Memory after a decoder is destroyed](#memory-after-a-decoder-is-destroyed)); a save and
  a check in one launch have not been run on the console yet, so until one has: run the
  save task, let the app exit, then launch again with only the check task.
- The result is in the log when the second task ends: `MD5 is OK`, or
  `MD5 checksum errors in N frames` with one `MD5 checksum error in <n> frame` line
  per bad frame. Later frames are predicted from earlier ones, so one wrong CDEF
  output shows up as errors from that frame on.
- Both flags read every frame back from the GPU. Do not combine them with `-gputime`
  for timing numbers.
- With `-try10x3` the saver and the checker both hash the unpacked 16-bit samples (the saver
  hashed the packed words up to 2026-11-12, so a file it saved then does not check).
- A check fails, and does not report `MD5 is OK`, when the reference file is missing or
  empty, when the stream puts out more frames than the reference has lines, and when the
  task ended with a decode error, also if every frame up to it matched.

The md5 covers the visible picture after all later stages (loop restoration, film
grain). Run it on at least one 8-bit and one 10-bit clip.

### md5 references from dav1d

The reference of an md5 check no longer has to come from a `-save_md5` run of the
original shaders. `ffmpeg -c:v libdav1d -i <clip>.ivf -f framemd5 -` prints one line per
output frame, and the md5 in it (the sixth comma-separated field) is the player's md5 of
that frame: both hash the visible samples of the luma plane and then of the two chroma
planes, row by row, two bytes a sample (low byte first) above 8 bits. Verified for 10-bit
4:2:0: the dav1d reference of a 300-frame 4K 10-bit clip is byte for byte the file the
player saved with the original shaders.

`testing/md5ref/make_md5_ref.sh` writes the file in the player's format:

```sh
sh testing/md5ref/make_md5_ref.sh <clip>.ivf        # every frame: <clip>.ivf.md5
sh testing/md5ref/make_md5_ref.sh <clip>.ivf 300    # the first 300, for -limit 300
```

It needs an ffmpeg with libdav1d and nothing else; no media is in the repository. The
format is what `-save_md5` writes: one line per output frame in output order, the 32 hex
digits, three spaces, the frame number counted from 0, CRLF. Upload the file next to the
stream as `<stream name>.md5` and run only the check task:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -md5_frame_check
```

- **Prefer it to a `-save_md5` reference.** It is independent of this decoder (a
  `-save_md5` reference only shows that two configurations of it agree), it needs no
  console run and no separate launch for the save task, and it exists for streams the
  original path cannot decode, such as the streams with hidden frames that hung the
  player (see [Hidden frames](#hidden-frames-show_existing_frame)).
- It is one line per frame the stream outputs, in output order: a frame that is decoded
  but not shown has no line, a frame shown with `show_existing_frame` has one.
- dav1d applies film grain, as the decoder does at output.
- Not for a task with `-start` (the reference has to begin at that frame) and not with
  `-try10x3`.
- Checked here for 8-bit and 10-bit 4:2:0 against a hash of ffmpeg's raw output. Only the
  10-bit case was compared with a file the player saved.
- **A stream whose frames change size** (reference scaling, or a new size at a key frame) is
  hashed frame by frame at the size each frame has: the script passes `-noautoscale` to
  ffmpeg. Without it ffmpeg scales every frame to the size of the first one, and such a
  reference reports every frame of another size as wrong whatever the decoder does. A
  reference made by the script before it had `-noautoscale` is wrong for such a stream, and
  only for such a stream: make it again.

### Host-side comparison of the two shaders

`testing/cdef_check` compiles both `.hlsl` files as C++ (attributes and semantics
stripped by `sed`, nothing else changed) and runs them the way a dispatch does, with
all threads of a group stopping at each barrier. It builds frame buffers with the
decoder's layout, fills them and every input with random and edge-case data, runs both
shaders and compares the **whole buffer**, padding included. It covers 8-bit and high
bit depth, frame sizes that are not multiples of 8 or 64, missing strength indices,
skipped blocks and all strength and damping values. A second pass changes one tap
weight in a copy of the new shader and requires the comparison to fail.

From the repository root (needs `g++`, no GPU):

```sh
sh testing/cdef_check/run.sh --mutate
```

It checks direction and in-frame filtering against a scalar AV1 model, frame pool bytes
against `cdef_filter.hlsl`, and GPU strength and skip lists against the CPU rules.
The per-frame MD5 run checks the compiled shaders on the console.

### Shader listings in the artifact

The default package includes the DXIL listings for both shaders under `shader-survey/asm/`.
CI checks that their bytecode is in the packaged library.

The table records static counts from the earlier FXC build with Windows SDK `10.0.26100.0`.

| | `cdef_filter.hlsl` | `cdef_filter_v2.hlsl` |
| --- | --- | --- |
| Thread group | 4, 4, 8 | 8, 8, 1 |
| Instruction slots | 1160 | 3223 |
| Temp registers | 10 | 29 |
| Indexable temps | 1: `x0[120]` (`partial[8][15]` of the direction search), 227 instructions use it | none |
| Immediate constant buffer | yes, read at 4 places | no |
| Group shared memory | 12,224 bytes per 32x32 | 15,552 bytes per 64x64 |
| Barriers | 5 | 1 |
| Loops | 22 | 9 |

The new shader is longer because its direction search and its four-sample filter are
unrolled; what a thread executes is shorter. In the upstream listing the direction
search loop reads and writes the indexable temp 16 times per sample with a computed
index, 64 samples per block.

## Intra v2 (retired, `-intrav2`)

In the timing runs with `-cdefv2`, intra prediction took 14 to 21 ms per frame on average
on 4K 10-bit streams and 59 ms on a key frame, while the per-frame lines showed 80 to
190 wavefront iterations on inter frames and 863 on the key frame. Intra v2 was a
replacement measured against it: bit-exact on the console, but 2.3 to 2.4 times slower
(intra 13.1 → 31.7 ms and 21.2 → 49.7 ms a frame on two 4K 10-bit 40 Mbps clips;
[gpu-av1-decoder.md](gpu-av1-decoder.md#step-1b-intra-v2-2026-11-11-negative)). The flag, its
pipelines (`intra_v2`, `intra_v2_hbd`, and `intra_main` / `intra_main_hbd`, which only its frames
with intra block copy still took), its buffers and `Rav1gSettings::intra_v2` were retired in
0.8.0-alpha.3 ([Retired switches](#retired-switches)); the shaders and the scheduler were the
reference of `testing/intra_check` until 0.9.0-alpha.10, and are in the git history since.

### What it was

Upstream gives every intra transform block a wavefront iteration of the **whole frame**
(one more than the highest iteration among the neighbours it reads) and runs, per
iteration, one dispatch of `intra_main`, one of `intra_filter` if the iteration has
filter-intra blocks, and a UAV barrier. A key frame of small blocks needs hundreds of
such rounds, each of them a few small dispatches that the GPU has to finish before the
next one may start.

| | upstream (`intra_main` + `intra_filter`) | `intra_v2` |
| --- | --- | --- |
| Schedule | one wavefront iteration of the frame per round | a block gets a **step** (round of dispatches) and a **pass** (round inside a thread group). The step only rises where a block reads from another 64x64 region; neighbours inside a region are ordered by passes |
| Per round | 1 or 2 dispatches (two pipeline states) and a UAV barrier | 1 dispatch (more only when the regions of a step differ a lot in pass count) and a UAV barrier |
| Thread group | `intra_main`: 256 threads, a thread is one row of 4 pixels, blocks packed by size. `intra_filter`: 64 threads per block | 384 threads: one 64x64 luma region and its two chroma regions, a thread is one 4x4 cell (16 pixels) |
| Waiting | 12 group syncs per group in `intra_main`; none across groups | 2 group syncs per pass; none across groups. No thread ever waits for another group |
| Edge pixels | loaded, corner-filtered, edge-filtered and upsampled in stages through group memory, a sync after each stage | each pixel evaluates the edge samples it needs as a function of the frame buffer |
| DC and CFL sums | every thread sums the whole edge; CFL average by a tree reduction that relies on the threads of a wave running in lockstep | one partial sum per cell in group memory, added up after a sync |
| Filter intra | separate shader, relies on 64 threads running in lockstep | cells of the same group, one anti-diagonal of cells per pass |
| Host, per frame | clears the iteration grid (5 bytes per 4x4 of the frame) and scans it for every block | scans a cell map for the same neighbours; the map is not cleared per frame (entries carry a frame stamp); one sort of the region list |

The block records were the ones `gen_pred_blocks.hlsl` wrote for the other path
(with `-intrav2` every block was "iteration 0" for it). The path bound two more
buffers: the cell map with the region list, and the block map. The scheduler was a
header (`intra_v2_sched.h`) with a port in the host.

Group syncs inside a loop are only legal when the loop count is the same for all
threads, so all groups of a dispatch run the pass count of the busiest region; regions
with far fewer passes are dispatched separately within the step.

### Intra timing fields

`-gputime` reports what drives the cost of the intra stage. In the per-frame lines (with
`-progress`):

| Field | Meaning |
| --- | --- |
| `iters` | last wavefront iteration; the count is `iters + 1`, -1 means no intra block |
| `idisp` | `Dispatch` calls of the intra stage |
| `ibarr` | UAV barriers of the intra stage (one per iteration or step) |
| `igroups` | thread groups dispatched |
| `ipasses` | thread groups times the passes they run; equal to `igroups` since the wavefront kernels run one pass (`-intrav2`, whose groups ran several passes of two group syncs each, is retired) |

and one line in the summary, over the measured frames that have intra blocks:

```text
GPUTIME intra stage per frame with intra: dispatches mean 14.2 max 131, UAV barriers mean 12.8 max 127, thread groups mean 310 max 6120, passes per group 1.0
```

The counters are plain integers kept by the host; without `-gputime` nothing is reported.

### Host-side comparison of the intra shader

`testing/intra_check` compiles `intra_pred.hlsl` and `intra_pred_hbd.hlsl` as C++ (attributes, semantics
and register bindings stripped by `sed`) and runs them on generated frames. What must come out is worked
out by `spec_intra.h`, the text of the specification as code, one sample after the other (AV1 7.11.2, 7.11.5,
7.11.3.4, 7.11.3.14, 7.12.3). (Until 0.9.0-alpha.10 the references were intra shaders of earlier versions,
`intra_v2` among them.)

- frames are built from random AV1 partition trees (64 and 128 superblocks, all
  partition types the generator knows: none, split, horizontal, vertical and the two
  4-way ones; forced splits at the frame edge), up to 2 x 2 tiles, frame sizes that are
  not multiples of 64, with intra, inter and inter-intra blocks mixed;
- every luma and chroma mode: DC, the eight directional modes with all angle deltas,
  the smooth modes, Paeth, CFL with all alpha values, filter intra with all five filters,
  palette blocks (which are skipped), with and without residual, edge filter strengths,
  edge upsampling, top-right and bottom-left availability, transform splits;
- what the host and `gen_pred_blocks.hlsl` find out about a block (its edges, the step of the wavefront, its list) and
  the dispatches of a step come from ports of that code, the block's record from the shader's own function
  (`intra_record.h`), and the lookup tables from the decoder's sources;
- a thread group is emulated with one fiber per thread. Group syncs block until all
  threads arrive, and between two of them the threads take turns in an order drawn anew every time.
  Group memory starts as garbage, different in every run, and records who reads and writes each word;
- the **whole frame buffer** is compared, 8-bit and 10-bit;
- the frame buffer is watched for what would depend on GPU scheduling: a word that one thread group reads
  and another one of the same step writes, and a word written twice in a step. Any of these, an access outside a
  buffer, a race in the group memory or a group sync not reached by all threads fails the check. Next to a
  block without neighbours lie samples of another tile, so that one read by mistake shows;
- besides the frames: intra block copy for every size, with whole and half samples, and filter intra with
  every combination of extremes of its seven input samples, for each of the five filters;
- every kind of prediction, every size and what the edges of a frame bring about must occur in the frames, or the
  check fails;
- `--mutate` then breaks one detail at a time in a copy of the shader or of the function that makes the records
  (a rounding, a tap, the strength of the edge filter, the Paeth tie, a group sync, the threads behind the last
  block of a list, ...: 31 copies) and requires every such copy to be rejected, each for its reason.

From the repository root (needs `g++`, no GPU):

```sh
sh testing/intra_check/run.sh --mutate
```

It reports one `mutant rejected as expected` line per mutation. `--layouts <n>` behind it says how many
partitions of a frame it goes through (120; 400 in CI).

Not covered by this check: the compiled shaders and the real GPU (that is the md5 run, and the console's compiler has
taken a branch of this very shader the wrong way,
[gpu-av1-decoder.md](gpu-av1-decoder.md#a-branch-the-consoles-compiler-takes-the-wrong-way-2026-12-23));
`gen_pred_blocks.hlsl` itself and the decoder's `has_top_right`/`has_bottom_left` tables
(the generator treats a neighbour as available whenever it was decoded earlier, which
includes every case of the tables); frames larger than about 380 pixels a side.


## The intra shader

Since 0.9.0-alpha.10 `intra_pred.hlsl` (8 bits) and `intra_pred_hbd.hlsl` predict every intra block that has no palette, with
one dispatch for each step of the wavefront. How they work, what they were measured at and what else was tried is in
[gpu-av1-decoder.md](gpu-av1-decoder.md#intra-prediction-by-one-shader-for-each-step-2026-12-23). A change of them is checked with

1. `sh testing/intra_check/run.sh --mutate` ([above](#host-side-comparison-of-the-intra-shader));
2. the vectors on WARP (CI);
3. the md5 lists **on the console, before any timing there is believed**: its shader compiler has made wrong
   pictures of a form of this shader that was right everywhere else, and the wrong one was faster.

### The 10-bit shader before it

`intra_main_hbd` (until 0.9.0-alpha.9) loaded both edges and prepared the corner in front of its first group sync, filtered and
upsampled in registers, and had three syncs where its predecessor had twelve. Large DC and CFL sums were taken by a
wave when it had all threads of the transform.

On the console (2026-11-18, package 0.2.218 against 0.2.220's default path, the same session after a
restart, three runs of 300 frames each, the mean; the md5 set of 15 streams is unchanged):

| Clip | `gpu intra`, ms (mean / median / p95) | GPU busy, ms | fps |
| --- | --- | --- | --- |
| `j4k40` | 11.49 / 8.56 / 25.4 → 7.09 / 5.30 / 15.7 | 18.6 → 14.2 | 53.7 → 64.5 |
| `d2_300` | 1.70 / 0.52 / 8.1 → 1.36 / 0.32 / 7.0 | 9.97 → 9.63 | 58.0 → 58.6 |

No other stage, the recording thread and the device buffers changed. `j4k40` was then bound by the
parse threads, no longer by the GPU. A second shader with the same three syncs but its loads in
front of the first and twice the group memory (21 KiB, behind `-parseopt intralean` on a branch
that was not merged) was slower than the default on the same console: `j4k40` intra 12.39 ms,
51.4 fps.

## Deblocking checks

With stage dumps, compare `lf_blocks`, `lf_vert` and `lf_horz` in that order. The GPU timing
stages are `lf_gen`, `lf_vert` and `lf_horz`.

Run `sh testing/loopfilter_check/run.sh --mutate` for scalar references for
the edge lists and the filter stages. The check covers both bit depths, the vertical pass and
all three horizontal schedules. All 64x64 areas of a plane are filtered in one vertical pass, so
two thread groups can write one word (two samples each, only with 8 bits): the check says who writes
which bits of every word, and runs each picture again with noise in what a group reads of
another one's samples.

## Intra optimisation A/B (`-intraod`)

`-intraod` is retired ([Retired switches](#retired-switches)), and `-intraopt` is accepted and changes
nothing. The kernels of both sides left with 0.9.0-alpha.10 ([The intra shader](#the-intra-shader)). The rest of
this section is the record of the A/B.

Use the same build and task settings on both sides of the comparison.

| Flag | Main intra kernel |
| --- | --- |
| Default or `-intraopt` | DXC `-O3` with guarded DC/CFL wave reductions, prefetching and single-edge dependencies |
| `-intraod` | Conservative wavefront with DXC `-Od` for `intra_main_legacy` and `intra_main_hbd_legacy` |

The player logged the selected kernel, and `rav1g-dec` accepted the same flags.

For timing, append `-progress -gputime -nopresent` to both tasks and compare intra time,
GPU busy time, and recording time. For validation, use `-md5_frame_check` in separate
launches with the same reference and limit, on 8-bit and 10-bit streams. Include
chroma-from-luma and frames with small blocks.

### Historical FXC console result (2026-11-11)

Package 0.2.3.0 (run 43008653829), 4K 10-bit, 1 tile, 300 frames, all tasks with `-cdefv2`:

| Clip | `gpu intra` `/Od` ms | `gpu intra` `-intraopt` ms | md5 with `-intraopt` |
| --- | --- | --- | --- |
| SVT low-delay 40 Mbps | 13.68 | 13.95 | wrong on all 300 frames |
| Jellyfin 40 Mbps | 21.21 | 21.30 | wrong on all 300 frames |

- **No speed gain.** The intra stage time is the same within noise, as are dispatches,
  barriers and thread groups. The driver compiles the DXBC to GPU code with its own
  optimiser either way, so FXC's `/Od` costs nothing here. The stage is bound by the
  latency of its wavefront steps (about 0.11–0.16 ms per step), not by instructions.
- **Wrong output, and not deterministic.** Both clips fail from the first (key) frame. Two
  check runs of the same clip agree on none of the 300 frame md5s, so the optimised
  bytecode has a timing-dependent race rather than a fixed miscompile. A control task with
  the same build and no `-intraopt` gives `MD5 is OK` on both clips.
- The likely reason upstream disabled optimisation for this shader is this broken output.
  The listings show two candidates: FXC drops the group sync at `intra_main.hlsl:300`
  (between the left edge-filter stores and the above upsampling loads), and the CFL
  reduction relies on 64 threads running in lockstep with only `GroupMemoryBarrier()`.
  Neither is confirmed.
- Both clips used the 10-bit shader.

## Parser (`-parser`)

**The flag is gone since package 0.2.159.** The decoder reads every stream with the parse pass of
rav1d ([phase2-rav1d.md](phase2-rav1d.md)); the entropy decoder of libaom, which `-parser c` chose
up to package 0.2.157, is no longer in the library
([step 6](phase2-rav1d.md#step-6-the-c-parser-leaves)). A task line with `-parser` is an error of
the task (an unknown flag), also with `-parser rav1d`: remove it from task files.

What a log says: `Parser: the parse pass of rav1d`, and the switches of its parse in the next line.
What was measured with the two parsers on the console is in
[phase2-rav1d.md](phase2-rav1d.md#console-after-step-3-rav1d-is-the-default): 19.5 against 24.5 to
25.2 frames per second on `j4k40` with one frame in parse, which is why rav1d became the default,
and 45 to 49 with two frames in parse and the pools.

- A damaged stream ([phase2-rav1d.md](phase2-rav1d.md), "A damaged stream"): the call for the
  damaged frame fails with `Failed to decode tile data: ...` and its reason, or with `The temporal unit
  could not be parsed: ...` when a header or an OBU of it cannot be read, and so does the call of a later
  frame that refers to it; with `-continue_on_error` each is one counted error. Every frame that comes out
  is right, and all are again from the first frame whose references are whole, at the latest the next key
  frame.
- `-t <n>` is the number of threads for the tiles of a frame and for the frames in parse
  ([Frames in parse](#frames-in-parse--parseframes)).

### Switches of the parser (`-parseopt`)

rav1d's parse has switches: ways of doing the same parse, kept as switches so that one launch can
time the parse with and without each on the same stream. The output is the same with every one of
them. Four are on by default; why each exists and what it changed where it was measured: [phase2-rav1d.md](phase2-rav1d.md#where-the-time-goes).

| Word | Default | Effect |
| --- | --- | --- |
| `nolfmask` | on | rav1d does not fill the masks and levels of its own loop filter, which nothing here reads. |
| `tilethread` | on | A tile stays on the thread it is on between its superblock rows. Without it the tile goes back into the parser's queue after every superblock row, and the next row runs on whichever of the `-t` threads takes it. |
| `gpucdef` | on | The two lists CDEF reads (the strength index of every 64x64 block, the skip flag of every 8x8 block) are written by a pass of the frame's command list in front of CDEF (`cdef_lists.hlsl`, the GPU stage `cdef_lists` of `-gputime`) and not by the thread that records the frame (`cpu rec_cdef_lr`): 3.0 ms a frame of `j4k40` off that thread for 0.24 ms of the GPU on the console, 2.2 % more frames a second ([phase2-rav1d.md](phase2-rav1d.md#records-written-once-and-the-lists-of-cdef-on-the-gpu-2026-11-16)). The same lists. Read when the decoder is created: the two buffers of a slot are then of the type `HostRW`. |
| `time` | off | With `-gputime`: the calls of the sink are timed (`sink_calls`, below). Two readings of the processor's time stamp counter per block and per transform block. |
| `gpugrid` | on | The mode info grid of a frame (for every 4x4 unit the record of its block, 1.98 MiB a 4K frame) is built by a pass of the frame's command list from the frame's mode info records (`mi_grid_build.hlsl`, in front of every stage that reads the grid; its GPU time is in the stage `gen_blocks` of `-gputime`) and not written by the parse threads: `sink_grid` is then 0 and `sink_calls` smaller by it (1.18 ms a frame of `d2_300` and 1.11 of `j4k40` on the console before the switch). What the parse threads read through the grid they get from the edges of the tile. The same grid, records and lists. Read when the decoder is created: the grid of a slot is then a buffer a command list may write, and the decoder has the lists of CDEF by the GPU as with `gpucdef`, whatever the list says (`-parseopt none,gpugrid` too), because no thread of the CPU may read the grid ([phase2-rav1d.md](phase2-rav1d.md#the-grid-built-by-the-gpu-the-switch-2026-11-18)). |

`-parseopt <word>[,<word>...]` says which are on:

- Naming `nolfmask`, `tilethread`, `gpucdef`, `gpugrid`, `none` or `default` selects the default
  switches explicitly. `-parseopt none` clears all four. `-parseopt nolfmask,tilethread,gpucdef`
  keeps the sink-written grid. `-parseopt default` selects all four.
- `time` adds to the selection. `-parseopt time` times the defaults and
  `-parseopt none,time` times the parse with all four default switches off.
- Another word is an error of the task (`latelists`, `cleargrid`, `gridcheck` and `gpublists` were
  words until interface version 3, [Retired switches](#retired-switches); `stage` and `all` were words until package 0.2.138; the
  switch `stage` is gone, and so is `recordonce`, a word of package 0.2.196 alone: a mode info
  record written to its pool once, the slower way,
  [phase2-rav1d.md](phase2-rav1d.md#records-written-once-and-the-lists-of-cdef-on-the-gpu-2026-11-16)).
- Console timings are taken in the console's slow state, which it enters 10 to 15 seconds after the
  last controller input and in which playback runs: put a warm-up task in front
  ([phase2-rav1d.md](phase2-rav1d.md#console-after-step-3-rav1d-is-the-default)).

```text
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime -parseopt none
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime -parseopt tilethread
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime -parseopt nolfmask
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime -parseopt time
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime -parseopt nolfmask,tilethread
-i /streams/<clip> -t 6 -frate -1 -nopresent -gputime -parseopt time
```

The log has `Parser switches (-parseopt): ...` behind the `Parser:` line (`nolfmask tilethread gpucdef`
for a task without the flag, `none` with `-parseopt none`). A task with other switches than the task
before gets a new decoder.

The parser packs nonzero AC tokens in scan order in its scratch block and writes the
dequantized coefficients to the GPU records in scan order. In frame-parallel parsing,
an entropy row waits for the reference motion fields and the previous segmentation map
it reads. Each named reference is still checked for errors.

With more than one parse thread the block lists of a tile are counted a superblock row
behind the entropy decoder on parse threads that have no task, and the rest when the tile
is through, behind the save of the frame's CDFs
([phase2-rav1d.md](phase2-rav1d.md#the-block-lists-behind-the-entropy-decoder-2026-11-21));
the intra block lists in `intra_block_edges` over packed edges
([phase2-rav1d.md](phase2-rav1d.md#the-block-lists-on-the-cpu-2026-11-21)). Their A/B flags,
`-parselistslegacy` and `-intralistslegacy`, are retired
([Retired switches](#retired-switches)); `rav1g-parse-check` keeps `-listslegacy` and
`-intralistslegacy` for its own checks.

With rav1d's parse the `-gputime` summary splits the tile decode further. All three lines are parts
of `cpu entropy/tile decode, thread sum`, summed over the tile threads, and zero with `-parser c`
(the C parser does the same work without timers of its own):

| Line (timer) | Meaning |
| --- | --- |
| `cpu parse: block lists` (`sink_lists`) | the block lists of the prediction stages, counted from the mode info records superblock by superblock (or some superblock rows behind, see above) |
| `cpu parse: sink calls (-parseopt time)` (`sink_calls`) | with `time`: the calls of the sink, which write the mode info record and the grid of a block, the record of a transform block, the palette, and the per-superblock values |
| `cpu parse: of the calls, grid (-parseopt time)` (`sink_grid`), `cpu parse: of the lists, intra (-parseopt time)` (`sink_intra`) | with `time`: the parts of the two lines above that moving the grid and the intra lists to the GPU would take off the parse threads ([phase2-rav1d.md](phase2-rav1d.md), the design of the block lists on the GPU). Two more readings of the time stamp counter per block, one per block in the block lists. Not taken off the thread sum: they are inside the two above. |
| `cpu parse: thread sum less the above` | the thread sum less the block lists and less the sink calls. With `time` this is rav1d by itself, with the coefficients it writes straight into their buffer |

## Frames in parse (`-parseframes`)

With rav1d's parse a decoder can have more than one frame in parse
([phase2-rav1d.md](phase2-rav1d.md#step-4-frames-in-parallel)): the frames are parsed side by side on
the parser's threads, and a thread of the decoder records and submits them in decode order. The frames
that come out, and their order, are the same.

Since the pools ([phase2-rav1d.md](phase2-rav1d.md#step-5-the-pools), package 0.2.156.0) **a task
without these flags gets the library's defaults for the frame size**: one thread, one frame in parse
and two slots up to 2560x1440. Above that size the defaults are four threads, four frames in parse and four slots.

| Flag | Effect |
| --- | --- |
| `-parseframes N` | The decoder is asked for `N` frames in parse, 1 to 4 and never more than the threads (`-t`). Without the flag, or with 0: the library's default for the frame size, for a stream above 2560x1440 as many as the threads and slots allow (4), else 1. |
| `-t N` | The threads that parse: the tiles of a frame and the frames in parse. Without the flag, or with 0: the library's default, 4 above 2560x1440, else 1. |
| `-slots N` | As [below](#pipeline-slots-and-clears--slots--gpuclear--cpuclear--syncclear). Without the flag: four above 2560x1440, else one more than frames in parse, at most four. |

A frame in parse holds a pipeline slot, but no longer a share of the mode info and coefficient
buffers: all frames in flight take those in pieces from pools that hold the worst case of one frame.
So the decoder of two frames in parse is one slot larger than that of one, not two slots with their
shares. Device buffers, MiB (the `CONFIGURATION` line of `rav1g-dec`, `MEMORY decoder created` of the
player):

| Decoder | 1 frame in parse, 2 slots | 2 frames, 3 slots | 2 to 4 frames, 4 slots (the default above 2560x1440) |
| --- | ---: | ---: | ---: |
| 3840x2160 10-bit, before the pools (0.2.154) | 615.7 | (766.1 with one frame in parse) | 916.6 |
| 3840x2160 10-bit, before the memory reductions | 597.6 | 646.5 | 695.3 |
| 3840x2160 10-bit, the first releases (0.4.0) | 451.5 | 469.7 | 487.8 |
| **3840x2160 10-bit, now** | **352.7** | **357.6** | **362.5** |
| 1920x1080 10-bit, before | 166.9 | (207.9) | 248.8 |
| 1920x1080 10-bit, now | 117.2 | 125.0 | 132.9 |

**The budget guard still decides**, and since package 0.2.157 it wants a
[headroom](#the-headroom--headroom) behind the decoder (128 MiB since 0.2.159, 100 in 0.2.157): when the decoder of the frames in
parse would leave the app less, the decoder is created with fewer slots and frames in parse (four
slots, then two frames in parse on three slots, then one frame in parse on two slots), and the task
runs as it would with those flags. With 775 MiB left for the decoder, which is what the default
package had in 1 GiB before the memory reductions, three slots (646.5 MiB) left 128.5 MiB and
four slots (695.3 MiB) left 77.5 MiB. This is the log from that three-slot decoder:

```text
MEMORY headroom: 2 frames in parse on 2 threads with 3 pipeline slots (the default for 3840x2176): device buffers 646.5 MiB leave N.N MiB of the N.N MiB the application has left for the decoder, the headroom is 128.0 MiB: created as asked
MEMORY budget: device buffers 646.5 MiB + margin 48.0 MiB = 694.5 MiB, the application has N.N MiB left for the decoder: accepted; palette buffers on first use would add up to 72.5 MiB
MEMORY decoder created: 3840x2176 10-bit, slots 3, frame buffers 11 + 2 back buffers of 25346048 bytes (24.2 MiB) each; 49 device buffers, 677854464 bytes (646.5 MiB); host pool N of N bytes (N.N MiB) in use
MEMORY decoder created pools: mode info 2040 chunks of 256 records, 111.6 MiB; coefficients 2103 chunks of 7680, 61.6 MiB; transform block records 2040 chunks of 384, 12.0 MiB; a chunk is what a 64x64 area needs at worst, and the frames in flight take them in pieces as they are parsed
MEMORY decoder created per slot: 25850368 bytes (24.7 MiB) in 10 own buffers, and nothing of the pools; a slot above 2 also adds one frame buffer, 24.2 MiB
MEMORY decoder created: threads 2, frames in parse 2, slots 3, device buffers 646.5 MiB
Frame slots: 3
Frames in parse: 2 on 2 parser thread(s) (the library's default for the frame size)
```

and where it would not leave the headroom (`-slots 4` in 1 GiB):

```text
MEMORY headroom: 2 frames in parse on 2 threads with 4 pipeline slots: device buffers 695.3 MiB would leave N.N MiB of the N.N MiB the application has left for the decoder, less than the headroom of 128.0 MiB (asked for 300 ms): not created so
MEMORY headroom: 2 frames in parse on 2 threads with 3 pipeline slots: device buffers 646.5 MiB leave N.N MiB of the N.N MiB the application has left for the decoder, the headroom is 128.0 MiB: created in place of 2 frames in parse on 2 threads with 4 pipeline slots
MEMORY decoder created: threads 2, frames in parse 2, slots 3, device buffers 646.5 MiB
```

When the decoder is released it says what the pools were used for:

```text
MEMORY pools: the most in use at once: mode info 188 of 2040 chunks (9 %), coefficients 209 of 2103 chunks (10 %), transform block records 196 of 2040 chunks (10 %); a tile waited for a chunk 0 times for the GPU to finish an older frame and 0 times for a frame in parse in front of its own
```

A wait there is a parse that found a pool empty, or had to leave a frame in front what that frame
could still need; the timer of it is `cpu wait_sec_slot` (it was the wait for a second slot).
`-parseopt poolwait` is a test switch that makes every frame wait behind its first piece of a pool
while an older frame holds one (same frames; never for a timing).

The player creates a decoder of its own when `-parseframes` differs from the task before, as for
`-t` and `-slots`.

What a timing run of a task with more than one frame in parse means: `cpu entropy/tile decode, wall`
and `thread sum` are the parse of a frame as before (the frames overlap now); `cpu decode thread,
setup to submit` is the time from the begin of a frame's setup to its submission, in which the frame
also waits for its turn behind the frames before it, so it is no longer what one thread did; `decode
call` is what the call took, which is the setup of the frame and the wait for a free place in parse.
The frames per second (`wall between decoded frames`, `wall between output frames`) are the result.

### Console: the task lines

All with the default package (`uwp_dx12_player_<version>.0_x64.msix`, 1 GiB), in the slow state,
timing behind a warm-up task.

**Same output**, the md5 set with the new defaults: for every clip of the set, in launches of their
own as [above](#same-output-md5-of-every-frame-3). No `-t`, no `-parseframes`, no `-slots`: a 4K clip
then has two frames in parse on two threads and three slots, the others one:

```text
-i /streams/<clip>.ivf -frate -1 -queue_size 4 -progress -nopresent -md5_frame_check
```

**Timing**, one frame in parse against two, for `j4k40` and for `d2`, each block in one launch:

```text
-i /streams/<clip>.ivf -t 2 -parseframes 1 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -slots 4 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -t 6 -parseframes 1 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
```

The first line is one frame in parse on two threads and two slots (597.6 MiB); the second is the
default, two frames on two threads with three slots (646.5 MiB); the third is the default with a
fourth slot, two frames on the GPU side, which is what 0.2.153 and 0.2.154 timed (695.3 MiB now).
Where the fourth slot leaves the headroom (the `hevcPlayback` package) the difference between the
second and the third is what the third slot's absence costs; in 1 GiB the guard gives the third task
three slots since 0.2.157, so it is the second task again (0.2.156 created the four slots there and
ran at 19.5 fps, see [the headroom](#the-headroom--headroom)). The last two are the same with six threads. To read: the frames per second, `cpu
entropy/tile decode, wall` and `thread sum`, `gpu busy`, and the waits (`cpu wait_slot`, `cpu
wait_sec_slot`, `cpu wait_output`). The `Frames in parse:` and `Frame slots:` lines of each task say
what the decoder had.

**Package 0.2.159** (the C parser gone, the headroom 128 MiB): the md5 line above for the set, and
the second, the third and a `-parseframes 1` line of the timing block; what the guard should decide
for each is in [phase2-rav1d.md](phase2-rav1d.md#step-6-the-c-parser-leaves).

**Memory against 0.2.154**: the lines of the second and of the first task above, for a 4K 10-bit
clip. To compare: `MEMORY frames in parse` (0.2.154 in 1 GiB: 916.6 MiB did not fit, one frame in
parse; now 646.5 MiB fit), `MEMORY budget`, `MEMORY decoder created` (device buffers 646.5 against
615.7 MiB of the decoder 0.2.154 ran with in 1 GiB, and 597.6 against 615.7 with `-parseframes 1`),
the `MEMORY app` lines after the creation and at the first frame (the app's memory, of 1024 MiB), and
`MEMORY pools` at the release (how full the pools were, and whether a tile waited).

## Inter fast path (retired, `-interfast`)

With `-interfast` the blocks with one reference and the averaged or distance-weighted compound blocks
were listed by the fraction of their motion vectors (AV1 7.11.3.4: a copy, one filter pass or two),
and the class-specific kernels `inter_fast.hlsl` and `inter_compound_fast.hlsl` did only the filter
passes a class needs; `-interfastlists` put the size-list shaders on the same lists, and
`-interfastmode <n>` combined the two. Bit-exact, but not the lever it was meant to be: on the console
(package 0.2.45.0, 4K, 300 frames) the inter stage took 7.2 → 9.5 and 11.0 → 12.4 ms on the two SVT-AV1
clips, 19.2 → 19.5 ms on a third and 54.0 → 48.4 ms only on the compound-heavy film grain clip
([gpu-av1-decoder.md](gpu-av1-decoder.md#console-results)); it stayed off by default. The default
size-list shaders (`inter_main_v2`, `inter_compound_v2`) choose the passes a vector needs from the
record themselves.

Retired in 0.8.0-alpha.3 ([Retired switches](#retired-switches)): the flags, the lists by class, the
pipelines `inter_fast`, `inter_compound_fast` (each with its 10-bit build) and `gen_pred_blocks_fast`,
and the room in the block maps a decoder created for the path had (1984 bytes per tile the decoder size
can have and pipeline slot, 3.9 MiB a slot at 4K; the default decoder never had it). The sections of
the breakdown by class keep their places and have no dispatches. `testing/inter_check` holds the
default kernels against libaom for every block size and every class of fraction, as before.

## Pipeline slots and clears (`-slots`, `-gpuclear`, `-cpuclear`, `-syncclear`)

With CDEF v2 the CPU decode thread and the GPU need about the same time per 4K frame, and
both vary from frame to frame. The decoder has two pipeline slots, so only two frames can
be between the start of their CPU decode and the end of their GPU work: whenever one side
is slower for a frame, the other waits (`wait_slot` on the CPU side, the idle gap on the
GPU side). The decode thread of upstream also clears about 7.5 MB of the slot it has just
taken before it can start a frame. These flags say how deep the pipeline is and what
happens to those clears. None of them changes the decoded output.

| Flag | Effect |
| --- | --- |
| `-slots N` | The decoder is created with `N` pipeline slots, `N` = 2, 3 or 4. Default 2; a task with [`-parseframes`](#frames-in-parse--parseframes) and no `-slots` gets the slots of its frames in parse. Any other value is refused: the task is skipped with `Invalid arguments string. -slots N is not allowed: the decoder takes 2 to 4 slots.` |
| (no flag) | **No grid of a slot is cleared for a frame** (since package 0.2.146.0): the wavefront of intra prediction is kept in a few KB at the edges of the tiles, and the mode info grid is kept from frame to frame (rav1d's parse). See [Clears](#clears). |
| `-gpuclear`, `-cpuclear` (`-asyncclear`), `-syncclear` | Retired with interface version 3 ([Retired switches](#retired-switches)): they kept the wavefront in the slot's grid and had it cleared for every frame by the GPU, the completion thread (the default of packages 0.2.140 to 0.2.144) or the decode thread (the default up to package 0.2.139, and what upstream does). |
| `-nofitsize` | The decoder is created for 4096x2176 10-bit whatever the stream is, as it was up to package 0.2.7.0. Without it (the default) the decoder is created for the stream's largest frame size and bit depth, which makes every buffer smaller; see [Decoder size](#decoder-size--nofitsize). `-fitsize` is still accepted and changes nothing. |
| `-lowmem` | All three memory reductions: one back buffer shared by all frames and the mode info pool at half (the two of the default), and the smaller coefficient pool, which both start smaller still; see [Smaller decoder](#smaller-decoder--lowmem). |
| `-lowmemparts N` | Exactly the reductions in `N`, the sum of 1 (shared back buffer), 2 (the mode info pool at half), 4 (a coefficient pool of four fifths, 12.0 MiB less at 3840x2176, [memory.md](memory.md#the-coefficient-pool-at-four-fifths-candidate-6); a pool grows for a frame that needs more, and with 2 and 4 together the decoder begins with smaller ones, [memory.md](memory.md#small-pools-first)) and 32 (the frame buffer bound at the recording: with more than one frame in parse a frame takes its frame buffer when it is recorded, and the pool has 10 frame buffers where three slots have 11; only together with part 1, in the default above 1920x1088 since package 0.2.191 and not in `-lowmem`, [memory.md](memory.md#the-frame-buffer-bound-at-the-recording-candidate-5)). Without the flag the library chooses by the decoder's size: 1 up to 1920x1088, 39 above (35 above in packages 0.2.191 and 0.2.192, 3 in packages 0.2.186 to 0.2.190, 1 at every size up to package 0.2.185). A value that is given is taken as it is at every size: `-lowmemparts 1` is the mode info pool of the worst case, `-lowmemparts 0` none of them, `-lowmem` is `-lowmemparts 7`, `-lowmemparts 35` is the default of a 4K decoder with the frame buffer bound at the recording, and `-lowmemparts 39` that default with the coefficient pool at four fifths (to compare with the default on the console). |
| `-headroom N` | The MiB the [budget guard](#the-headroom--headroom) should leave free behind the decoder of this task; a decoder that would leave less is created with fewer slots and frames in parse. Default 0: the library's 128. 48 or less: only the guard's margin, as up to package 0.2.156. |
| `-noguard` | The decoder of this task is created without the [budget guard](#budget-guard-memory-refused). Only for the test described under [Memory after a decoder is destroyed](#memory-after-a-decoder-is-destroyed): a creation that does not fit loses the D3D12 device for the rest of the launch. Has no effect on a task that reuses the decoder of the task before. |
| `-budget N` | Only where the system gives the app no memory limit, which is the player's decoder code in `rav1g-dec -playersmoke` (CI on WARP): a model of the app's memory takes the place of `Windows::System::MemoryManager`, with a limit `N` MiB above what the process uses without a decoder, so the budget guard, the settle wait and the credit of a released decoder run there too; see [The app's memory as a model](#the-apps-memory-as-a-model--budget--retain). In the app the flag does nothing (one log line says so). |
| `-retain N` | With `-budget`: a destroyed decoder leaves up to `N` MiB of its device buffers charged to the app until the next decoder exists, which is what the console does. |

Without any of them the decoder has two slots, clears no grid of a slot, is sized for the
stream and shares one back buffer (see
[Defaults and opt-out flags](#defaults-and-opt-out-flags)). The flags are independent of each
other and of `-gputime`, `-nopresent` and the md5 flags.

**Console results so far (2026-11-11, package 0.2.5.0, app mode, both 4K 10-bit clips):**

- A console app has a memory limit of **1024.0 MiB** (`Windows::System::MemoryManager`),
  and the decoder's D3D12 buffers count against it (an app that declares `hevcPlayback` gets
  more, which the test player does not by default:
  [The two memory pools](#the-two-memory-pools-memory-pools-hevcplayback)). The app used 77 MiB before the
  decoder and **882.7 MiB after the default two-slot decoder** (40 device buffers,
  754.7 MiB; host pool 23.2 MiB), and the output pool of 4 images took another 100.5 MiB:
  about 40 MiB were left. DXGI reported a local budget of 1209.6 MiB, with usage going
  from 37 to 810 MiB.
- **`-slots 3` did not fit and took the D3D12 device with it.** The buffers were created
  (GPU usage 1006.9 MiB, the DXGI budget fell to 1053.9 MiB), then the creation failed at
  `upload of the lookup tables` with `hr 0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`). The
  failed decoder was released correctly (usage back at 53.6 MiB), but a removed device
  stays removed for the life of the process: every later task of the launch failed at
  `D3D12 device or command queue (hr 0x887A0005)`, the default ones too. The
  [budget guard](#budget-guard-memory-refused) now refuses such a creation before it
  allocates.
- **Since then (2026-11-13, package 0.2.138.0, rav1d's parse)**: with the parser of phase 2 the GPU
  is busy about a third of the time, a slot is back long before the decode thread wants it, and
  `-asyncclear` takes 7.6 ms of memsets off the decode thread of a heavy 4K 10-bit frame for 0.1 ms
  of `wait_slot`: 29.3 to 33.7 frames per second on that clip, measured in the console's slow state
  ([phase2-rav1d.md](phase2-rav1d.md#console-after-step-3-rav1d-is-the-default)). It is the default
  now. The entry below is the measurement of 2026-11-11, when the GPU was the limit.
- **`-asyncclear` is md5-exact on both clips and gives no gain with two slots.** The
  decode thread's clears (3.3 to 4.3 ms per frame) go away, and `wait_slot` grows by 1.5
  to 3.7 ms: with two slots the slot comes back just when the decode thread needs it, so
  the decode thread waits for the clear instead of doing it. The completion thread spends
  3.6 to 3.9 ms per frame on the clears. Two runs with the same settings differ by about
  1 fps on the SVT-AV1 clip, which is more than what is left of the difference.
- **`-fitsize` was wrong in that package**: it logged `the stream's largest frame is
  32x128` for a 3840x2160 stream and created a 128x128 decoder. Fixed, see
  [Decoder size](#decoder-size--nofitsize).

Every task's log says what is in effect:

```text
Frame slots: 2
Clears: none needed (intra wavefront at the edges of the tiles)
```

### Slots

A slot (`av1_frame_thread_data` in `libav1/dx/types.h`) is everything one frame needs
from the start of its entropy decode until its GPU work is done: a command allocator and
fence, the block and mode info buffers the CPU fills and the GPU reads, and a share of
the coefficient buffer and of the mode info pool. A frame whose own share is too small
takes a second slot for the overflow (`sec=1` in the frame lines, `wait_sec_slot`).
That is the decoder of `-parser c`. With rav1d's parse, the default, a slot has no share:
the frames in flight take mode info records, coefficients and transform block records in
pieces from pools of the decoder ([phase2-rav1d.md](phase2-rav1d.md#step-5-the-pools)),
no frame takes a second slot, and `wait_sec_slot` is the wait of a tile for a piece.

The slot count is a decoder creation parameter (`aom_codec_dec_cfg_t::frame_slots`; 0
means the default 2, the library clamps other values to 2..4). The player keeps one
decoder across the tasks of an args file and creates a new one when `-slots` differs
from the task before (`Destroy decoder`, `(Re)create decoder` in the log), as it already
does for `-t` and `-queue_size`.

What else follows the slot count:

- **Frame buffers in the pool**: by default 10 with two slots, one more per added slot
  (11, 12), and two back buffers beside the pool (the one the frames share and the one
  the filters share); the derivation is at the end of this item. With `-lowmemparts 0`,
  as up to package 0.2.7.0: 12 with two slots, one more per added slot (13, 14), and one
  back buffer beside the pool. Where the 12 come from: the reference map holds at
  most 8 different buffers; the frame being decoded takes one for itself and, when it is
  filtered after reconstruction (CDEF, loop restoration, superres), one back buffer; a
  frame in flight keeps its back buffer, and whatever the map has dropped since it started
  (a reference it reads that a later frame replaced, or its own buffer if it is not a
  reference), until its GPU work is done. 8 + 2 for the frame being decoded + 2 for the one
  frame in flight next to it is 12: no wait in the common case of one map entry replaced
  per frame. Taking a buffer waits until a frame in flight returns one, so a smaller pool
  costs `wait_fb` time, not output, down to the count that must be there with nothing in
  flight: 11, because a frame that failed after its setup keeps its buffer and its back
  buffer until the next frame is set up, which is after that frame took its own (8 + 2 +
  1). Below 11 the decode thread could wait for a buffer nobody returns. With the shared
  back buffer (the default, part 1 of [`-lowmem`](#smaller-decoder--lowmem)) no frame
  takes a back buffer from the pool, and the same counts are 8 + 1 + 1 = 10 for the
  common case and 8 + 1 + 1 = 10 with nothing in flight: the pool has 10 (and 11, 12).
- **Unchanged**: the GPU work item pool (8), the output image descriptors (16), and the
  player's output buffer pool (`-queue_size`). A frame that is shown holds one output
  buffer while it is in flight, so `-queue_size` still limits how many shown frames can
  be in the pipeline: with `-queue_size 4` and `-slots 4` the output pool, not the slot
  count, is the limit (`wait_output`). A frame that is not shown holds none, and the copy
  of a frame shown with `show_existing_frame` takes an output context instead of a slot;
  see [Hidden frames](#hidden-frames-show_existing_frame).

Memory per slot. The player creates the decoder for 4096x2176, 10-bit with `-nofitsize`,
and for a 3840x2160 10-bit stream as the other column says, which is what an added slot
costs in the test player by default. All of it is D3D12 buffer memory (on the
console that is the same memory as the host's); the host-heap part of a slot is about
0.5 MB. The numbers are computed from the allocation code.

| Per slot, MiB | 4096x2176 (`-nofitsize`) | 3840x2160 (default) |
| --- | --- | --- |
| mode info pool share | 59.5 | 55.8 |
| coefficient buffer share | 36.1 | 33.9 |
| transform block list | 12.8 | 12.0 |
| prediction block map and indexes | 14.1 | 13.2 |
| mode info grid, intra iteration grid | 8.7 | 8.2 |
| CDEF, loop restoration, film grain, command constants | 3.4 | 3.3 |
| **slot** | **134.6** | **126.2** |
| one more frame buffer (with its motion vectors and segment map) | 27.4 | 25.7 |
| **each slot above two** | **162** | **152** |
| palette buffer, from the slot's first frame that allows screen content tools | +25.8 | +24.2 |
| intra v2 schedule buffer, only in a decoder created for `-intrav2` (retired in 0.8.0-alpha.3) | +10.6 | +10.0 |

A slot used to be 171.0 MiB (198 MiB with its frame buffer): the palette buffer and the
intra v2 buffer were created with every decoder. With [`-lowmem`](#smaller-decoder--lowmem)
a slot is 94.2 MiB at 4096x2176 (mode info share 29.7, coefficient share 25.5) and each
slot above two costs about 120 MiB.

If the creation does not fit the app's memory it is refused before anything is allocated
([budget guard](#budget-guard-memory-refused)); if an allocation fails all the same, the
task ends with `Failed to initialize decoder`, and the log says which allocation it was;
see [Memory lines](#memory-lines-in-the-log-memory).

**On the console in app mode, `-slots 3` and `-slots 4` did not fit** with packages
0.2.4.0 and 0.2.5.0 (4096x2176 decoder, 951 MiB of buffers for three slots); the second
package's log is quoted at the top of this section. Whether three slots fit with the
smaller decoder was open then: computed, a three-slot decoder was 842 MiB at 4096x2176,
790 MiB sized for a 3840x2160 stream and 652 MiB with `-lowmem` on top, and the guard
accepts only the `-lowmem` ones next to a 4-image output pool (see the table under
[What the decoder takes](#what-the-decoder-takes) and the
[budget guard](#budget-guard-memory-refused)). On the console (package 0.2.6.0)
`-lowmem -fitsize -slots 3` was accepted and md5-exact. With the current defaults a
three-slot decoder for a 3840x2160 10-bit stream is 766 MiB and refused; `-lowmem -slots
3` is the 652 MiB one (652.6 now).

### What the decoder takes

D3D12 buffers of the decoder in MiB, computed from the allocation code
(`av1_allocate_buffers` in `libav1/dx/av1_core.cpp`); the first row is what package 0.2.5.0
logged on the console for two slots, and the same formulas for three and four. The host
pool (23.2 MiB at 4096x2176 with two slots) and the player's output pool come on top.

| Decoder | 2 slots | 3 slots | 4 slots |
| --- | --- | --- | --- |
| package 0.2.5.0, 4096x2176 10-bit | 754.7 | 951.4 | 1148.1 |
| **default now, 3840x2160 10-bit stream**, `-parser c` (a share for each slot) | **615.7** | **766.1** | **916.6** |
| **default now, 3840x2160 10-bit stream**, rav1d's parse (the pools, [Frames in parse](#frames-in-parse--parseframes)) | **597.6** | **646.5** | **695.3** |
| default now, 1920x1080 8-bit stream | 128.1 | 165.8 | 203.6 |
| `-lowmem`, 3840x2160 10-bit stream | 540.0 | 652.6 | 765.2 |
| `-lowmemparts 0`, 3840x2160 10-bit stream (`-fitsize` of package 0.2.6.0 and 0.2.7.0) | 639.9 | 790.3 | 940.7 |
| `-lowmemparts 0`, 1920x1080 8-bit stream | 131.3 | 169.1 | 206.8 |
| `-nofitsize`, 4096x2176 10-bit | 656.3 | 816.6 | 977.0 |
| `-nofitsize -lowmemparts 0` (the default of package 0.2.6.0 and 0.2.7.0) | 682.0 | 842.4 | 1002.7 |
| `-nofitsize -lowmemparts 0 -intrav2` (retired) | 703.3 | 874.3 | 1045.2 |
| `-nofitsize -lowmem` | 575.5 | 695.5 | 815.5 |

The parts of `-lowmem` alone, two slots at 4096x2176: `-lowmemparts 1` 656.3,
`-lowmemparts 2` 622.5, `-lowmemparts 4` 660.8.

All rows but the first are for the current code (package 0.2.9.0), which has two output
contexts for `show_existing_frame` copies in every decoder: four small buffers, 0.13 MiB
together (see [Hidden frames](#hidden-frames-show_existing_frame)). Packages 0.2.6.0 to
0.2.8.0 logged 0.1 to 0.2 MiB less for the same decoder (681.9 where the table says
682.0, in 36 buffers instead of 40), and those are the numbers in the measurements and
log lines quoted in this document.

The rest of this section and the next ones describe the decoder at 4096x2176 without the
shared back buffer (`-nofitsize -lowmemparts 0`), which is what was measured on the
console when they were written.

What changed against package 0.2.5.0 without any flag (72.8 MiB with two slots):

- **Palette buffer, 25.8 MiB per slot**: it holds the pixels of the frame's palette
  blocks, which the entropy decoder writes in the layout of a frame buffer and
  `reconstruct_block.hlsl` copies into the frame. Its worst case is a whole frame (every
  block of a screen content frame can be a palette block), so it cannot be smaller, and
  the frames in flight write and read their own, so the slots cannot share one. But a
  block can only use a palette in a frame that allows screen content tools
  (`allow_screen_content_tools`, which encoders set for screen content), so the buffer is
  now created when the first such frame gets the slot, and kept. The log says so:

  ```text
  MEMORY palette buffer of slot 0 created for frame 12, the first on the slot that allows screen content tools: 25.8 MiB; device buffers now 707.7 MiB in 37 buffers
  ```

  A stream without screen content never creates them. If the buffer cannot be created
  (the budget guard refuses it, or the allocation fails) the frame is a decode error, not
  a lost device.
- **Intra v2 buffer, 10.6 MiB per slot**: only the `-intrav2` path read or wrote it, and only
  a decoder created for that path had it (`aom_codec_dec_cfg_t::intra_v2`). Retired with the path
  in 0.8.0-alpha.3; the default decoder never had it.

What was looked at and left as it is:

- **Frame buffers** (335.0 MiB: 12 in the pool and one back buffer of 25.8 MiB): the count
  is derived under [Slots](#slots); 12 is what two slots need to not wait in the common
  case. The buffers themselves are the pixels (16 bits a sample at 10-bit, a border of 16
  on each side).
- **Mode info pool** (59.5 MiB per slot): one entry is `MB_MODE_INFO`, 224 bytes, and the
  GPU reads the entries as they are, so the entry cannot shrink without changing the
  shaders. A frame can have one entry per 4x4 unit; a slot's share holds half of that and
  a frame that needs more takes a second slot, so two shares are exactly the worst case
  of one frame. Smaller shares are in `-lowmem` because they no longer cover every
  stream.
- **Coefficient buffer** (36.1 MiB per slot): 24 coefficients per 4x4 unit in the worst
  case (16 luma, 8 chroma), four bytes each; a share holds 17/24 of that and a frame that
  needs more continues in a second slot's share at a superblock boundary, which is why a
  share is more than half. Smaller shares are in `-lowmem`.
- **Residuals, prediction blocks, transform block lists, block maps** (26.0, 25.5 + 9.6,
  12.8 + 12.8 per slot, 14.1 per slot): each is sized for the case that every block of
  the frame is 4x4, which a legal frame can be.

Two overruns were found on the way and are now decode errors or fixed, without changing
what a stream that decoded before decodes to:

- A frame with a tile of at most two superblocks lays its coefficients out for the worst
  case, from its own slot's share on into the next share. When the frame's second slot was
  the one in front of its own, the layout still started in its own share and ran over the
  share behind it (another slot's, or the end of the buffer) for a frame larger than 71%
  of the decoder's size. It now starts in the second slot's share then. With three or four
  slots the two shares may not be neighbours; such a frame is then a decode error
  (`MEMORY FAILED frame N: a tile of at most 2 superblocks ...`). On the default
  4096x2176 decoder a frame has to be larger than 71% of that for either case, which
  `-fitsize` makes the normal case for small streams.
- The mode info entries and the coefficients of a tile are checked against the end of the
  tile's part of the buffer as they are written (`MEMORY FAILED frame: the blocks of a
  tile do not fit ...`, `... the coefficients of a tile do not fit ...`). With the default
  shares neither can happen for a tile of more than two superblocks.

### Smaller decoder (`-lowmem`)

Three reductions. The decoded output is the same with all of them; what is given up is
listed for each. **Part 1, the shared back buffer, is the default** since package
0.2.8.0: it covers every stream, and on the console it was md5-exact on both 4K clips
with no measurable time cost (21.9 / 16.4 fps with `-lowmem -fitsize` against the same
baseline without). Parts 2 and 4 change sizes a stream may depend on and were opt-in; **part
2, the mode info pool at half, is a default too since package 0.2.186**, for decoders above
1920x1088 ([memory.md](memory.md#the-wait-of-the-second-frame-in-parse-in-a-pool-at-half-candidate-2):
537.6 MiB at 4K, no cost on the console, and what a stream can lose for it), and so is part 4 since
0.2.193. The table below is about the shares the slots had up to package 0.2.154; the pools that took their
place grow for a frame that needs more, and a decoder with both parts begins with smaller ones
([memory.md](memory.md#small-pools-first)).
`-lowmem` switches on all three, `-lowmemparts N` exactly the parts in `N` (for finding
out which one a result comes from; `-lowmemparts 0` is none, the decoder of package
0.2.7.0). They are a decoder creation parameter (`aom_codec_dec_cfg_t::low_memory`,
`AV1_LOW_MEMORY_*` in `libav1/aom/aom_decoder.h`; there 0 selects the default and
`AV1_LOW_MEMORY_NONE` none), so the player creates a new decoder when the value differs
from the task before.

```text
Low memory parts: 1 (default: 1 shared back buffer)
Low memory parts: 7 (1 shared back buffer, 2 mode info shares, 4 coefficient shares)
Low memory parts: 0 (none, -lowmemparts 0)
```

| Part | Saves, 4096x2176 10-bit, 2 / 3 slots | What it does | Not covered |
| --- | --- | --- | --- |
| 1, shared back buffer | 25.8 / 25.8 MiB | A frame that is filtered after its reconstruction is reconstructed into a back buffer. Instead of a buffer of its own from the pool, every frame uses the same one, beside the pool, and the pool has two buffers less (10 with two slots). | Nothing: only the frame's own command list reads or writes its back buffer, and the command lists of the frames run on the queue one after the other, as they already do for the second back buffer the filters share. Verified on the console (md5-exact, both 4K clips, two and three slots) and the default. A stream without CDEF, loop restoration and superres whose frames replace several references at once may wait for a frame buffer (`wait_fb`) where it did not before. |
| 2, mode info shares | 59.5 / 89.2 MiB | A slot's share of the mode info pool holds a quarter of the worst case instead of half. | A frame takes a second slot (and the pipeline loses a frame of depth for it) as soon as a tile has more blocks than a quarter of its 4x4 units, an average block smaller than 8x8. A tile with more blocks than half of its 4x4 units, an average block smaller than 8x4, is a decode error: `MEMORY FAILED frame: the blocks of a tile do not fit its part of the mode info pool`. |
| 4, coefficient shares | 21.2 / 31.9 MiB | A slot's share of the coefficient buffer holds 12/24 of the worst case instead of 17/24. | A frame takes a second slot once a tile has used half of its worst case. Two shares are exactly the worst case, less what is left over in the first at the superblock boundary where the frame switches: a tile whose coefficients come within one superblock of the worst case (every coefficient of every transform block coded, as in lossless coding of noise) is a decode error: `MEMORY FAILED frame: the coefficients of a tile do not fit its part of the coefficient buffer`. |

A decode error ends the task in the player (`aom_codec_decode error`), like any other.
With **`-continue_on_error`** it does not: the player logs the error and gives the same
decoder the next temporal unit, which is what an application does with a damaged stream.
The decoder has taken back what the failed frame held; the frames up to the next key frame
may be wrong, or fail as well. The log has one `CONTINUE_ON_ERROR: decode error <n> at
temporal unit <u> (<what the decoder said>)` line per failed call and, behind the drain,
`CONTINUE_ON_ERROR: <n> decode errors, <m> temporal units decoded behind the first, <f>
frames out`. A frame check of such a task counts every frame behind the first missing one
as wrong (the reference has a line for the frame that failed): save the md5 of the run
instead and compare the frames behind the next key frame.

### Budget guard (`MEMORY REFUSED`)

An app that goes over its memory limit on the console does not get a failed allocation: it
loses its D3D12 device, for the rest of the process (see the `-slots 3` result above). So
the decoder asks before it allocates. The application gives it a callback
(`aom_codec_dec_cfg_t::memory_available_cb`) that returns the bytes the decoder may still
take; the player's returns `AppMemoryUsageLimit - AppMemoryUsage` of
`Windows::System::MemoryManager`, less the textures of its output pool for as long as the
pool has not created them (it creates them at the first frame), plus the memory a destroyed
decoder left charged to the app (see below). Without a callback, or
when the callback does not know (it returns a negative value, as the player's does outside
an app container), nothing is checked.

**Memory a destroyed decoder leaves is reused (2026-11-12).** After a decoder is destroyed
and the settle wait is over, the app is still charged 45-250 MiB above its start (more after
a 4K decoder); the video memory is back. The next decoder gets it back: a 4K 10-bit decoder
peaks at 912-916 MiB of app memory whether it starts from 148, 223 or 288 MiB (three
launches of package 0.2.80.0, one with `-noguard`). A guard that took it as used refused
4K 10-bit creations that fit, twice in a 15-task md5 launch. So the player records what is
still charged above the launch's start after the settle wait (`MEMORY app settle ...;
counted as available to the next decoder: <n> MiB`), at most the device buffers of the
largest decoder released in the launch, and adds it to what its callback returns at the next
creation (package 0.2.84.0, `cpp` ff68623). The same 15-task launch then created all 15
decoders, md5-identical to dav1d, with a highest peak of 914.3 MiB of the 1024 MiB limit.
An application with its own callback (Bale) should do the same: count what is still charged
after a decoder it destroyed as available to the next one, or a switch from one 4K stream
to another can be refused although it fits.

- **At the creation**: the decoder adds up the device buffers it is about to create, the
  same way it creates them. When they would leave less than [the headroom](#the-headroom--headroom)
  it is created with fewer slots and frames in parse; the decoder that is then created is refused
  when its buffers would leave less than
  `AV1_MEMORY_GUARD_MARGIN`, 48 MiB: headroom for what decoding takes outside the
  decoder's buffers and the output images. Nothing is added for the creation itself; see
  [the margin](#the-margin) below for the numbers. A creation that does not fit is not
  refused at once: the decoder asks the callback again every 20 ms for as long as the
  answer keeps growing (the system returns the memory of a decoder that was just
  destroyed some time after its release), at most 2 s, and stops after 300 ms without a
  gain of 1 MiB (`AV1_MEMORY_GUARD_WAIT_MS`, `AV1_MEMORY_GUARD_SETTLE_MS`).
- **For a palette buffer** created later: refused when it would leave less than
  `AV1_MEMORY_GUARD_MARGIN_BUFFER`, 16 MiB. The frame is then a decode error.

A refusal allocates nothing and leaves the device as it was, so the next task of the
launch runs:

```text
MEMORY decoder size: 4096x2176 10-bit (-nofitsize, the stream's largest frame is 3840x2160 10-bit), slots 3, low memory parts 0; device buffers 842.2 MiB and up to 77.3 MiB for palette buffers on first use, host memory N.N MiB
MEMORY output pool estimate: textures of 4 images of 3840x2160 10-bit, 100.9 MiB; held back from what the decoder may take until the pool has them. The decoder's budget guard keeps a margin of 48.0 MiB at its creation
MEMORY app before the decoder: usage N.N MiB of limit 1024.0 MiB, N.N MiB left
MEMORY budget: 890.2 MiB needed and N.N MiB left for the decoder, waited 300 ms for memory the system may still be returning: N.N MiB left now (no longer growing)
MEMORY REFUSED decoder 4096x2176 10-bit, slots 3: its device buffers take 883162112 bytes (842.2 MiB) and the creation must leave a margin of 48.0 MiB, 890.2 MiB together; the application has N.N MiB left for the decoder. Nothing was allocated; the D3D12 device is intact
MEMORY dxgi REFUSED, nothing allocated: local budget N.N MiB, usage N.N MiB, ...
Failed to initialize decoder: Memory allocation error: MEMORY REFUSED decoder 4096x2176 10-bit, slots 3: ...
MEMORY app after the failed decoder creation: usage N.N MiB of limit 1024.0 MiB, N.N MiB left
Unable to create decoder. Error 2
```

```text
MEMORY REFUSED palette buffer of slot 1 (frame 12 allows screen content tools): 27017216 bytes (25.8 MiB) and the margin of 16.0 MiB do not fit the N.N MiB the application has left for the decoder. The frame is a decode error; nothing was allocated and the D3D12 device is intact
```

A creation that is accepted says what was compared:

```text
MEMORY budget: device buffers 681.9 MiB + margin 48.0 MiB = 729.9 MiB, the application has N.N MiB left for the decoder: accepted; palette buffers on first use would add up to 51.5 MiB
```

or `MEMORY budget: not checked (...)` with the reason (also with `-noguard`).

#### The margin

Console, package 0.2.6.0, limit 1024.0 MiB, 4 output images of a 3840x2160 10-bit stream
(estimate 100.9 MiB):

- **The pipeline states take about 84 MiB of the app's memory, once per launch**, and
  they were being created while the first task started. The first task of a fresh launch
  logged `app before the decoder: usage 77.0 MiB`, the creation then waited for the
  pipeline states, and the guard was asked with 160.8 MiB in use (it reported 762.3 MiB
  left for the decoder: 1024.0 - 160.8 - 100.9). The next task of that launch, with no
  decoder created in between, logged `app before the decoder: usage 160.8 MiB`. About 17
  MiB of the 84 are video memory (`dxgi` usage 37.3 MiB before the first creation, 54.2
  MiB with no decoder later in the launch). That the 84 MiB are the pipeline states is
  derived: between the player's line and the guard's question the creation does nothing
  else of any size (it creates a command queue and waits for them). The lines `MEMORY app
  before the pipeline states` and `after the pipeline states` now measure it.
- **The creation itself takes less than its device buffers.** In the launch where the
  default decoder (681.9 MiB of device buffers) was created, the app's memory was 812.7
  MiB after it: about 652 MiB above the 160.8, 30 MiB less than the buffers. `dxgi`
  usage rose by 699.7 MiB in that creation, the 681.9 MiB of buffers and the pipeline
  states' part.
- The margin used to be 84 MiB, from the first line read as "the creation takes 51 MiB
  more than its buffers" (882.7 - 77 - 754.7 in package 0.2.5.0) plus 32 MiB of headroom.
  That counted the pipeline states twice: they are in what the guard sees when it asks,
  and again in the margin. With it **the default decoder was refused in a fresh launch**:
  681.9 + 84.0 = 765.9 MiB against 762.3 MiB left, 3.6 MiB short. An earlier launch had
  accepted the same decoder.
- The margin is now **48 MiB**, all of it headroom. With the numbers above the guard
  accepts device buffers up to 714.3 MiB (762.3 - 48.0):

| Decoder (device buffers, MiB) | 2 slots | 3 slots | 4 slots |
| --- | --- | --- | --- |
| **default now**, 3840x2160 10-bit stream | **615.7 accepted, 98.6 to spare** | 766.1 refused | 916.6 refused |
| `-lowmem`, 3840x2160 10-bit stream | 540.0 accepted | 652.6 accepted | 765.2 refused |
| `-lowmemparts 0`, 3840x2160 10-bit stream | 639.9 accepted | 790.3 refused | 940.7 refused |
| `-nofitsize -lowmemparts 0` (the default when this was measured, 681.9 then) | 682.0 accepted, 32.3 to spare | 842.4 refused | 1002.7 refused |
| `-nofitsize -lowmemparts 0 -intrav2` (retired) | 703.3 accepted | 874.3 refused | refused |
| `-nofitsize -lowmem` | 575.5 accepted | 695.5 accepted | 815.5 refused |

  The 762.3 MiB were measured with the host pool of a 4096x2176 decoder in the app's
  usage; a smaller decoder has a smaller host pool, so the rows for a 3840x2160 stream
  have a little more to spare than the table says. With the default `-queue_size 16` a 4K
  10-bit stream leaves about 460 MiB for the decoder and every row is refused; see
  [Defaults and opt-out flags](#defaults-and-opt-out-flags).

  What it protects: with the measured 30 MiB the creation stays under its buffers, a
  decoder at the edge (714.3 MiB) ends at about 946 MiB with its 4 output images, 78 MiB
  under the limit; if a creation took all of its buffers, 48 MiB. The three-slot decoder
  with `-fitsize` (790.2) would end at about 1021 MiB and is refused; so is everything
  larger. The 754.7 MiB decoder of package 0.2.5.0, which ran with about 40 MiB left, would
  be refused too. On the console `-fitsize`, `-lowmem -fitsize` and `-lowmem -fitsize
  -slots 3` were accepted (with the old margin, so with this one as well) and md5-exact.
- The player now waits for the pipeline states before the first task, so `app before the
  decoder` is about 161 MiB in a fresh launch, not 77, and the difference to `app after
  the decoder` is the creation alone.

#### The headroom (`-headroom`)

The margin keeps the device. It does not keep the speed. Console, package 0.2.156.0, limit 1024.0
MiB, 3840x2160 10-bit, 4 output images, `-nopresent -gputime`, 300 frames of `j4k40`:

| Decoder | Device buffers, MiB | The guard was told | Left behind the buffers | App while decoding | fps |
| --- | ---: | ---: | ---: | ---: | ---: |
| default: 2 frames in parse, 3 slots | 646.5 | 775.0 MiB left | 128.5 MiB | about 897 of 1024 MiB | 45.7 |
| `-slots 4` | 695.3 | 772.8 MiB left | 77.5 MiB | about 948 of 1024 MiB | 19.5 |
| `-slots 4` in the `hevcPlayback` package (3328 MiB) | 695.3 | | | | 49.6 |

With the fourth slot the passes that read frame buffers were 2 to 12 times slower (`inter` 1.5 to
19.2 ms a frame) and the decode thread waited for the GPU 96 % of the time: the memory was short,
the code is the same. Both creations passed the margin (646.5 + 48 and 695.3 + 48 MiB).

What the guard is told is already what stays for the decoder: the player's callback holds the
textures of the output pool back until they exist (100.9 MiB here), so `left - device buffers` is
what the app has free when the frames come out: 128.5 and 77.5 MiB by the guard's numbers, 127 and
76 MiB measured (1024 - 897 and 1024 - 948). The 100 to 120 MiB by which the app grows between
`MEMORY app after the decoder` and `MEMORY app decoding, 30 frames out` are that pool, counted
before. So the guard had the right numbers and the wrong threshold.

Since package 0.2.157 the guard wants a **headroom** behind the device buffers
(`AV1_MEMORY_GUARD_HEADROOM`, `Rav1gSettings::memory_headroom`): 100 MiB in 0.2.157, between the
128.5 MiB that ran and the 77.5 MiB that did not, and **128 MiB since 0.2.159**, the least that is
known to be enough. The reason for the second number: with the C parser the host pool of a 4K
decoder was 21.0 MiB, without it 1.8, so the app has about 19 MiB more left when the guard asks
(about 794 MiB where it had 775), and a fourth slot would leave about 97 MiB: 3 MiB under a
headroom of 100, inside the range nobody has measured, and a matter of which launch it is. With
128 the default leaves 148 MiB and is created with 20 MiB to spare, and the fourth slot is 31 MiB
short. (With the 775 MiB of 0.2.156 a headroom of 128 would have been too close for the default:
0.5 MiB in one launch, 2.2 MiB short in the other.) A decoder that would leave less is **not refused**: the decoder is
created smaller, one slot less at a time down to two, with at most one frame in parse less than
slots:

| Asked for | Then | Then |
| --- | --- | --- |
| 4 slots, 2 to 4 frames in parse | 3 slots, 2 frames in parse | 2 slots, 1 frame in parse |
| 3 slots, 2 frames in parse | 2 slots, 1 frame in parse | |
| 4 slots, 1 frame in parse | 3 slots | 2 slots |

The first that leaves the headroom is created; when none does, the smallest, with a line that says
its frames may be slow. That decoder is then held against the margin of 48 MiB as before, which is
the only thing a creation is refused for. For a 3840x2160 10-bit stream in the default package:

| Task | Device buffers | Leaves of 775 MiB (0.2.156) | Leaves of about 794 MiB (0.2.159) | Created by 0.2.159 |
| --- | ---: | ---: | ---: | --- |
| no flag | 646.5 | 128.5 | 148 | as asked: 2 frames in parse, 3 slots |
| `-slots 4` | 695.3 | 77.5 | 97 | 2 frames in parse, 3 slots (646.5 MiB) |
| `-parseframes 1` | 597.6 | 177.4 | 197 | as asked: 1 frame in parse, 2 slots |

The default needs 774.5 MiB left, the fourth slot 823.3. `-headroom N` sets the headroom of a task
in MiB (0, the default: the library's 128; 48 or less: the margin alone, which is the guard of
0.2.156 and before, for a run that wants the cliff back). What it does not count is what the player
does not hold back either: the readback buffers of an md5 or file run (94.9 MiB for 4 images of 4K
10-bit). An md5 run of a 4K clip therefore keeps its two frames in parse and runs with less free
than a timing run; it is not a timing.

```text
MEMORY headroom: 2 frames in parse on 2 threads with 4 pipeline slots: device buffers 695.3 MiB would leave N.N MiB of the N.N MiB the application has left for the decoder, less than the headroom of 128.0 MiB (asked for 300 ms): not created so
MEMORY headroom: 2 frames in parse on 2 threads with 3 pipeline slots: device buffers 646.5 MiB leave N.N MiB of the N.N MiB the application has left for the decoder, the headroom is 128.0 MiB: created in place of 2 frames in parse on 2 threads with 4 pipeline slots
MEMORY headroom: 1 frame in parse on 2 threads with 2 pipeline slots: device buffers 597.6 MiB would leave N.N MiB of the N.N MiB the application has left for the decoder, less than the headroom of 128.0 MiB, and there is no smaller decoder: created in place of 2 frames in parse on 2 threads with 3 pipeline slots if the margin below holds; its frames may be slow for want of memory
```

Without a budget (no callback, `-noguard`, or a callback that does not know) nothing is compared
and there is no such line; `MEMORY budget: not checked` says why.

In CI the decision is held with fixed budgets (`rav1g-dec -budget N`, `frames_check.py`, job
`rust-frames`): the default in a budget of its size and the headroom, with 2 MiB less, a fourth slot in
the budget of the default (three slots, as on the console) and in its own, a budget in which nothing
leaves the headroom (the smallest decoder, created), and `-headroom 48`; and by a unit test with
the two console cases above (`create.rs`).

One launch with three decoders (flags of package 0.2.7.0: `default`, then `-fitsize`, then
`-lowmem -fitsize -slots 3`; now `-nofitsize -lowmemparts 0`, `-lowmemparts 0` and
`-lowmem -slots 3`), computed for the case that the memory of a destroyed decoder comes back (see
[Memory after a decoder is destroyed](#memory-after-a-decoder-is-destroyed)): each
creation starts at about 160 MiB (pipeline states and its own host pool), has about 763
MiB for the decoder next to the 4-image pool, and needs 729.9, 687.7 and 700.4 MiB with
the margin: all three accepted, with 32, 76 and 62 MiB to spare. After the creation and
the pool's textures the app would be at about 913, 870 and 884 MiB (812.7 + 100.5 was
measured for the first), and an md5 run adds 94.9 MiB of readback buffers to each. With
the 350 MiB that stayed charged in package 0.2.6.0 the second and third had about 415 MiB
and were refused, correctly for those numbers.

What the guard does not see: the readback buffers of an md5 or file run are not in the
player's estimate (the measured runs with them added up to more than the limit and still
ran, so counting them would refuse runs that work; the default decoder with a 4-image md5
pool comes to 812.7 + 100.5 + 94.9 = 1008.1 MiB), and a decoder that is reused for a
stream with larger output images does not ask again. The output pool estimate is a
sixteenth above the samples of the images; the console reported 100.5 MiB for the 100.9
estimated.

### Memory lines in the log (`MEMORY`)

Every decoder creation writes lines that start with `MEMORY ` (`grep MEMORY`). The decoder
writes them through `av1_set_log_callback` (`libav1/dx/av1_perf.h`), the player adds the
ones about the app and its output pool. The numbers below are what the allocation code
gives for 4096x2176, 10-bit, two slots and no memory reduction (`-nofitsize -lowmemparts
0`, the default when the lines were recorded); `N` stands for a value that depends on the
run. The same lines of the current default decoder for a 3840x2160 10-bit stream follow
at the end of this block.

Before the decoder is created (player, then the decoder's budget line):

```text
MEMORY decoder size: 4096x2176 10-bit (-nofitsize, the stream's largest frame is 3840x2160 10-bit), slots 2, low memory parts 0; device buffers 681.9 MiB and up to 51.5 MiB for palette buffers on first use, host memory N.N MiB
MEMORY output pool estimate: textures of 4 images of 3840x2160 10-bit, 100.9 MiB; held back from what the decoder may take until the pool has them. The decoder's budget guard keeps a margin of 48.0 MiB at its creation
MEMORY app before the decoder: usage N.N MiB of limit N.N MiB, N.N MiB left
MEMORY budget: device buffers 681.9 MiB + margin 48.0 MiB = 729.9 MiB, the application has N.N MiB left for the decoder: accepted; palette buffers on first use would add up to 51.5 MiB
```

The default decoder, the same stream:

```text
MEMORY decoder size: 3840x2176 10-bit (fit to the stream, the stream's largest frame is 3840x2160 10-bit), slots 2, low memory parts 1; device buffers 615.7 MiB and up to 48.3 MiB for palette buffers on first use, host memory N.N MiB
MEMORY budget: device buffers 615.7 MiB + margin 48.0 MiB = 663.7 MiB, the application has N.N MiB left for the decoder: accepted; palette buffers on first use would add up to 48.3 MiB
MEMORY decoder created: 3840x2176 10-bit, slots 2, frame buffers 10 + 2 back buffers of 25346048 bytes (24.2 MiB) each; 40 device buffers, 645612288 bytes (615.7 MiB); host pool N of N bytes (N.N MiB) in use
MEMORY decoder created options: low memory 1 (shared back buffer yes, mode info share 1/2 of the worst case, coefficient share 17/24); palette buffers 0 of 2 created, 24.2 MiB each, a slot's on its first frame with screen content tools
```

`app` is `Windows::System::MemoryManager`: the memory of the whole app and the limit the
system gives it. On the console the D3D12 buffers are part of it. Where the system says how
that memory is split into two pools, a `MEMORY pools` line with the same `<where>` follows every
`app` line ([The two memory pools](#the-two-memory-pools-memory-pools-hevcplayback)); it is left
out of the blocks here. The host pool is
allocated before the `app before the decoder` line, so it is in that usage, and so are
the pipeline states (the player waits for them before the first task). The player
now reads on to the stream's first key frame before it creates the decoder, with or
without `-fitsize`: the sequence header there gives the size and bit depth of the output
images for the estimate. `budget` is the [budget guard](#budget-guard-memory-refused).

After a creation that worked (decoder, then player):

```text
MEMORY decoder created: 4096x2176 10-bit, slots 2, frame buffers 12 + 1 back buffer of 27017216 bytes (25.8 MiB) each; 36 device buffers, 715036928 bytes (681.9 MiB); host pool N of N bytes (N.N MiB) in use
MEMORY decoder created options: low memory 0 (shared back buffer no, mode info share 1/2 of the worst case, coefficient share 17/24); palette buffers 0 of 2 created, 25.8 MiB each, a slot's on its first frame with screen content tools
MEMORY decoder created host memory: host pool N bytes (N.N MiB) for the entropy decoder, N of them in use; the decoder itself 69248 bytes (0.1 MiB) on the heap, not in the pool; both allocated before the budget is asked
MEMORY decoder created by type: DeviceOnly 7 buffers 412.0 MiB; DeviceUpload 14 buffers 32.3 MiB; HostRW 9 buffers 164.6 MiB; ReadBack 0 buffers 0.0 MiB; DeviceOnlyConst 5 buffers 0.8 MiB; UploadUAV 1 buffers 72.2 MiB; textures 0
MEMORY decoder created per slot: 141107968 bytes (134.6 MiB) = 11 own buffers 38.9 MiB + mode_info_pool share 59.5 MiB + idct_coefs share 36.1 MiB; a slot above 2 also adds one frame buffer, 25.8 MiB
MEMORY decoder created largest: frame_buffer_pool 335.0 MiB DeviceOnly; mode_info_pool 119.0 MiB HostRW; idct_coefs 72.2 MiB UploadUAV; idct_residuals 26.0 MiB DeviceOnly; prediction_blocks 25.5 MiB DeviceOnly; idct_blocks 12.8 MiB DeviceOnly; idct_blocks_unordered 12.8 MiB DeviceUpload (per slot); prediction_blocks_warp 9.6 MiB DeviceOnly; gen_block_map 7.7 MiB HostRW (per slot); gen_mi_block_indexes 6.4 MiB HostRW (per slot)
MEMORY dxgi before the decoder's allocations: local budget N.N MiB, usage N.N MiB, reserved N.N MiB of N.N MiB available; non-local budget N.N MiB, usage N.N MiB, reserved N.N MiB of N.N MiB available
MEMORY dxgi after the decoder's allocations: local budget N.N MiB, usage N.N MiB, reserved N.N MiB of N.N MiB available; non-local budget N.N MiB, usage N.N MiB, reserved N.N MiB of N.N MiB available
MEMORY app after the decoder: usage N.N MiB of limit N.N MiB, N.N MiB left
```

Package 0.2.5.0 logged 40 device buffers and 754.7 MiB here (per slot 171.0 MiB in 13 own
buffers); the difference is the palette and intra v2 buffers, see
[What the decoder takes](#what-the-decoder-takes).

- **options**: what the decoder was created with, and how many palette buffers exist at
  that moment (none right after a creation).

- **by type**: the decoder's memory types (`MemoryType` in `libav1/dx/av1_memory.h`).
  `DeviceOnly` and `DeviceOnlyConst` are default-heap buffers the CPU never maps;
  `DeviceUpload` is the upload heap; `HostRW` and `UploadUAV` are custom heaps the CPU
  reads and writes. The decoder creates no textures and no readback buffers; those belong
  to the player's output pool.
- **per slot**: what one pipeline slot takes, the **slot** row of the table above. The
  names are the fields in `libav1/dx/types.h`.
- **largest**: the ten largest buffers; one that every slot has is listed once.
- **dxgi**: `IDXGIAdapter3::QueryVideoMemoryInfo` for the adapter of the decoder's device,
  local and non-local segment group. If the adapter or a query is not available the line
  says so with the HRESULT and the creation goes on.
- The host pool is ordinary memory, not D3D12 memory. Since the player uses the decoder through
  `rav1g.h` (2026-11-12) it belongs to the decoder, which allocates it at its creation and frees it
  when it is destroyed; before that it was a `std::vector` of the player, freed at the next creation.
- **host memory** (packages after 0.2.125, 2026-11-13): the host pool holds what the entropy decoder
  is given (its state and buffer pool, the contexts, the motion vectors and segment maps of the frame
  buffers, the tiles of the slots). The decoder itself, with its allocator and its queues, is an
  allocation of its own of 69,248 bytes; up to 0.2.125 it lay in the pool with the size of the C++
  struct, so the pool of a configuration is 74,688 bytes smaller than it was (the two numbers of
  `host pool N of N bytes` in the `decoder created` line). The pool and the decoder are allocated
  before the decoder asks the budget callback, so the app's answer already has them and the guard
  compares what comes after it, the device buffers. `host memory` in the `decoder size` line of the
  player, which said `host pool` before, is the pool and the decoder together
  (`Rav1gMemoryRequirements::host_size`): 0.07 MiB more than the pool, which the one decimal of the
  line shows in some configurations and not in others.

The player's output images are allocated at the first frame of a size, all free images of
the pool at once:

```text
MEMORY output pool: allocated for 3840x2160 10-bit frames: textures of 4 images, N.N MiB; 0 readback buffers, 0.0 MiB; pool of 4 images
```

A 3840x2160 10-bit image is three textures of about 23.7 MiB together, so the default
`-queue_size 16` is about 380 MiB and `-queue_size 4` about 95 MiB; an md5 or file run
adds a readback buffer per image.

When an allocation fails, one line names it (the example is a third slot's last buffer): the buffer, the slot it belongs to, its size,
memory type and heap, the HRESULT, and what had been allocated before it. Then follow the
totals up to the failure, the video memory before the creation, at the failure and after
the failed decoder was released, and the player's lines; the first `MEMORY FAILED` line
is repeated as the detail of `Failed to initialize decoder`:

```text
MEMORY FAILED buffer filmgrain_rand_offset of slot 2: 36608 bytes (0.0 MiB), type DeviceUpload, heap UPLOAD, CreateCommittedResource hr 0x8007000E; allocated before it: N bytes (N.N MiB) in 46 buffers
MEMORY FAILED decoder creation at: decoder buffers (the MEMORY FAILED line above names the one)
MEMORY FAILED decoder, allocated up to the failure: 4096x2176 10-bit, slots 3, frame buffers 13 + 1 back buffer of 27017216 bytes (25.8 MiB) each; 46 device buffers, N bytes (N.N MiB); host pool N of N bytes (N.N MiB) in use
MEMORY FAILED decoder, allocated up to the failure options: ...
MEMORY FAILED decoder, allocated up to the failure by type: ...
MEMORY FAILED decoder, allocated up to the failure per slot: ...
MEMORY FAILED decoder, allocated up to the failure largest: ...
MEMORY dxgi FAILED, before the creation: local budget N.N MiB, usage N.N MiB, ...
MEMORY dxgi FAILED, at the failure: local budget N.N MiB, usage N.N MiB, ...
MEMORY dxgi FAILED, after releasing the failed decoder: local budget N.N MiB, usage N.N MiB, ...
Failed to initialize decoder: Memory allocation error: MEMORY FAILED buffer filmgrain_rand_offset of slot 2: 36608 bytes (0.0 MiB), type DeviceUpload, heap UPLOAD, CreateCommittedResource hr 0x8007000E; allocated before it: N bytes (N.N MiB) in 46 buffers
MEMORY app after the failed decoder creation: usage N.N MiB of limit N.N MiB, N.N MiB left
Unable to create decoder. Error 2
```

On the console the failure that was seen is not a failed allocation but a removed device:
all buffers of the three-slot decoder were created and the first GPU work after them
failed.

```text
MEMORY FAILED decoder creation at: upload of the lookup tables (hr 0x887A0005)
```

`0x887A0005` is `DXGI_ERROR_DEVICE_REMOVED`. After it every creation in the same launch
ends with `MEMORY FAILED decoder creation at: D3D12 device or command queue (hr
0x887A0005)`: the player cannot get the device back, the app has to be started again.

Other `MEMORY FAILED` lines: `host pool` (the pool the player allocated is too small for
the configuration), `compute pipeline state N` (a shader), `decoder creation at: <step>`
for the command allocators, fences, command list and the lookup table upload,
`output image texture` / `output image readback buffer` from the player's output pool,
and during decoding `buffer palette_buffer of slot N` and `frame ...` (a frame that does
not fit a buffer; see [What the decoder takes](#what-the-decoder-takes) and
[`-lowmem`](#smaller-decoder--lowmem)). A creation or a palette buffer that the
[budget guard](#budget-guard-memory-refused) turns down is `MEMORY REFUSED`.

A creation that fails releases everything it had created before it returns, so the next
task starts as it would after a fresh launch: `usage` in the `dxgi ... after releasing`
line should be back at the value of `before the creation`. The player also releases the output
pool of the decoder before, ahead of creating the new one. What the app is charged after a
decoder that was in use is destroyed is a different matter, see the next section.

### Memory after a decoder is destroyed

**Console, package 0.2.6.0, app mode (2026-11-11).** One launch ran several tasks. The
first two shared the default decoder (4096x2176 10-bit, two slots, md5 check, 300 frames
each); the third needed another decoder (`-fitsize`), so the player destroyed the first
and released its output pool:

```text
task 1  MEMORY app before the decoder: usage 76.6 MiB of limit 1024.0 MiB
        MEMORY dxgi before the decoder's allocations: usage 37.3 MiB
        MEMORY dxgi after the decoder's allocations: usage 737.0 MiB
        MEMORY app after the decoder: usage 812.7 MiB
        MEMORY output pool: textures of 4 images, 100.5 MiB; 4 readback buffers, 94.9 MiB
task 3  (Re)create decoder
        MEMORY app before the decoder: usage 507.7 MiB of limit 1024.0 MiB
        MEMORY dxgi REFUSED, nothing allocated: usage 54.2 MiB
        MEMORY REFUSED decoder ...
        MEMORY app after the failed decoder creation: usage 485.9 MiB
tasks 4 to 7: the same, app usage 486 to 508 MiB, dxgi usage 54.2 MiB
```

Package 0.2.5.0 showed the same without md5 and after only 30 frames: 503 MiB before the
second decoder. So the video memory was back (54.2 MiB, the 37.3 MiB of the start and the
pipeline states), and the app was still charged for much more than at the start. How much:
without a decoder, a host pool and a stream the app uses about 138 MiB once the pipeline
states exist (160.8 MiB with a 23.2 MiB host pool, see [the margin](#the-margin)); the
485.9 MiB above are that state. **About 348 MiB stayed charged** (not 415: the pipeline
states are 84 MiB of the difference to the 76.6 MiB of the launch's first line). The
guard's refusals were right for these numbers; the numbers are the problem. It does not
grow with the frames (30 or 600) and does not depend on md5.

**What the code says.** Everything the decoder and the player allocate was followed to
its release:

| Candidate | Finding |
| --- | --- |
| The decoder's D3D12 buffers | All are in the allocator's list and released by `av1_memory_allocator::release()` when the decoder is destroyed; `dxgi` usage confirms it. Nothing else holds a reference to them. |
| Command list, command allocators, fences, timing query heaps | `ComPtr` members of `Av1Core`, released by its destructor, which `av1_destroy_gpu_decoder` runs. The events of the slots are closed. |
| Command queue | The player gives the decoder no queue, so every decoder creates its own and releases it when it is destroyed. |
| D3D12 device | The player's, shared with its renderer by design; the decoder holds a reference and drops it. Destroying a decoder must not and does not release it. |
| Pipeline states and root signatures | One set per launch (`av1_create_pipeline_cache_handle`), shared by all decoders by design, released by `av1_destroy_pipeline_cache_handle` at the end of the launch. About 84 MiB of the app's memory; this is what a first task "kept" after a refused creation (77.0 MiB before the decoder, 160.8 MiB before the next task's), not the stream reader. It is now logged (`app before` / `after the pipeline states`). |
| Threads | The GPU completion thread is joined by the drain and again by the destroy; the tile workers are ended in `av1_decoder_remove`; the pipeline state threads are joined. |
| libaom-side memory | The fork allocates none on the heap: the decoder structure, tile data, thread data, contexts, motion vectors and segment maps are in the host pool (`host_allocate`), the frame buffers are D3D12 buffers. `aom_malloc` has no caller left on the decode path (`cb_buffer_base`, the restoration and loop filter buffers of libaom are not allocated). |
| Host pool | A `std::vector` of the player, 23.2 MiB; freed before the next decoder's is allocated. |
| Stream reader | Reads on a thread, at most 20 frames ahead, each in a buffer of its own that is reused; it does not read the whole file. The reader, its buffers and the file are locals of the task and are gone when it returns. A few MiB while a task runs. |
| Output pool | Textures and readback buffers are `ComPtr`s of the pool, released with it before the next decoder is created; `dxgi` usage confirms it. |
| md5 lists, timing records | Small (32 bytes and about 0.5 KB a frame). They were kept until the next task replaced them; they are now released at the end of their task. |
| An event handle in `upload_helper` | Never closed; the function has no caller. Closed now. |

So nothing in the code keeps 348 MiB, and the adapter agrees that the buffers are gone.
What is left is how the system charges the app:

1. **The memory comes back late.** D3D12 does not free a buffer in `Release`: the
   destruction is queued in the system's video memory manager, which finishes it later
   ("the call may return prior to the underlying surface memory being fully reclaimed",
   WDK, `D3DDDICB_DESTROYALLOCATION2FLAGS`). The player measured within milliseconds of the
   release, and the refused tasks that followed took no time either. The new
   `MEMORY app settle after the release` line says whether and after how long it comes
   back. If this is it, the wait the player and the guard now do is the fix.
2. **The system keeps it** for the process, for reuse or for good. The decoder's
   default-heap buffers, which the CPU never maps, are 412.8 MiB (the frame buffer pool
   alone 335.0); the buffers the CPU maps are 269.1 MiB. The `MEMORY destroy released
   <type>` lines say which release does not raise what the app has left. A `-noguard`
   task then tells reuse from loss: if the next decoder is created and `app after the
   decoder` is about where it was after the first one, the memory was reused and the
   guard must not count it; if the creation loses the device, it is lost.
3. **It is taken while decoding**, by something outside the decoder's buffers, and not
   given back. The `MEMORY app decoding, first frame out` and `30 frames out` lines say
   so: they should be `app after the decoder` plus the output pool (100.5 MiB of textures,
   and 94.9 MiB of readback buffers in an md5 run).

**What changed.**

- The player logs the app's memory and the video memory at every step (list below).
- The decoder logs its own release: `MEMORY destroy <step>`, one line at the start, one
  after the GPU thread is joined, one after the buffers of each memory type are released
  (the mapped ones first, the default-heap ones last), one at the end. Each has the
  `dxgi` usage and what the app's budget callback says is left.
- After a decoder and its output pool are released, and before the next decoder is
  created, the player waits until the app's memory is within 16 MiB of what it was at
  the first task of the launch, at most 2 s, checking every 20 ms.
- The budget guard no longer refuses at once (see [Budget guard](#budget-guard-memory-refused)).
- The pipeline states are waited for before the first task
  (`rav1g_device_wait_pipelines`; `av1_wait_pipeline_cache_handle` in the C++ library).
- The task's md5 state and timing records are released at the end of the task; the md5
  file being saved is closed there.

None of this touches a frame: the decoded output is the same.

**The `MEMORY app <where>` lines.** Every `app` line is followed by a `MEMORY dxgi
<where>` line with the same text, and in front of that by a `MEMORY pools <where>` line where
the system has the two pools
([The two memory pools](#the-two-memory-pools-memory-pools-hevcplayback));
`grep "MEMORY app"` gives the app's memory along a launch. In the order they appear:

| `<where>` | When |
| --- | --- |
| `before the pipeline states`, `after the pipeline states` | Once per launch, around the creation of the compute pipeline states. |
| `task start` | Before the task opens its stream. |
| `stream reader at the first key frame` | The reader thread runs, the first key frame is read. |
| `before the decoder is destroyed`, `after the decoder was destroyed` | Around `rav1g_decoder_destroy`, when the task needs another decoder, or at the end of a task that failed or had `-r`. The decoder's `MEMORY destroy` lines are in between. |
| `before the output pool is released`, `after the output pool was released` | The textures and readback buffers of the decoder before. |
| `after the host pool was released` | Only in packages before 2026-11-12, where the host pool was the player's: now it goes with the decoder, in front of `after the decoder was destroyed`. |
| `settle after the release` | A line of its own, see below; then `after the settle wait`. |
| `before the decoder`, `after the decoder`, `after the failed decoder creation` | Around the creation, as before (no `dxgi` twin: the decoder's own `dxgi` lines are there). |
| `decoding, first frame out`, `decoding, 30 frames out` | From the decode loop, after the decode call that follows the first and the 30th output frame. The output pool has its images at the first. |
| `before the drain`, `after the drain` | Around the flush that waits for the last frames. |
| `after the last frame left the output queue` | Nothing of the task is in flight or queued. |
| `after the task's md5 and timing records were released` | |
| `task end, stream reader closed` | The reader, its buffers and the file are gone. |

```text
MEMORY app before the decoder is destroyed: usage N.N MiB of limit 1024.0 MiB, N.N MiB left
MEMORY dxgi before the decoder is destroyed: local budget N.N MiB, usage N.N MiB, ...
MEMORY destroy start: dxgi local usage N.N MiB; the application has N.N MiB left for a decoder
MEMORY destroy GPU thread joined, buffers not yet released: dxgi local usage N.N MiB; the application has N.N MiB left for a decoder
MEMORY destroy released DeviceUpload, 14 buffers, 32.3 MiB: dxgi local usage N.N MiB; the application has N.N MiB left for a decoder
MEMORY destroy released HostRW, 9 buffers, 164.6 MiB: ...
MEMORY destroy released UploadUAV, 1 buffers, 72.2 MiB: ...
MEMORY destroy released DeviceOnlyConst, 5 buffers, 0.8 MiB: ...
MEMORY destroy released DeviceOnly, 7 buffers, 412.0 MiB: ...
MEMORY destroy end, command queue, list and allocators released: dxgi local usage N.N MiB; the application has N.N MiB left for a decoder
MEMORY app after the decoder was destroyed: usage N.N MiB of limit 1024.0 MiB, N.N MiB left
MEMORY app before the output pool is released: ...
MEMORY app after the output pool was released: ...
MEMORY app settle after the release: usage N.N MiB -> N.N MiB in N ms; without a decoder the app used N.N MiB at the first task of the launch, N.N MiB more are charged now (returned)
MEMORY app after the settle wait: ...
```

The settle line ends with `(returned)` or `(not returned within the wait)`. "What the
application has left" in the `destroy` lines is the player's budget callback: the limit
less the usage, less the output pool textures that do not exist yet. Outside an app
container the `app` lines are missing and the `destroy` lines say that it is not known.

The lines cost a few milliseconds each (a file append, and a DXGI factory for the `dxgi`
one). All but two are outside the frames of a task; `decoding, first frame out` and `30
frames out` delay the decode thread once each, the first inside the warm-up frames of a
timing run.

**The test for case 2** (`-noguard`), in one launch:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 60 -queue_size 4 -nopresent -cdefv2
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 60 -queue_size 4 -nopresent -cdefv2 -fitsize -noguard
```

Only needed if the settle line of the second task says `not returned`. The second
creation is then not checked: either `MEMORY app after the decoder` shows the app about
where the first decoder left it (the memory was reused), or the creation fails with
`0x887A0005` and the launch is over (it was not).

### The two memory pools (`MEMORY pools`, `hevcPlayback`)

**The question.** The 1 GiB of a console app is what an app gets that asks for nothing. Microsoft's
[4K video playback for UWP apps on Xbox](https://learn.microsoft.com/en-us/windows/uwp/audio-video-camera/hevc-xbox)
says that an app which declares the `hevcPlayback` capability "will be allocated 3.25GB of memory.
This is 2GB more than apps without 4K playback enabled" (and that it no longer runs next to a game:
the app is suspended and closed when one is launched). The same page has a call, for the console
only and "for apps that have HEVC enabled", that reports the app's memory as two pools: "The
`appMemory` properties refer to general heap usage. The `extendedMemory` properties provide graphics
partition information" on the consoles that have such a partition. An app that plays 4K video
declares the capability, so a decoder inside such an app does not live in 1 GiB; what it lives in
depends on which of the two pools its D3D12 buffers are charged to, and that is not written down
anywhere. `Windows::System::MemoryManager` has one usage and one limit. So the player logs the two
pools, and a package with the capability exists to measure them.

**The line.** Behind every `MEMORY app <where>` line, with the same `<where>`:

```text
MEMORY pools before the decoder: general heap usage N.N MiB of limit N.N MiB, N.N MiB left; graphics partition usage N.N MiB of limit N.N MiB, N.N MiB left; both usage N.N MiB of limit N.N MiB
```

The four numbers are those of the call, `appMemoryUsage`, `appMemoryLimit`, `extendedMemoryUsage`
and `extendedMemoryLimit`; `both` is their sums. Where the call does not exist or fails, one line
says so, once per launch, and the rest of the log is as before:

```text
MEMORY pools: not available (the activation factory of the console's application resources: hr 0x80040154): the system does not say here how the app's memory is split into the general heap and the graphics partition. This line is logged once per launch
```

`0x80040154` (class not registered) is a PC. The step in front of the HRESULT is the one that
failed: the activation factory, or `GetExtendedMemoryInfo` when the class is there and the call is
refused, which is what the page lets expect for an app without the capability. The player's decoder
code in a desktop program (`rav1g-dec -playersmoke`) has no such line: it is not an app.

**The call.** The class is `Windows.Xbox.ApplicationModel.ApplicationResources`. The Windows metadata
does not have it, so the player declares what the page gives (`LogAppMemoryPools` in
`testing/player_common/decoder.cpp`): the interface `IApplicationResourcesStatics2`,
`dd36a017-b640-45f7-a023-1615cf098923`, of the class's activation factory, with one method behind
those of `IInspectable`, `GetExtendedMemoryInfo`, which fills a structure of four 64-bit numbers in
the order above. The factory comes from `RoGetActivationFactory` with that interface's identifier,
the class name as a string reference (`WindowsCreateStringReference`). Both functions are in API
sets the player imports from already (`api-ms-win-core-winrt-l1-1-0.dll`,
`api-ms-win-core-winrt-string-l1-1-0.dll`), so `testing/uwp_imports/player-dlls-allow.txt` is as it
was. A line costs what a `MEMORY app` line costs.

The budget guard is not changed by any of this: it asks `Windows::System::MemoryManager`, as
before, and whether that limit moves with the capability is one of the things the measurement
below shows.

**The capability in the manifest.** As the page declares it, a restricted capability: the
namespace `http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities`
with the prefix `rescap`, which is added to `IgnorableNamespaces`, and one element behind the
ordinary capabilities. Nothing else:

```xml
<Package ... xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
         IgnorableNamespaces="uap mp rescap">
  ...
  <Capabilities>
    <Capability Name="internetClient" />
    <rescap:Capability Name="hevcPlayback" />
  </Capabilities>
</Package>
```

Restricted capabilities need an approval for the Store and none for a package that is sideloaded
([App capability declarations](https://learn.microsoft.com/en-us/windows/uwp/packaging/app-capability-declarations#restricted-capabilities):
"you can sideload apps that declare restricted capabilities without needing to receive any
approval"), which is how the test player is installed. `hevcPlayback` is not in the list of
restricted capabilities on that page; the 4K page is where it is documented.

**The package.** The default package does not declare the capability, and stays that way: the
budget guard, the sizes of the decoder and every memory result in this document are for an app of
1 GiB, the hardest case. The `hevcPlayback` package (`rav1g-testplayer-hevcplayback-x64-<run-id>`,
version `0.2.<run number>.3`) is not a build of its own. The player job unpacks the default package
of the run, `testing/uwp_package/capability_variant.py manifest` writes the capability and revision
3 into `AppxManifest.xml` and nothing else, and MakeAppx and SignTool of the Windows SDK pack and
sign the result with the certificate of the run. `capability_variant.py check` then holds the two
packages against each other, and the job fails unless the manifests differ in the capability and
the version alone, every other file is in both byte for byte (`VARIANT.txt` of the artifact has
their sha256), the variant is signed, and the default package does not declare the capability. The
imports of its programs are checked like those of the other packages. Same identity and the same
certificate as the default package, so revision 3 installs over `.0` (and `.1`, `.2`) of its run
and keeps LocalState; the way back to an app of 1 GiB is the default package of a later run, which
installs over it.

**The measurement.** `testing/console/memory_pools.txt` has the tasks: a 3840x2160 10-bit stream,
the default decoder, 60 frames, the decoder destroyed at the end of the task (`-r`), and a second
task with a decoder that an app of 1 GiB cannot hold (`-slots 4`, about 917 MiB of device buffers).
Run it on the default package, then install the `hevcPlayback` package of the same run over it and
run it again. Timing plays no part, so the state of the console does not matter. From each log:

```sh
tr -d '\r' < log.txt | grep -E "MEMORY (app|pools|dxgi) |MEMORY decoder created:|MEMORY output pool:|MEMORY budget|MEMORY REFUSED decoder"
```

What to read, in the first task:

| Lines | What they say |
| --- | --- |
| `MEMORY decoder created: ... N device buffers, ... (N.N MiB)` | What the decoder allocated: the size to look for below (about 616 MiB). |
| `MEMORY pools before the decoder` and `after the decoder`, with the capability | **The answer.** The pool whose usage rises by the device buffers of the decoder is the one the D3D12 buffers are charged to: `general heap usage`, or `graphics partition usage`. The decoder's host memory, about 23 MiB of ordinary memory, is allocated between the two lines as well and belongs in the general heap; beyond it the other pool should not move. A rise that is split says which part goes where; the buffers the CPU maps (upload, readback and the `HostRW` type) may be treated differently from the default-heap ones, and the `by type` line has their sizes. |
| `MEMORY pools decoding, first frame out` | The output pool is there: about 100 MiB of textures (`MEMORY output pool:`) on top, in the pool textures go to. `30 frames out` should be the same. |
| `MEMORY pools after the decoder was destroyed`, `after the destroyed task's output pool was released` | What each pool gets back, and what stays charged (in an app of 1 GiB up to about 250 MiB stay and are reused by the next decoder). |
| The limits of the `MEMORY pools` lines | The size of each pool. Their sum against the 3.25 GB of the page. |
| `MEMORY app ... of limit N.N MiB`, both packages | 1024.0 MiB without the capability. With it: the limit `MemoryManager` reports, and which of the pools its usage follows: the general heap, or both. The budget guard uses this number, so if it does not cover the pool the buffers are in, the guard is wrong for such an app in one direction or the other. |
| `MEMORY pools` on the default package | Whether the call works without the capability at all (the `not available` line with `GetExtendedMemoryInfo` and an HRESULT if not), and if it does, the limits of an app of 1 GiB. |
| `MEMORY dxgi before` and `after the decoder's allocations`, both packages | The adapter's budget and usage (`IDXGIAdapter3::QueryVideoMemoryInfo`): whether the local budget, 1209.6 MiB in an app of 1 GiB, grows with the capability. |

And in the second: `MEMORY REFUSED decoder` on the default package (nothing is allocated, the device
stays). With the capability either the same refusal, if `MemoryManager`'s limit did not move, or
`MEMORY budget: ... accepted` and a decoder that takes the app past 1 GiB, with the pools lines
around it as in the first task.

### The app's memory as a model (`-budget`, `-retain`)

The budget guard, the settle wait and the credit of a released decoder only run where the system
gives the app a memory limit, which is the console. Two bugs in that part of the player were found
there and nowhere else: memory a destroyed decoder left behind, and a refused creation that lost the
credit, so that the next, smaller decoder was refused as well
([above](#budget-guard-memory-refused)). So that CI runs this code too, the player's decoder code
has a model of the app's memory for the places where the system reports none, which is
`rav1g-dec -playersmoke` on a desktop device (WARP):

- `-budget N`: the app's limit is what the process uses when the first task with the flag starts (no
  decoder exists) and `N` MiB. `MEMORY app` lines are written as in the app, with `(modelled)` at
  their end.
- A decoder that exists is charged with its device buffers and its host memory
  (`Rav1gMemoryRequirements`), from when its creation has succeeded: the guard is asked inside the
  creation, before the buffers exist, as in the app.
- `-retain N`: a destroyed decoder leaves `N` MiB of its device buffers charged (all of them when it
  had fewer), until the next decoder exists. That is the console's behaviour as measured: a 4K
  decoder leaves up to about 250 MiB that the next decoder gets back.

The player then does what it does in the app: it waits for the memory to come back (2 s, it does
not in the model), counts what stays charged as available to the next decoder, and hands the sum to
the decoder's guard. One line at the start of every task says what the model is:

```text
MEMORY app model (-budget 250 -retain 160): the system gives this program no memory limit; modelled: limit N.N MiB = N.N MiB without a decoder + 250 MiB, a decoder charged with its device buffers and host memory, a destroyed decoder leaves up to 160.0 MiB charged until the next one exists
```

It is a model and not a measurement: exact, and the same in every run, which is what a check of the
player's decisions needs. It has one limit, as `Windows::System::MemoryManager` has; the two pools of
an app with `hevcPlayback` ([above](#the-two-memory-pools-memory-pools-hevcplayback)) are not in it.
The output pool is not charged (its estimate is still held back from what
the decoder may take), and what the process really gives back is measured by `rav1g-dec -memstate`.
Both are run by `testing/conformance/memory_check.py`
([warp-decoder.md](warp-decoder.md#memory-check)). In the app both flags do nothing, and a task that
has one logs `-budget and -retain do nothing in the app: the system reports the app's memory and its
limit`.

### Decoder size (`-nofitsize`)

The player creates the decoder for what the sequence header at the stream's first key
frame announces: the largest frame size (`max_frame_width`, `max_frame_height`), rounded
up to a multiple of 128 as the decoder rounds it, and 8-bit buffers for an 8-bit stream.
That is 3840x2176 10-bit for a 3840x2160 10-bit stream, the second column of the slot
table (about 42 MiB less than 4096x2176 for two slots, 52 MiB less for three), and 128
MiB instead of 656 for a 1920x1080 8-bit stream. The decoded output is the same. This is
the default since package 0.2.8.0 (on the console: md5-exact on both 4K 10-bit clips);
before, it was the flag `-fitsize`, which is still accepted and changes nothing. With
`-nofitsize` the decoder is created for 4096x2176, 10-bit, whatever the stream is, as
upstream's player does.

```text
MEMORY decoder size: 3840x2176 10-bit (fit to the stream, the stream's largest frame is 3840x2160 10-bit), slots 3, low memory parts 1; device buffers 766.1 MiB and up to 72.5 MiB for palette buffers on first use, host pool N.N MiB
Decoder size: 3840x2176 10-bit (fit to the stream, default)
```

With `-nofitsize` the first line says `(-nofitsize, the stream's ...` and the second reads
`Decoder size: 4096x2176 10-bit (fixed, -nofitsize)`.

**The flag was wrong in package 0.2.5.0**: for a 3840x2160 stream it logged `the stream's
largest frame is 32x128` and created a 128x128 decoder. The cause was the sequence header
reader behind `aom_codec_peek_stream_info` (`decoder_peek_si_internal` in
`libav1/av1/av1_dx_iface.c`, from upstream): after `reduced_still_picture_header` it read
the operating points at once and left out `timing_info_present_flag` (with the timing and
decoder model info behind it), `initial_display_delay_present_flag`, and the per-operating-
point decoder model and display delay fields. In a header without timing info that is two
bits early: the size field widths and then the sizes were read from the middle of the
level and of the fields before them, which gives exactly 32x128 for an SVT-AV1 4K header
(level 5.1, 12-bit size fields). The decoder itself never used those two values; it reads
the header with its own parser. The peek now walks the header the way that parser does
(`libav1/av1/common/seq_header_peek.h`: timing info, decoder model info, every operating
point, the frame size, and on to the bit depth), stays inside the sequence header OBU and
reports a header that ends too early. `aom_codec_stream_info_t` has a `bit_depth` field
for it.

The decoder's own parser (`read_sequence_header_obu`) is not used for the peek: it writes
into the decoder's state, reports errors with `longjmp` and needs a decoder to exist.

- An 8-bit stream gets 8-bit buffers (frame buffers of half the size); a 10-bit or 12-bit
  stream, or a header the peek cannot read, keeps 10-bit ones. An 8-bit decoder refuses a
  10-bit frame that does not fit its buffers, as a decoder refuses a frame that is too
  large.
- A stream larger than 4096x2176 in either direction gets 4096x2176 (and fails at its
  first frame, as with `-nofitsize`).
- The player creates a new decoder when the size or the bit depth differs from the one it
  has, as for `-slots`.
- Every frame of a sequence is within the announced size (frame size override, superres
  and reference scaling included), so the buffers fit. A later sequence header in the same
  file may announce a larger size; the decoder now refuses a frame that is wider or higher
  than it was created for (decode error `Failed to allocate frame buffer`) instead of
  only comparing the byte size of a frame buffer. That check is on with and without the
  flag.
- Verified on the console for 3840x2160 10-bit streams (md5-exact, packages 0.2.6.0 and
  0.2.7.0). Other sizes, and the 8-bit buffers of an 8-bit stream, have not been run
  there yet: check such a stream with `-md5_frame_check` against a
  [dav1d reference](#md5-references-from-dav1d), and with `-nofitsize` if it fails.

#### Host-side check of the peek

`testing/seq_header_check` (not part of the player build) writes sequence headers bit by
bit from the syntax tables of the AV1 specification, with known values, and checks what
the peek returns: the header of an SVT-AV1 4K 10-bit encode (for which the reader before
the fix is shown to return 32x128), timing info with and without decoder model info and
with the shortest and longest `uvlc`, one, three and 32 operating points with their own
decoder model and display delay fields, frame size fields from 1 to 16 bits wide, the
reduced still picture header, the three profiles with 8, 10 and 12 bits, and
4000 random combinations. Every header is also cut at every length (the peek must report
it and not read past the end), and wrapped into OBUs that are found again with the
decoder's OBU header reader (`libav1/av1/common/obu_util.c`), with an extension header and
with payload sizes of one to three bytes.

```sh
sh testing/seq_header_check/run.sh --mutate
```

`--mutate` also builds five copies of the peek with one read of the syntax left out
(among them the two flags the old reader did not know) and requires the check to reject
each. The workflow runs it in the `intra-check` job.

### Clears

Upstream's `av1_setup_frame` clears two buffers of the slot it has taken, for every frame:
the mode info grid (one pointer per 4x4 block, set to zero; 4.0 MiB for a 3840x2160 frame)
and the intra iteration grid, the wavefront grid (set to -1; 3.5 MiB). On the console the
processor has a fraction of its memory bandwidth for most of a playback
([the slow state](phase2-rav1d.md#console-after-step-3-rav1d-is-the-default)), so these
7.5 MB a frame were first moved off the decode thread and then removed. The flags of the
table below other than "no flag" are retired with interface version 3; the table and the
timings behind it are the record of the A/B ([phase2-rav1d.md](phase2-rav1d.md#no-clears-by-the-cpu)
has the reasons and the measurements). Since 0.9.0-alpha.7 the wavefront grid is gone:

| | no flag | `-gpuclear` | `-cpuclear` | `-syncclear` |
| --- | --- | --- | --- | --- |
| Wavefront of intra prediction | at the edges of the tiles: a few KB of the tile thread, never cleared | in the slot's grid | in the slot's grid | in the slot's grid |
| Wavefront grid, 3.5 MB of a 4K frame | not cleared: the host writes the one entry per transform block the shader reads | cleared by the frame's command list | cleared by the completion thread | cleared by the decode thread |
| Mode info grid, 4.0 MiB, rav1d's parse | kept from frame to frame, not cleared | kept | kept | kept |
| Mode info grid with `-parser c`, or with `-parseopt cleargrid` | cleared by the completion thread | cleared by the frame's command list | cleared by the completion thread | cleared by the decode thread |

- **No flag.** A transform block of an intra block is predicted in the iteration behind the
  highest one of the neighbours it reads. The host used to keep the iteration of every 4x4
  unit in the slot's grid and read the neighbours back from it, which is why every unit no
  block wrote had to read as "no iteration". It now keeps the iterations along the border of
  what a tile has decoded: one entry per column for the row above, one per row of the
  superblock row for the column to the left, with where the decoded part ends. A block reads
  only those. Of the grid it writes the one entry per transform block that
  `gen_pred_blocks.hlsl` reads, so nothing has to be cleared, and the iterations are the same.
- **`-gpuclear`.** The last commands of a frame's command list fill the grids of its slot
  (`fill_buffer.hlsl`, the shader that clears the residuals), behind everything that reads
  them. The command list is through before the frame's fence signals, and the slot goes back
  to the pool on that fence, so the next frame finds the slot clean and no thread has written
  a byte for it. The grids are memory the CPU writes and the shaders read; for this mode
  they are created as buffers a command list may write as well, which is why the mode is
  fixed when the decoder is created. Whether the console's processor sees what its GPU wrote
  there without a further step is what a run with this flag and `-md5_frame_check` says: the
  console reports itself as an adapter with one memory and coherent caches, where it does.
- **`-cpuclear`, `-syncclear`.** The completion thread does the clears right behind the
  frame's fence, before the slot is pushed back to the pool: the slot is not visible to the
  decode thread during that time, and nothing on the GPU uses it any more. With `-syncclear`
  the decode thread clears when it takes the slot.

The size of the clears depends on the frame that will use the slot next, which whoever
clears behind a frame does not know. The rule, for the three flags:

- Behind a frame, exactly the bytes the frame's own setup cleared are cleared again, and the
  two sizes are recorded in the slot.
- The next frame skips a clear only if the recorded size is exactly the size it would
  clear itself. The grid is then byte for byte what the clear on the decode thread would
  have left.
- In every other case the decode thread clears as before: first use of a slot, a frame
  of another size, a slot that came back without a completed frame (decode error).

Not cleared by anybody else, because they are small or depend on the next frame:

- the per-tile clears (`memset_tile`): the tile descriptor and the counters of the tile's
  block lists, 12,368 bytes per tile, and 40 KiB more for every 1,024 wavefront iterations a
  tile reaches past its first 272. The tile thread reads and counts them right away. This is
  what the CPU still clears for a frame without a flag;
- with `-intrav2` (retired since): the intra iteration grid was not cleared at all by frames
  on its path, and the schedule's cell map was cleared once every 255 frames of a slot;
- the coefficient buffer: there is no per-frame clear to move. The entropy decoder
  writes only non-zero coefficients, and every IDCT shader stores zeros back over the
  coefficients it has read, so a slot's share is clean again when its frame completes.
  The only host-side clear is for a frame that was set up but never submitted, and it
  stays where it was.

With `-gputime` the summary shows who cleared how much:

```text
GPUTIME cpu memsets (frame + tile)                ...                                        N.N MB cleared per frame
GPUTIME cpu clears, completion thread             ...                                        N.N MB cleared per frame
GPUTIME gpu clears, end of the command list       ...                                        N.N MB cleared per frame
GPUTIME cleared per frame, bytes: cpu decode and tile threads N, cpu completion thread N, gpu N
```

The first line is what the decode and tile threads clear (`memset`, `memset_tile`), the
second what the completion thread clears behind a frame (`async_clear`, booked on the
frame whose completion triggered it), the third the clears of the frame's command list:
its time is the GPU stage `slot_clear` of the stage table, from the timestamp behind the
output copy to the one behind the clear. The fourth line has the three as bytes, since a
tenth of a MB is more than what is left without a flag. With `-progress` every frame line
ends with its own three numbers (`| cleared memset=N completion=N gpu=N`). With `-cpuclear`
`wait_slot` includes waiting for a slot that is being cleared: if the decode thread needs a
slot at the moment its frame completes, it waits for the clear instead of doing it.

**Console result (2026-11-11, package 0.2.5.0, two slots, both 4K clips): md5-exact, no
gain.** `cpu memsets` on the decode thread went down by the 3.3 to 4.3 ms per frame that
moved, `cpu wait_slot` went up by 1.5 to 3.7 ms, and the completion thread spent 3.6 to
3.9 ms per frame on the clears. With two slots and a decode thread that is the slower
side, the slot a frame needs is the one that has just completed, so the decode thread
waits for the clear it used to do itself. Runs with the same settings differ by about
1 fps on the SVT-AV1 clip, so the remainder cannot be told from noise. The flag stayed off
then; with rav1d's parse the GPU is idle two thirds of the time and the clears on the
completion thread became the default (package 0.2.140.0), until no clear was needed
(0.2.146.0).

### Timing: the four ways of the clears

All four lines in `args_av1.txt`, same clip, behind a warm-up task, so that all of it is in
the console's slow state:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -cpuclear
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -gpuclear
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -syncclear
```

The first line is the default of package 0.2.144.0. The third task creates a decoder of its
own (its grids are buffers the GPU may write), and so does the fourth, which goes back to
the usual ones. Compare in the four summaries:

- `cleared per frame, bytes`: 3.5 MB of a 4K frame on the completion thread with
  `-cpuclear`, on the GPU with `-gpuclear`, on the decode thread with `-syncclear`, and a few
  KB on the tile threads without a flag;
- `cpu clears, completion thread`, `cpu memsets (frame + tile)`, and `gpu clears, end of the
  command list` with the stage `gpu slot_clear`: what the clear costs whoever does it;
- `cpu parse: block lists`: the lists, where the wavefront is kept;
- `cpu entropy/tile decode, thread sum`: the parse with everything in it, which the clears of
  `-cpuclear` take memory bandwidth from;
- `cpu decode thread, setup to submit`, `wall between decoded frames` and the "per OUTPUT
  frame" line: the result.

Add `-parseopt cleargrid` to a line to have the mode info grid cleared for every frame as
well (7.5 MB a 4K frame instead of 3.5; with the line without a flag the completion thread
clears it).

### Timing: the four combinations

All four lines in `args_av1.txt`, same clip, all with `-cdefv2` (the lines as they were
run on 2026-11-11; the flag is the default now, so are `-fitsize` and part 1 of `-lowmem`
in the lines further down, and `-asyncclear` is `-cpuclear`):

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2 -slots 3
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2 -asyncclear
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2 -slots 3 -asyncclear
```

The second and fourth task recreate the decoder (the slot count changes); the third does
too, going back to two slots. Compare in the four summaries:

- `wall between decoded frames` and the "per OUTPUT frame" line: the result;
- `cpu wait_slot`, `cpu wait_sec_slot`, `cpu wait_fb` and `gpu idle gap before the frame`:
  what a deeper pipeline is meant to remove;
- `cpu memsets (frame + tile)` against `cpu clears, completion thread`, and `cpu setup`:
  what `-asyncclear` moved;
- `cpu wait_output` and the output-buffer wait lines: if these grow with `-slots`, the
  output pool has become the limit.

`gpu busy` and the GPU stage table should not change: the flags do not touch what the
GPU does.

With package 0.2.5.0 the two `-slots 3` tasks did not run (the creation removed the
device, and the tasks after them failed with it). A third slot needs the smaller decoder:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2 -lowmem -fitsize
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2 -lowmem -fitsize -slots 3
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent -cdefv2 -lowmem -fitsize -slots 3 -asyncclear
```

The first line against the plain `-cdefv2` task shows what `-lowmem` costs with two slots
(`cpu wait_fb`, `cpu wait_sec_slot` and the `sec=1` frames are where it would show). A
task whose decoder does not fit is refused with `MEMORY REFUSED` and the next one runs.

### Same output: md5 of every frame

As for [CDEF](#same-output-md5-of-every-frame), **in separate launches**, or with a
[dav1d reference](#md5-references-from-dav1d) and only the check task. First launch,
the reference with the pipeline to compare with (for the clears: `-cpuclear`, the default
the console has run; for the slots: no `-slots`):

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -save_md5 /streams/<clip>.ivf.md5
```

Let the app exit, then a second launch with only the check task:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -md5_frame_check
```

That is the default: no clears. The same task with `-gpuclear`, and with `-syncclear`, in
launches of their own, for the other ways; with `-slots 3 -lowmem` for the slots.

The rules of the CDEF section apply unchanged: the same `-limit` in both tasks, the
`.md5` file next to the stream, no `-gputime`, no `-try10x3`. A reference file saved for
another check of the same clip and `-limit` can be reused. The task ends with `MD5 is OK`
or a list of bad frames. Check `-slots 4` the same way if it is to be timed,
and include a clip that takes the second slot (`sec=1` in a `-gputime -progress` run of
the same clip) and one whose frame size changes (a frame of another size clears for
itself, whoever clears otherwise). `-gpuclear` is the one way in which the processor reads
memory the GPU wrote: a wrong frame with it and a right one without says that the two do not
see the same memory there.

The memory changes need the same check, each as its own launch against the same
reference: the default decoder, `-nofitsize`, `-lowmemparts 0`, `-lowmem`, and `-nofitsize
-lowmemparts 0` (the decoder of package 0.2.7.0); `-lowmemparts 1`, `2` and `4` tell the
parts apart if `-lowmem` fails. A clip with screen content (palette
blocks) checks the palette buffer that is created on first use; the two 4K clips have
none.

## Hidden frames (`show_existing_frame`)

Most AV1 encodes have frames that are decoded but not shown at once: alt-refs, and with a
hierarchical (random-access) structure about half of all frames. Such a frame is shown
later by a frame header with `show_existing_frame`, which decodes nothing and names the
reference to output.

**The hang (up to package 0.2.8.0).** The decoder made the output of a hidden frame while
it decoded the frame: `av1_postprocess_copy_output` (`libav1/dx/loopfilters.cpp`) took an
output buffer from the player for every frame with `show_frame` *or* `showable_frame` and
recorded the copy into it, and the buffer stayed with the frame until its
`show_existing_frame`, or until the frame left the reference map. An SVT-AV1
random-access stream decodes, after its key frame, the hidden frames 16, 8, 4 and 2 of
the first group before the first shown frame. With `-queue_size 4` those four held the
whole pool, and the next frame waited in the player's callback for a buffer that only a
later `show_existing_frame` could have handed over:

```text
Got first frame (0) 3840 x 2160 x 10
GPUTIME output-buffer wait #1 BLOCKED: pool 4, free 0, held by decoder 4, queued or on display 0
```

A stream with fewer hidden frames at a time did not hang, but the buffers they held were
missing from the pool (a 1080p stream with 207 hidden frames of 639 hit the limit 23
times, with waits up to 25 ms). A larger `-queue_size` only moves the point where it
stops.

**The fix (package 0.2.9.0).** An output buffer is taken only for a frame that is output,
when it is output:

- A frame with `show_frame`: as before, at the end of its own command list.
- A frame without `show_frame`: nothing. No output buffer, no output copy, no film
  grain. Its frame buffer is in the reference map like any other reference.
- `show_existing_frame` (`av1_decode_sef` in `libav1/dx/av1_core.cpp`): takes the output
  buffer then and submits a command list of its own that copies the frame buffer of the
  referenced frame into it, with film grain. Upstream had this path for a frame that is
  shown a second time; it is now the only one.

So the decoder never holds more output buffers than there are frames that are output and
still in flight on the GPU, and each of those is handed to the player without the decoder
needing another one. The player's pool can no longer be exhausted by the stream's
structure; `-queue_size` limits how many output frames are in flight or queued for
display, as it does for a stream without hidden frames.

Why the copy is right:

- **Order on the GPU.** The decode thread submits the command list of a frame before it
  reads the next frame header, and all lists run on one command queue in the order they
  were submitted. The copy of a `show_existing_frame` is submitted after the list that
  decoded the frame, so it reads the finished frame. Nothing writes a frame buffer after
  the frame's own list (borders included), so the copy reads what an output copy at the
  end of the frame's decode would have read.
- **Lifetime of the frame buffer.** The copy takes a reference to the frame buffer while
  the reference map still holds the frame, and the completion thread gives it back after
  the fence of the copy's list. Until then the buffer cannot return to the pool, so no
  later frame can be decoded into it, whatever the frames that follow do to the reference
  map. (A frame in flight holds its references the same way.)
- **Film grain.** The header reader loads the film grain parameters that were stored with
  the frame (`cm->film_grain_params = frame_to_show->film_grain_params`, the
  `load_grain_params` of the specification, random seed included) before it calls the
  copy, also when the frame shown is a key frame and the reference map is refreshed with
  it. The copy applies those. A hidden frame that is showable carries its parameters in
  its own header, so they are the ones an output copy at decode time would have used.
- **Output order and timestamps.** The work item of the copy is queued behind those of
  the frames before it, and the completion thread hands the images to the player in that
  order: output is in the order in which the bitstream shows frames. An output carries
  the `user_priv` of the `aom_codec_decode` call whose data contained the shown frame or
  the `show_existing_frame` header.
- **Staging buffer.** Every output copy goes through the one back buffer the filters
  share; each list writes it and reads it back before it ends, and the lists do not
  overlap on the queue.

**Output contexts.** The copy does not take a pipeline slot: it would wait behind the
frames in front of it on the queue, and for that time one frame less could be in flight,
at every second frame of a random-access stream. The decoder has two output contexts
instead (`OutputThreadDataCount` in `libav1/dx/types.h`): a command allocator and a fence
each, 32 KiB for the film grain constants and a buffer for the film grain templates (36.4 KiB)
and offsets, four buffers of 0.20 MiB together at 3840x2176. A third `show_existing_frame` while two copies
are in flight waits for the first (`wait_slot` in its record). A copy in flight keeps the
frame buffer it reads out of the frame buffer pool, like a reference of a frame in
flight; that can cost a wait for a frame buffer (`wait_fb`), not a deadlock.

**Timing lines.** A copy has a `-gputime` record of its own (`sef=1` in the frame lines,
stages `film_grain`, `copy_plane`, `output_copy`). In the summary the copies have their
own line and are not in the per-frame lines; see [Log lines](#log-lines). A hidden frame
no longer has `copy_plane` and `output_copy` stages, so its GPU time is that much
shorter and the copy's is that much longer: the work per output frame is the same.

**What does not change.** A stream in which every frame is shown never reaches
`av1_decode_sef` and its frames take the path they took: same command lists, same output
buffers, same order. The only difference for it is the 0.13 MiB of the two idle output
contexts.

**Not run on the console yet** (the change was made without one). To check, each against
a [dav1d reference](#md5-references-from-dav1d), since the original path cannot decode
these streams and so cannot write one:

```text
-i /streams/<random-access 4K clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -md5_frame_check
-i /streams/<random-access 4K clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -lowmem -slots 3 -md5_frame_check
-i /streams/<random-access 4K clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -gputime -nopresent
```

- `MD5 is OK` on the random-access 4K clip (the one that hung), on a 1080p clip with
  hidden frames, and unchanged on the two low-delay 4K clips; each with two slots and
  with `-lowmem -slots 3`. One md5 task per launch.
- A clip with film grain and hidden frames, if one is at hand: the grain of a frame shown
  with `show_existing_frame` is the part of this that no clip has exercised here.
- In the `-gputime` run: no `BLOCKED` line without its `resumed` line (since
  `v0.9.0-alpha.11` only the first waits and long ones have lines), "held by decoder"
  never above the slots plus one, `frames decoded` and `output` as dav1d counts them, and
  the `show-existing copies` line (their GPU time should be the `copy_plane` and
  `output_copy` time of a shown frame).

## Global motion

**The bug (upstream; in every package before this change).** A 1080p 10-bit 4:2:0 stream (4 tile
columns, many hidden frames, no film grain) decoded md5-identical to dav1d except in the
frames with global motion and in the frames predicted from them. The first one is output
frame 525: an inter frame with a rotzoom model on ALTREF (`is_global[7]`,
`is_rot_zoom[7]`), the only frame with global motion among the first 600 decoded, and the
only wrong output among them. Against dav1d, 584 luma samples differ (by up to 436 of
1023), all inside x 1852..1890, y 620..644, and about 140 samples of each chroma plane in
the same place. The same wrong md5 came out with `-cdefv1`, `-nofitsize`,
`-lowmemparts 0`, and with two and three slots.

**What the samples say.** The block there is a 32x16 `GLOBAL_GLOBALMV` block with a wedge
mask, at x 1856, y 624: LAST, which has no global motion in that frame, and ALTREF with
the rotzoom model. On one side of the wedge the decoder's output is the warped ALTREF
prediction, as in dav1d. On the other side it is not the block of LAST at x 1856, y 624,
but the top left corner of LAST, sample for sample: a run of 11 equal samples, then 4 one
lower, then 4 one lower again, which is how every row of that corner runs. So the prediction of
the reference that is not warped read `LAST[y - 624][x - 1856]`: the position of the block
was lost, the step from sample to sample was not.

**The cause.** `GLOBAL_GLOBALMV` blocks with at least one warped reference are predicted
by `inter_scale_warp_compound.hlsl` (`_hbd` for 10-bit). For a reference without a warp
that shader takes the path of the scaled-reference shaders, also when nothing is scaled:

```hlsl
int mvx = scale_value((mbx << SUBPEL_BITS) + (mv >> 16), scale.x) + SCALE_EXTRA_OFF;
...
mvx += (dx + wi) * scale.y;
```

`scale_value()` (`libav1/dx/shaders/inter_common.h`) multiplies a position by a scale, a
product that needs more than 32 bits. HLSL 5.0 has no 64-bit integers, so upstream
computed it in double precision (FXC emits `itod`, `dmul`, `dadd`, `dtoi` and marks the
shader `enableDoublePrecisionFloatOps | enable11_1DoubleExtensions`). The console creates
the pipeline state for such a shader without an error, but the result of `scale_value()`
is 0 there: exactly what the samples show. No other shader path that runs on these
streams uses double precision; all twenty `inter_scale_*` shaders do, and nineteen of them
only run for scaled references, which the test streams do not have. That this is what the
console does is concluded from its output, not measured on it: the md5 run below is the
proof.

**The fix.** `scale_value()` splits the scale into its upper bits and its lowest eight, so
that both partial products fit 32 bits, and rounds the sum the way libaom's `scaled_x()`
does (to 1/1024 sample, away from zero). The results are the same as with working double
precision, for every position and scale a frame can have, so a GPU that executed the old
code writes the same frames with the new one. Nothing else changes: the shaders of frames
without global motion and without scaled references are byte for byte the ones of the
build before.

The decoder also logs once per launch what the device says about double precision
(`GPU double precision shader operations: reported` or `not reported`), for the record;
no shader depends on it any more.

### Host-side check of the warp shaders

`testing/warp_check` (not part of the player build) compiles the shaders that predict
warped blocks as C++ (attributes, semantics and register bindings stripped with `sed`,
`testing/warp_check/hlsl_shim.h` for the rest): `inter_warp` for a block with one
reference and a local or a global warp, `inter_scale_warp_compound` for `GLOBAL_GLOBALMV`
blocks, their `_hbd` builds, and `inter_ext_borders`, which extends the border of every
reference frame. It runs them on generated frames laid out like the decoder's frame pool
(16 samples of border of which the decoder extends 12, the padding to 128, garbage
wherever the decoder defines nothing), with block records as `gen_pred_blocks.hlsl` writes
them and constants as `prediction.cpp` sets them.

The reference is libaom's C code of this tree, compiled as it is: `av1_make_inter_predictor`
with `av1_allow_warp` and `av1_warp_plane` (`av1_warp_affine_c`,
`av1_highbd_warp_affine_c`), the convolve functions, the difference weighted mask and the
mask blend, called for each block the way libaom's decoder calls them
(`testing/warp_check/ref_glue.c`; the two functions of libaom's block path that the fork
removed are repeated there). The whole pool must be byte identical afterwards: the frame,
the reference frames, the padding around them.

What the generated frames cover:

- 8-bit and 10-bit; frames from 8x8 to 1920x1080, with sizes that are multiples of 64,
  multiples of 8 only, neither, and odd;
- every block size that can be warped (8x8 to 128x128, the 1:2, 2:1, 1:4 and 4:1 shapes
  included), at the first and the last position of a row and of a column and in between,
  so also blocks that reach beyond the frame;
- global motion models of every type: rotzoom and affine as warps, translation and
  identity as the reference of a `GLOBAL_GLOBALMV` block that is not warped; local warp
  models from `find_projection()` and random ones, with models that send the block far
  outside the reference;
- `GLOBAL_GLOBALMV` with both references warped or one of them, with every compound
  type (average, distance weights, wedge, difference weights with the mask handed to
  chroma), every interpolation filter, vectors that point beyond every edge;
- with and without residual;
- frames whose references do not all have the frame's size (reference scaling, spatial
  layers): reference 0 is a frame of half, twice, or 8/16 to 16/8 of the frame's size, and the
  warped blocks have references of the frame's size, as they always do. The frames of the
  pool have layouts of their own, in buffers of the largest frame's size, as in the decoder;
- `scale_value()` on its own against libaom's `scaled_x()`, 400000 positions and scales;
- one frame with the block of the console failure: 1920x1080 10-bit, the 32x16 wedge
  block at x 1856, y 624, LAST plain, ALTREF with the model of that frame;
- one frame, 8-bit and 10-bit, with the block of the spatial layer vectors: a 1280x720 frame
  whose LAST is a 640x360 frame and a 64x64 block with a local warp from GOLDEN, 1280x720,
  at x 960, y 528.

Every frame runs twice: with double precision in the shaders working, and with every
double precision operation yielding 0, which stands for the console. The check also
counts the double precision operations the shaders execute, and fails if there is one.

```sh
sh testing/warp_check/run.sh             # the check
sh testing/warp_check/run.sh --mutate    # and fourteen mutated shaders, which must all fail
```

Further arguments go to the check: `--cases N` (frames per common size, default 24), `--seed S`,
`-v` (show every mismatch). It ends with

```text
warp_check: scale_value() against libaom's scaled_x(), 400000 values: identical with double precision, identical without
warp_check: console case (1920x1080 10-bit, 32x16 GLOBAL_GLOBALMV wedge block at x 1856 y 624, LAST plain and ALTREF rotzoom): identical
warp_check: spatial layer case (1280x720 8-bit, LAST a 640x360 frame, 64x64 block with a local warp from GOLDEN, 1280x720, at x 960 y 528): identical
warp_check: spatial layer case (1280x720 10-bit, LAST a 640x360 frame, 64x64 block with a local warp from GOLDEN, 1280x720, at x 960 y 528): identical
warp_check: 627 frames, 8-bit and 10-bit, 4399 blocks: 1449 GLOBALMV with a global warp, 1472 with a local warp, 1478 GLOBAL_GLOBALMV (866 of them with one reference not warped)
warp_check: 246 of the frames, with 1831 of the blocks, have a reference 0 of another size than the frame
warp_check: frames that differ from libaom: 0 with double precision, 0 without
warp_check: double precision operations executed by the shaders: 0
warp_check: the warp shaders and libaom write identical frames
```

and exit code 0. On the shaders before the fix it ended with

```text
MISMATCH console case, 1920x1080 10-bit, without double precision
  769 bytes differ; first in the frame, plane 0, x 1856 y 624: shader 80, libaom 691
  in the 32x16 block at x 1856 y 624, GLOBAL_GLOBALMV, ref 1 (identity, mv 0,0) + ref 7 (rotzoom warp), wedge, with residual
...
warp_check: frames that differ from libaom: 0 with double precision, 247 without
warp_check: double precision operations executed by the shaders: 9860032 (the console does not execute them)
warp_check: FAILED
```

so with working double precision the shaders were right in every case, edges included,
and without it every `GLOBAL_GLOBALMV` block with a reference that is not warped was
wrong. The mutants of `--mutate` each change one detail: the right, the left and the
bottom edge clamp of the warp, the right edge clamp of the compound warp and of its
reference that is not warped, a shear term, the centre of the 8x8 warp unit, the
offset and the rounding of `scale_value()`, two group syncs, and the size a block is
clamped to (see below). The workflow runs the check with `--mutate` in the job
`warp-check`.

**The size of the block's own reference.** `inter_warp.hlsl` and `inter_warp_hbd.hlsl`
clamped the coordinates of a warped block with `cb_dims`, which
`av1_prediction_run_all()` fills with the size of reference 0, whatever reference the
block has. In a frame whose references all have its size that is the same number. In the
upper layer of a stream with two spatial layers it is not: LAST is the frame of the lower
layer of the temporal unit, half the size, and a block with a local warp from an earlier
frame of the upper layer was clamped to the lower layer's size. That made every 1280x720
frame after the first of AOM's `av1-1-b8-22-svc-L2T*` vectors wrong (the first has the
lower layer as its only reference, and a block with a scaled reference cannot be coded
with a local warp). The shaders now clamp with `cb_refplanes[refplane]`, the block's own
reference, as the shaders for frames with scaled references always did. Three mutants are
the shaders as they were (8-bit, 10-bit, and the same mistake put into the compound warp),
and the check rejects them:

```text
warp_check: mutant rejected as expected: size of reference 0, not of the reference of the block, as the clamp of the warp (8-bit; the code before the fix)
```

`inter_warp_compound(_hbd).hlsl` had the same clamp and got the same change; no pipeline
state used those two (`GLOBAL_GLOBALMV` blocks go through `inter_scale_warp_compound`), and
they have since been removed.

**No warp from a scaled reference.** libaom's `av1_allow_warp()` refuses the warp of a
scaled reference before it looks at the model, and so does the specification (`useWarp` in
section 7.11.3.1 needs `is_scaled(refFrame)` to be 0): a `GLOBALMV` or `GLOBAL_GLOBALMV`
block whose reference is scaled is predicted from its motion vector, also when the
reference has a rotzoom or affine model. The host and `gen_pred_blocks.hlsl` asked the
model only. `av1_setup_frame()` now decides per reference (`td->gm_warp`), and the three
places that asked the model read that: `av1_mi_push_block()`, the constants of
`gen_pred_blocks.hlsl`, and the constants of the compound warp shader. A local warp needs
no test: the motion mode of a block with a scaled reference cannot be a local warp
(`motion_mode_allowed()`), so the bitstream has none. The check follows the rule (a
reference frame of another size has no warp model there); the rule itself is host code,
which the check does not run.

**Looked at and not a defect**: `inter_scale_compound_diff_luma(_hbd).hlsl` hands the mask of
a difference weighted block to chroma without a case for blocks 4 samples wide, and so does
`inter_compound_diff_luma(_hbd).hlsl`. A block with two references is at least 8 luma
samples wide and high (`is_comp_ref_allowed()`), so the thread that stores a word of the
mask always finds its second half in a thread of the same block.

What the check does not run: `gen_pred_blocks.hlsl` and `av1_mi_push_block()`, which
decide which blocks are warped (the records are written by the check, following them);
the chroma of warped blocks smaller than 16x16, which the translation shaders predict;
OBMC and inter-intra on top of a warped block; a `GLOBAL_GLOBALMV` block whose reference
that is not warped is scaled (the shader scales it; the check has no reference code for
that, and the conformance run's stream with scaled references has no global motion).

### Console run

**Not run on the console yet.** To check, against
[dav1d references](#md5-references-from-dav1d), one md5 task per launch:

```text
-i /streams/<1080p clip with global motion>.ivf -t 6 -frate -1 -limit 1000 -queue_size 4 -progress -nopresent -md5_frame_check
```

- `MD5 is OK` over at least 1000 frames of the 1080p stream above (frames 525, 601, 613,
  697 and 699 have global motion; errors used to spread from about frame 603 on).
- Unchanged `MD5 is OK` on the four 4K clips, none of which has global motion.
- The line `GPU double precision shader operations: ...` in the log, for the record.
- If a stream with scaled references is at hand: it runs the other nineteen shaders that
  used double precision, which no clip has exercised here.

## Super-resolution

A frame with `use_superres` is coded at a smaller width and upscaled horizontally after CDEF
(the upscaling process of the specification, in the decoding process chapter; libaom's
`av1_upscale_normative_rows()`). Upstream decoded such frames wrong on every GPU: the
SVT-AV1 stream of the conformance run (`superres-mode=2`, all denominators) had every frame
wrong on WARP and on the console, the key frame with about 85% of its samples off by up to
several hundred.

**Cause.** Which buffers the filters of a frame use depends on which filters it has. With
CDEF and superres and without loop restoration, CDEF writes into the back buffer the filters
share (`back_buffer1`) and the upscale reads from there. `av1_superres()` takes the width it
scales from out of the visible width of its source buffer, and `back_buffer1` got the
frame's layout at the frame's setup but not its visible size: that was whatever an earlier
frame had left there, 0 for the first frame. With a source width of 0 the step of the
upscale is 0, and every row of the upscaled frame is its first sample. With loop
restoration, or without CDEF, the source is a buffer whose description is complete, and
those frames were right.

**Fix.** `av1_setup_frame()` gives `back_buffer1` the frame's whole description (visible
size and bit depth next to the layout), as it does for the frame's own back buffer. No
shader changes; frames without superres never read these fields.

**Proof.** The [stage dumps](#stage-dumps--dumpstages) of the key frame on WARP, before the
fix: the dump behind CDEF, upscaled on a host as the specification says, is dav1d's frame,
sample for sample; the dump behind the upscale was a frame of constant rows (84.7% of the
luma samples differ from dav1d). After the fix the stream is md5-identical to dav1d on WARP,
64 of 64 frames, and is off `testing/conformance/expected.txt`. On the console it is
md5-identical too ([gpu-av1-decoder.md](gpu-av1-decoder.md#console-only-mismatches-located-by-stage-dumps-2026-11-12)).

**Host-side check of the shader.** `testing/superres_check` (not part of the player build)
compiles `upscaling.hlsl` as C++ (the converter and the HLSL types of `testing/sync_check`)
and runs it, with the constants `av1_superres()` gives it, over planes laid out like the
decoder's frame buffers. The reference is `av1_upscale_normative_rows()` of libaom's C code
in this tree, tile column by tile column as libaom does it. Every visible sample must be
equal, and the shader may write nothing outside the rows of the destination plane.

```sh
sh testing/superres_check/run.sh             # the check
sh testing/superres_check/run.sh --mutate    # and six mutated shaders, which must all fail
```

```text
superres_check: 792 cases, 8195300 samples compared with libaom, 0 failed
superres_check: mutant rejected as expected: the share of the rounding error in the initial subpixel position
superres_check: mutant rejected as expected: right edge clamp: the visible width instead of the last mode info column
superres_check: mutant rejected as expected: rounding of the step
superres_check: mutant rejected as expected: one filter tap
superres_check: mutant rejected as expected: left edge clamp
superres_check: mutant rejected as expected: first source word of the four output samples
```

The cases: every denominator (9 to 16) at twelve widths from 17 to 1920, among them widths
that are not a multiple of 8 or of 4 at either size, 8-bit and 10-bit, and 600 random cases
(width 16 to 4100, one to eight tile columns of random widths, 64x64 and 128x128
superblocks, noise, extremes, ramps and spikes as content). The source rows are filled up to
the last column of the last mode info unit, which is where the specification clamps, not at
the visible width. The check covers the shader, which was right; the bug was in the host
code that the conformance run covers. It runs as the `superres-check` job of the workflow.

## Semi-planar output and D3D11 interop (`-output`, `-interop`)

The decoder can write a frame into one NV12 or P010 texture in place of a buffer and three plane
textures ([output.md](output.md)). The player has three ways to run a task with it. None of them
presents: the player's display reads one texture a plane, so `-nopresent` is implied. The md5 check
(`-md5_frame_check`, `-md5`), `-save_md5` and `-o` work as they do without: the player reads every
frame back from its texture and takes it apart into the three planes the check hashes, so **the
references are the same files**.

| Flag | The images of the pool | How a frame is read back |
| --- | --- | --- |
| `-output p010` (`nv12` is the same word) | D3D12 textures with `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS`: NV12 for an 8-bit stream, P010 for a 10-bit one. The decoder's output pass writes them itself where the device allows it (the direct path) | a copy of the two planes into the readback buffer of the image, on the decoder's queue |
| `-output p010-copy` | the same textures without that flag: the decoder fills them by one copy a plane (the staged path) | the same |
| `-interop` | textures a **D3D11** device creates (`D3D11_RESOURCE_MISC_SHARED_NTHANDLE \| SHARED`, bind flags `SHADER_RESOURCE \| UNORDERED_ACCESS`, without the second where the driver refuses it) and D3D12 opens through their shared handle. The D3D11 device is created on the adapter of the D3D12 device. The decoder is created with a shareable output fence, which D3D11 opens (`ID3D11Device5::OpenSharedFence`) | for every frame the D3D11 context waits for the frame's value of the fence (`ID3D11DeviceContext4::Wait`); the frame is copied to a D3D11 staging texture and mapped. This is what an application with a D3D11 video path does |
| `-output planes` | the default: a buffer and one texture a plane | |

Without an md5 check or a file (a timing run) nothing is read back: `-output p010` then times the
decoder alone, and `-interop` waits on the fence in D3D11 for every frame and reads nothing.

Log lines:

```text
OUTPUT semi-planar: an image is one NV12 (8-bit) or P010 (10-bit) texture, which shaders may write (-output p010); frames are not presented
decoder: OUTPUT semi-planar: NV12 textures yes, written by shaders yes; P010 textures yes, written by shaders yes
decoder: OUTPUT P010 direct: the output pass writes the planes of the texture
OUTPUT semi-planar result: 300 frames; 300 read back from their texture; 0 failed

INTEROP D3D11 device created on the adapter of the D3D12 device, feature level 0xb100, with ID3D11Device5 and ID3D11DeviceContext4
INTEROP fence: the decoder's output fence (D3D12_FENCE_FLAG_SHARED) was opened in D3D11
INTEROP texture: P010 3840x2160 created by D3D11 with D3D11_RESOURCE_MISC_SHARED_NTHANDLE | SHARED, bind flags SHADER_RESOURCE | UNORDERED_ACCESS; opened in D3D12: format 104, flags 0x4 (shaders may write it: the direct path)
INTEROP result: 300 frames; 300 waited for on the shared fence by the D3D11 context; 300 read from the D3D11 texture; 0 failed: INTEROP is OK
```

The `decoder:` lines are the library's: what the device says about the two formats, and which path the
frames take (`direct`: the output pass writes the texture; `staged`: it writes the back buffer and a
copy a plane follows). A step of `-interop` that the device refuses is an `INTEROP FAILED: <step> (hr
...)` line: the D3D11 device, `ID3D11Device5`, the texture, its shared handle, its opening in D3D12,
the handle of the fence, its opening in D3D11, the wait. The task then ends with `INTEROP FAILED` in
its result line and is counted as one with wrong frames. A frame that cannot be read back does the
same.

In CI the player's decoder code runs its smoke tasks with `-output p010` and with `-interop` on WARP
(`player_smoke.py --semi-planar`, job `rust-output`). WARP can share between D3D11 and D3D12, so a step
that fails there fails the check. The console has to show it for its own driver.

### Console: the task lines

With the default package (`uwp_dx12_player_<version>.0_x64.msix`), slow state, the owner's app not
running. The md5 set, one launch a clip, once with each flag (8-bit clips become NV12, 10-bit clips
P010):

```text
-i /streams/<clip>.ivf -frate -1 -queue_size 4 -progress -nopresent -md5_frame_check -output p010
-i /streams/<clip>.ivf -frate -1 -queue_size 4 -progress -nopresent -md5_frame_check -output p010-copy
```

The interop mode on a 10-bit 4K clip and on an 8-bit one, each in a launch of its own; `INTEROP is
OK` and `MD5 is OK` are the result, the `INTEROP texture:` line says whether the console's driver
gave the D3D11 texture `UNORDERED_ACCESS`, the `decoder: OUTPUT ... direct` or `staged` line which
path the frames took:

```text
-i /streams/d2_300.ivf -frate -1 -queue_size 4 -progress -nopresent -md5_frame_check -interop
-i /streams/j4k40.ivf -frate -1 -queue_size 4 -progress -nopresent -md5_frame_check -interop
```

Timing, the default against the semi-planar kinds, for `d2_300` and for `j4k40`, each block in one
launch behind a warm-up task. To read: the frames per second, `gpu busy`, and the stages
`film_grain`, `copy_plane`, `output_copy` (the direct path has no copy: its `output_copy` is two
state changes), and the `MEMORY output pool` line (one texture an image against three):

```text
-i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010
-i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010-copy
-i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -interop
```

## Colour of the stream (`COLOUR`)

The library passes on what a stream says about its colour, with every frame: the colour description
of its sequence header and the HDR metadata that goes with it ([color.md](color.md) has the values
and what an application does with each). The player logs it, with the first frame of a task and
with every frame that says something else than the frame before it, as the one line
`rav1g_color_text` of `rav1g.h` makes of a frame:

```text
COLOUR frame 0: primaries 9 (BT.2020) transfer 16 (PQ) matrix 9 (BT.2020 NCL) range limited chroma pos 2 (colocated); MDCV R 0.6800,0.3200 G 0.2650,0.6900 B 0.1500,0.0600 W 0.3127,0.3290 L 0.0050..1000 cd/m2 [44564,20972 17367,45220 9830,3932 20493,21561 256000 82]; CLL 1000/400
COLOUR frame 0: primaries 2 (unspecified) transfer 2 (unspecified) matrix 2 (unspecified) range limited chroma pos 0 (unknown), no colour description; no MDCV; no CLL
```

The code points are the numbers of the stream with their names; `MDCV` is the mastering display
(the chromaticities of red, green, blue and the white point, the smallest and the largest luminance,
and in brackets the numbers of the metadata OBU), `CLL` is MaxCLL/MaxFALL; `no MDCV` and `no CLL`
for a frame without them. The first line is an HDR10 stream, the second a stream that says nothing,
which most test vectors are.

The player only logs the values. Its own picture is upstream's conversion, which does not look at
them: it is a test player, and a frame on its screen is there to be seen, not to be judged for
colour. In CI the player's decoder code logs the line for the HDR10 stream of the conformance set
(`player_smoke.py`).

## Layers and new sequences

**One frame per temporal unit.** A stream with spatial layers has one shown frame per layer in
a temporal unit. The decoder used to output all of them. The output process of the
specification (section 7.18.1) leaves the choice to the application and says what one that
displays the video does: one frame per temporal unit, the highest spatial layer that is in
the operating point and present in the temporal unit. libaom does that by default
(`output_all_layers` 0), and so do aomdec and dav1d; AOM's md5 files for the vectors with
two layers have that frame only. It is the library's default now:

- A frame's output (the copy into an output image, with film grain) is part of the frame's
  own command list, recorded before the next frame of the temporal unit is read. So the
  decision is taken from the OBU headers behind the frame (`av1_frame_is_output()` in
  `libav1/av1/decoder/obu.c`): a shown frame is output unless an OBU of a frame of a higher
  spatial layer that is in the operating point follows before the next temporal delimiter or
  the end of the data of the `aom_codec_decode` call. A frame that is not output takes no
  output image, like a frame that is not shown.
- A stream without layers has no such OBU: every shown frame is output, as before.
- `aom_codec_control(ctx, AV1D_SET_OUTPUT_ALL_LAYERS, 1)` gives every shown frame (the
  behaviour before); `AV1D_SET_OPERATING_POINT` selects the operating point of the sequence
  header by its index (default 0, the first; an index the stream does not have selects 0, as
  in libaom; it takes effect at the next sequence header). Both controls were "incapable"
  before. In the player and in `warp_decoder`: `-alllayers`, `-oppoint <n>`.
- An application has to pass one temporal unit per `aom_codec_decode` call, or data that
  keeps its temporal delimiters: with two temporal units in one call and no delimiter between
  them the frames of the first would count as lower layers of the second.

**A sequence that does not fit the decoder.** A decoder is created for a frame size and a bit
depth, which the player takes from the sequence header at the first key frame. A later
sequence can announce larger frames or more bits (`av1-1-b8-03-sizeup.mkv`: 352x288, then
1280x720). Its first frame used to fail with `Failed to allocate frame buffer`. Now
`aom_codec_decode` returns **`AOM_CODEC_NEEDS_RECONFIGURE`** (`libav1/aom/aom_codec.h`) when
it finds a sequence header whose largest frame, rounded up to 128, or whose bit depth is more
than the decoder was created for. It has decoded nothing of the call's data and the decoder
is as it was; `aom_codec_error_detail` has both sizes. What an application does then, and
what the player and `warp_decoder` do:

1. `aom_codec_decode(ctx, NULL, 0, NULL)`: the frames of the sequence before are handed over.
2. `aom_codec_destroy`.
3. `aom_codec_peek_stream_info` on the same data, and a decoder for what it says, created as
   for the start of a stream (the player never makes it smaller than the one before).
4. `aom_codec_decode` with the same data.

A sequence starts with a key frame, so the new decoder needs nothing of the old one. The
library does not replace its buffers itself because nearly everything it would need comes
from the application at creation: the host memory (which grows with the size, so the block
the application gave is too small), the device, the queue, the pipeline cache and the budget
callback; and the application has output images of its own to size and a memory limit under
which the old decoder has to go before the new one fits. With the code an application keeps
one path for creating a decoder and takes it a second time.

In the player the output queue and the output pool of the task stay across the two decoders
(the pool makes images of the new size as the frames arrive), so the md5 check and the
presentation go on without a break. The log has

```text
RECONFIGURE: a new sequence of 1280x720 8-bit frames (Sequence of 1280x720 8-bit frames, decoder created for 384x384 8-bit); the decoder is replaced by one of 1280x768 8-bit
```

followed by the `MEMORY` lines of the destruction and of the new creation. A sequence that
needs more than the player creates (`-nofitsize`, or more than 4096x2176) is a decode error
that says so. Not run on the console yet; `warp_decoder` decodes the vector right on WARP
([warp-decoder.md](warp-decoder.md#results)).

## Experiments

For the two bugs that show on the console only (8-bit streams, references of another size;
[gpu-av1-decoder.md](gpu-av1-decoder.md#bit-fields-of-width-0-2026-11-12-candidate-fix-not-yet-run-on-the-console)).
Off by default, and on a device that follows D3D it leaves the output as it is. The task's log has
an `Experiments:` line that says what is in effect. The flags `-lfhsplit 1|2` and `-intraedgefix`
of this hunt are retired with interface version 3 ([Retired switches](#retired-switches)): none of
them changed the console's output, and the bugs were found elsewhere.

The vertical loop filter's overlapping register write caused the 8-bit mismatch. A reference-file
error caused the scaled-reference mismatch. Enable the `experiments` input on a manual dispatch
to build the uavsync package and decode the set with it. The input defaults to false.

| | What it changes | Why |
| --- | --- | --- |
| the **uavsync package** (artifact `rav1g-testplayer-uavsync-x64-<run id>`) | Every group sync of every shader is compiled as `AllMemoryBarrierWithGroupSync()` instead of `GroupMemoryBarrierWithGroupSync()` (a DXC define; the library of the package is built from those headers with the `uavsync` feature of the crates). | A group sync of the group memory orders the group memory. Several shaders also store frame buffer words in one step and have another thread of the group load them in a later step (the horizontal loop filter from edge to edge, filter intra before its residuals are added); D3D asks for a sync of all memory for that. |

The uavsync package is the default package (`rav1g.dll`, the C of clang) with these shaders. It
has the identity of the normal one and version `0.2.<run>.1` where the
normal one has `0.2.<run>.0`: it installs over the normal package of the same run and keeps
LocalState (streams, references), and the normal package of any later run installs over it.
Going back to the normal package of the same run needs an uninstall, which removes LocalState;
so run the normal package first. Its log says `Experiments: shaders uavsync`. The flags work in
it as well.

### Preparing the pipeline states (`-prepare`, `-preparetest`)

The player's device compiles all 92 pipeline states at the launch unless the task file says which kinds
to prepare ([integration.md](integration.md#preparing-the-pipeline-states-interface-version-4)):

```text
-prepare 10,pq
-i <stream> -t 4 -frate -1 -queue_size 4 -nopresent -md5_frame_check -output p010 -displaypass 1920x1080
```

- `<list>`: words separated by commas, `RAV1G_PREPARE_ONLY` with their bits: `8`, `10` (the states of
  a bit depth), `sdr`, `pq`, `hlg` (one display pass each), `grain`, `superres`, `scaled` (the
  scaled-reference states of the depths named), `core` (none of these: only the 38 states every stream
  needs). `all` is every state, as without the flag; with other words (`all,10,pq`) every state, those
  named first: the bits without `RAV1G_PREPARE_ONLY`. An unknown word ends the launch before any task.
- A decoder creation compiles what its stream needs that is not prepared, and waits for it; the player
  passes the stream's sequence header (`Rav1gSettings::stream`). The log has `PIPELINE prepare: ...` at
  the launch, `PIPELINE states: ...` when the prepared states are complete (its wall time, threads, the
  sum and the slowest ten), and per decoder `PIPELINE decoder creation: needs N states (...), M were not
  ready; waited X ms; K states left for the background thread`, with a `PIPELINE on demand ...` line for
  what it compiled and `PIPELINE in the background ...` for the scaled-reference states compiled behind it.
- `-preparetest 1`: the device prepares nothing, whatever `-prepare` says (every state through a decoder
  creation, a frame setup or the background); `-preparetest 2`: nothing is prepared anywhere (every state
  at its first dispatch, a `PIPELINE at the first dispatch of <name>` line each). The frames must be the
  same; CI runs the conformance set with both (`rust-switches`).

Both hold for the whole launch, like `-shaderpick`: the player takes them off the task lines, and the
last one of the file counts. In `rav1g-dec` they are program flags (`--tool-args` of
`testing/conformance/run.py`).

`rav1g-dec -nopipelinewait` skips the device wait and the tool's `PIPELINE states created in` line.
Use it with either interface, including `-capi`, to start the first decoder while preparation runs.
The decoder waits only for its stream's required states and logs how many remain for the background
thread. The library logs `PIPELINE states: ...` when preparation finishes. CI starts a fresh process
for each of five streams and checks the frame MD5s and that at least one creation left work.

### Shader pick (`-shaderpick`, the DXC package)

The revision 4 package (`rav1g-testplayer-dxc-x64-<run id>`, Cargo feature `shader-pick`)
embeds two sets of DXIL compute shaders. Use it to isolate a device-compiler miscompile by
choosing the bytecode for individual pipeline states. Without the flag, it uses the same
DXIL as the default package. [DXC experiment](gpu-av1-decoder.md#dxc-experiment-2026-11-15)

| Set | What it is |
| --- | --- |
| `dxc` | The default DXC `cs_6_0` build, with DXC's default `-O3`. |
| `od` | DXC `cs_6_0` with `-Od` for every shader. (Until 0.8.0-alpha.3 it defined `INTRA_MAIN_LEGACY` for `intra_main` and `intra_main_hbd`, pipelines that went with `-intrav2`.) |

Both sets require Shader Model 6.0. The old `fxc=` selector is rejected. The frozen
FXC decoder and its listing tools are on branch `fxc-sm5`.

```text
-shaderpick od=<list>,dxc=<list>
```

- A `<list>` is shader names separated by commas (the names of the `.hlsl` files of
  `libav1/dx/shaders`: `loopfilter_vert_hbd`), or `all`. A name may have `*` for any characters:
  `loopfilter_*`, `*_hbd`, `inter_*_hbd`.
- Either part may be omitted or repeated. Parts apply from left to right, so
  `od=all,dxc=loopfilter_vert_hbd` uses the `od` set for every shader except the 10-bit
  vertical loop filter. `od=loopfilter_vert_hbd` changes that shader alone.
- No spaces inside the pick.
- A nonempty pick requires the shader-pick build. An unknown shader or set is an error.
  The player logs the reason and ends the launch. `rav1g-dec` reports the error and exits with code 3.

**It holds for the whole launch.** The pipeline states are created once per launch, before the first
task, so the player takes the flag (and its value) off the task lines before it parses them, as it
does with `-sm6test`: it may stand on a line of its own or on the line of a stream, and the last one
of the file counts. One launch, one pick: a bisection is one launch per pick. In `rav1g-dec` it is a
program flag (the command line, or `--tool-args` of `testing/conformance/run.py`).

`-shaderpick od=intra_pred_hbd` selects the 10-bit intra shader compiled with `-Od`.

```text
-shaderpick od=cdef_filter_v2,loopfilter_vert_hbd
-i <stream> -t 6 -frate -1 -queue_size 4 -nopresent -md5_frame_check
```

**What the log says.** The library writes three lines when it creates the pipeline states (in the
player's log behind `MEMORY app before the pipeline states`; `rav1g-dec` prints them behind its
`SHADERS` line): one per set with the compiler and its arguments, and the pick, with the number of
shaders of every set and the names of all but the largest set:

```text
SHADERSET dxc: DXC 1.9.2602.17 cs_6_0: dxc -nologo -T cs_6_0 -E main -HV 2018 -WX -Wno-ambig-lit-shift
SHADERSET od: DXC 1.9.2602.17 cs_6_0: dxc -nologo -T cs_6_0 -E main -HV 2018 -WX -Wno-ambig-lit-shift -Od
SHADERPICK od=cdef_filter_v3,loopfilter_vert_hbd: dxc 90 (all others); od 2 (cdef_filter_v3 loopfilter_vert_hbd)
```

Without the flag the last line is `SHADERPICK none: dxc 92 (all); od 0`. A pick with many names
goes on in lines that start with `SHADERPICK +`. The player also logs `Shader pick (-shaderpick):
<pick>` when a task file has the flag. The `LIBRARY` line and `Experiments: shaders shader-pick` identify the build.

- **A shader whose `-Od` DXIL has 64-bit values** in its code takes the bytecode of the set `dxc` in
  the set `od`, and the `SHADERSET od` line names it (`default DXIL for ...`): DXC can leave the
  literals of a `?:` as 64-bit values at `-Od`, which needs 64-bit integer shader operations of the
  device. Until 0.8.0-alpha.3 that was `intra_v2` and `intra_v2_hbd`, retired with `-intrav2`.
- **A pipeline state the device refuses** is named: `MEMORY FAILED compute pipeline state <n> (<shader>,
  the bytecode of the set <set>, <bytes> bytes of bytecode): hr 0x...`, and the launch runs no task.
  (wine's vkd3d refuses the `-Od` DXIL of `gen_pred_blocks`, "invalid value
  self-reference" in its DXIL parser; WARP takes all of them.)
- **Size.** Revision 4 embeds two arrays per shader. The default package, the uavsync
  package and the release DLL embed one DXC array per shader.

In the interface it is `rav1g_set_shader_pick(const char *pick)` of `rav1g.h`, next to the other
experiment switches (`RAV1G_STATUS_INVALID_PARAM` and `rav1g_last_error` for a pick that is refused);
it holds for the devices created after the call. `rav1g::switches::set_shader_pick` and
`shader_pick_lines` in Rust.

**The build.** Pass `--variant shader-pick --dxc <dxc>` to
`testing/shader_cache/shaders.py build`. It writes `dx/shaders/dxil` and `dx/shaders/dxil_od` and
records the compiler and arguments of each set in `shader_sets.txt`. Build the library from
that root with `--features shader-pick`. CI verifies both sets in the experiment binaries.

The `rust-dxc` CI matrix decodes the conformance set on WARP with the default set, the
`od` set, and a mix. Each shard checks frame md5s and the reported pick. The smoke tests
exercise the player's task-line pick. Argument checks reject an unknown shader name and the
retired `fxc` set. The matrix runs on
manual, weekly and tag runs, and on branch pushes that change shader or pick inputs. Results are
in `rav1g-dec-dxc-<case>-<run id>`.

## Stage dumps (`-dumpstages`)

For finding the stage of the frame pipeline where two devices stop agreeing (the console and
WARP, say): `-dumpstages <frames>` copies, for the listed frames, the buffer every GPU stage
of the frame's command list has just written, and writes the copies to files. The same flag
exists in [warp_decoder](warp-decoder.md#stage-dumps), which writes the same files, and
`testing/stage_dump/stage_dump.py` compares the two sets.

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 2 -queue_size 4 -nopresent -md5_frame_check -dumpstages 0,1
```

- `<frames>` is a list like `0,3,10-12` (at most 256 frames) of decoder frame numbers:
  frames **in decoding order** from 0, frames that are decoded but not shown included. This
  is not the output order of the md5 lines when the stream has hidden frames; a
  `show_existing_frame` is not a frame of its own (its output dump is appended to the file of
  the frame it shows). For the first frames of a stream the two orders agree up to the first
  hidden frame; `stage_dump.py list` prints each dumped frame's type and `show` flag.
- The files go to `LocalState\dumps\<stream file name>_f<n>.stages`, one per frame;
  `-dumpdir /<dir>` names another directory below LocalState. The directory is created.
- `-limit <n>` counts temporal units and ends the task after n of them: give the smallest
  that covers the listed frames (a temporal unit has one shown frame and the hidden frames
  in front of it).
- **Size.** A dump is a whole frame buffer: an 8-bit 3840x2160 frame has about ten dumps of
  13.5 MB plus the residuals, 27 MB (about 150 MB a frame); 10-bit 1920x1080 about ten of
  7.2 MB plus 9 MB. The copies of a frame are readback buffers that live until the frame's
  GPU work is done, on top of the decoder: list few frames of a 4K stream. A copy that
  cannot be allocated is skipped with a `DUMPSTAGES ... no readback buffer` line.
- **Log.** `DUMPSTAGES frames ... to ...` at the start of the task, one `DUMPSTAGES frame
  <n> stage <i> <name>: ...` line per dump after the last frame, and a total.
- **Cleanup.** Fetch the `.stages` files with Device Portal and delete them, or the
  directory, afterwards: nothing else removes them, and the next run of the same stream and
  frame overwrites its file.
- The decoded output is the same with and without the flag: a dump is a copy between two
  stages that are a UAV barrier apart already. It does add a state transition of the buffer
  at each stage, so if a frame is wrong without the flag and right with it, that itself
  says the stages overlap on that device; the md5 check in the same task shows it.

The stages, in the order of a frame's command list (a frame has those that run for it):

| Stage | What is dumped |
| --- | --- |
| `idct` | the residuals of the frame (signed 16-bit samples, 128-aligned planes) |
| `inter` | the frame buffer after inter prediction, all passes |
| `recon` | after the residuals of the inter blocks were added |
| `intra` | after intra prediction: the frame before the loop filter |
| `lf_vert` | after the vertical loop filter (dumps from before 0.9.0-alpha.8, and those of the C++ decoder, also have `lf_vert_even`, after the first of its two passes) |
| `lf_horz` | after the horizontal loop filter |
| `cdef` | the buffer CDEF wrote |
| `superres_lr`, `superres` | the upscaled frame without CDEF (which loop restoration reads), the upscaled frame |
| `loop_rest` | after loop restoration |
| `borders` | the finished frame with its borders: what later frames predict from |
| `output` | the output image, after film grain, as it is handed to the application |

A dump holds the buffer as stored (the whole frame buffer with its borders and padding) and
the layout of its planes; the comparison looks at the visible samples.

Between the stages a file also has the **data buffers** the stages read besides the frame:
lists and tables, no samples. Each is copied where the first stage that reads it starts, so
it holds what that stage reads on the device, and comes with a text that says how it is laid
out (the format is in `testing/common/stage_dump.h`):

| Buffer | What it is | Read by |
| --- | --- | --- |
| `mi_grid`, `mi_pool` | the frame's mode info: one record address per 4x4 unit, and the records of the frame's tiles (block size, references, modes, transform sizes, skip, segment, ...) | `gen_pred_blocks`, `gen_lf_blocks_vert/hor` |
| `pred_blocks`, `pred_blocks_warp` | the prediction block records `gen_pred_blocks` wrote | the prediction and reconstruction stages |
| `intra_lists` | where each list of intra blocks begins, step by step, and where the last one ends (55 lists a step: `IntraTypeCount`) | the host, for the intra dispatches |
| `lf_params` | the constants of the loop filter: the frame's levels and deltas, the level per plane, segment, reference and mode, and the three limits of every level | `gen_lf_blocks_vert/hor`, `loopfilter_vert/hor` |
| `lf_blocks` | the six edge lists of the loop filter (vertical and horizontal edges of Y, U, V): per block sixteen edges, each a level, a filter length and the step to the next edge | `loopfilter_vert/hor` |
| `cdef_info` | CDEF's strength index per 64x64 block and skip flag per 8x8 block, as `cdef_lists` wrote them (the copy is behind that pass in the command list) or, without `gpucdef`, as the thread that records did | `cdef_filter` |
| `lr_info` | loop restoration: type and coefficients per unit | `loop_restoration` |

A frame has the buffers of the stages that run for it (no `lf_blocks` without loop filter).
The buffers the shaders write (`pred_blocks*`, `lf_blocks`) are copied like a frame buffer,
with a state transition in front of the copy and one behind it; the others are memory the
GPU only reads, and are copied without one. They add little to a dump: the edge lists of a
3840x2160 frame are 3 MB, the mode info as many records of 224 bytes as the frame has
blocks.

A stream that starts a new sequence the decoder cannot take (`RECONFIGURE` in the log) gets
a new decoder, whose frame numbers start at 0 again: the frame list applies to every
sequence, and the files of the frames behind the n-th such start are called
`<stream file name>.seq<n>_f<n>.stages`. `-dumpstages 0` on a stream with one size change
writes `<stream>_f0.stages` and `<stream>.seq1_f0.stages`, the first frame of each size.

Compare on the host (Python 3, no packages):

```sh
python3 testing/stage_dump/stage_dump.py list console-dumps/
python3 testing/stage_dump/stage_dump.py compare console-dumps/ warp-dumps/
```

`compare` pairs the files by frame number, prints per stage whether the planes are equal, and
for the first stage that differs the pattern of the differences in each plane: how many
samples, how large, rows and columns, the position in the 8x8 and 64x64 grid, which sample
of a 32-bit word, runs, the first samples. `--all` prints the pattern of every stage. The
other side can be a digest (hashes per row and per 8x8 block; see
[warp_decoder](warp-decoder.md#stage-dumps)): then it names the rows and blocks, not the
sizes. `compare-yuv` compares one stage with a frame of a planar file from a reference
decoder, `extract` writes one stage as a planar file.

The data buffers are compared as well, each where it stands in the frame, and a buffer that
differs is printed decoded, both sides (`--samples N` lists more than twelve entries):

- `lf_blocks`: per list the blocks that differ, where they are in the plane, and every edge
  of the block on both sides. An edge of a vertical list is `x=<column> level <n> <taps>-tap
  step <n>`, of a horizontal list `y=<row> ...`; `not filtered` is level 0, the step is the
  distance to the next edge in 4-sample units. Entries of a record that differ but that the
  filter does not reach (behind the last edge of the block) are named as such. A list of a
  plane the frame does not filter is not written and not compared.
- `mi_grid`: the 4x4 units whose mode info record differs, counted per field, with the first
  units and the values on both sides. The fields the edge list shaders read are marked `*`,
  and the line above says how many units differ in one of those. The record addresses, which
  differ from run to run, are not compared; a field no stage reads for a block may hold what
  an earlier block left in the record, so a difference in an unmarked field is not by itself
  a wrong frame.
- `lf_params`: the constants that differ, by name.
- `cdef_info`, `lr_info`: the 64x64 and 8x8 blocks, or the units, that differ. Skip entries
  outside the part that is written for the frame are counted in a `NOTE` and are not a
  difference.
- `pred_blocks`, `pred_blocks_warp`: the records that differ, as 32-bit words. Those of the intra lists have a layout
  of their own since 0.9.0-alpha.10. A dump says at which record they begin (`intra=`), and in a comparison with
  the C++ decoder (`--two-parsers`) only their number has to be the same.

- `intra_lists`: not against the other side but against the `pred_blocks` of its own side: every record of a list has
  the kind of the list (`intra_record.h`). The host counts the blocks into the lists and the shader writes the records:
  where the two disagreed about a block, a thread group would have blocks of two kinds, with different group syncs.

A buffer that only one side has (dumps of an older package, format 1) is named and left out
of the result. Three more commands take one side on its own:

```sh
python3 testing/stage_dump/stage_dump.py edges dumps/<clip>_f1.stages --dir vert --plane 0 --x 64 --y 41
python3 testing/stage_dump/stage_dump.py mi dumps/<clip>_f1.stages 16 10
python3 testing/stage_dump/stage_dump.py lists dumps/
```

`edges` prints the edge list of the block that holds a sample of a plane (and the frame's
levels), `mi` the mode info record of a 4x4 unit (column, row), field by field, `lists` checks
the intra lists as `compare` does.

What a comparison of a wrong frame says about the loop filter: if the first stage that
differs is `lf_vert` or `lf_horz` and `lf_blocks`, `lf_params` and the frame
in front of the stage are equal, the filter shader computed differently from the same
input; if `lf_blocks` differs and `mi_grid` (its `*` fields) and `lf_params` are equal, the
list shader did; if those differ too, the difference is in what the decode threads wrote.
If the frame is right with `-dumpstages` and wrong without, the copy itself changed the
outcome: then the stage did not see what the stage before it wrote.

### A model of the 8-bit loop filter on a dump

`testing/stage_dump/lf_model.py` filters a dump's own frame in front of the loop filter (`intra`) with
the arithmetic of `loopfilter_vert.hlsl`, compares the result with the dump's `lf_vert`, and does the
same from `lf_vert` to `lf_horz` with `loopfilter_hor.hlsl`, per plane: the number of samples that
differ and how many edges took which branch (4, 6, 8 or 14 taps). It reads the constants and the edge
lists from the dump (format 2), or with `--lists` from another dump or digest of the same frame, for a
dump of an older package; with a digest it also compares its own output with the digest's row hashes.

```sh
python3 testing/stage_dump/lf_model.py console/<clip>_f0.stages --lists warp/<clip>_f0.digest
python3 testing/stage_dump/lf_model.py console/<clip>_f0.stages --lists warp/<clip>_f0.digest --variant console-0.2.25
```

A stage the model reproduces was computed as the shader is written. `--variant console-0.2.25` is the
filter as the console ran it with the shaders before this change (package 0.2.25.0), with one step of the 8-tap branch of
the vertical filter changed; that is how the cause of the 8-bit mismatch was found
([gpu-av1-decoder.md](gpu-av1-decoder.md#a-paired-read-before-an-overlapping-in-place-write-2026-11-12)).
8-bit frames only; exit code 1 when a stage differs from the model.

## Shader Model 6 test (`-sm6test`)

When the feasibility test was added, the decoder used FXC Shader Model 5.0 (`cs_5_0`). Whether they could become
DXC shaders of Shader Model 6 (wave intrinsics, native 16-bit types) is a question about the
device: what the console's D3D12 takes in app mode, and how wide its waves are. Two things in
both players answer it, and neither touches the decoder: the test has its own shaders, root
signature, pipeline states and buffers (`testing/sm6test`), and the decoder's shader set, its
compilation and its output are what they were.

### Capability report (`CAPS`)

Every launch of the test player and of `warp_decoder` logs what the device reports about itself,
before anything of the decoder exists, one `CAPS ...` line each:

| Line | What it has |
| --- | --- |
| `CAPS adapter` | description, hardware or software, vendor, device, subsystem and revision ids, video and shared memory |
| `CAPS driver` | version of the user mode driver (`IDXGIAdapter::CheckInterfaceSupport`) |
| `CAPS feature level` | the highest of 11_0 to 12_2 |
| `CAPS shader model` | the highest shader model (`D3D12_FEATURE_SHADER_MODEL`), asked from 6.9 down to 6.0: a runtime refuses a request for a shader model it does not know, so the line also says which request was answered |
| `CAPS options` | `D3D12_FEATURE_D3D12_OPTIONS`: double precision, min precision, typed UAV load of additional formats, resource binding tier, resource heap tier, tiled resources tier, address bits |
| `CAPS options1` | **wave operations**: `WaveOps`, `WaveLaneCountMin`, `WaveLaneCountMax`, `TotalLaneCount`; 64-bit integers |
| `CAPS options3` | casting of fully typed formats, `WriteBufferImmediate` |
| `CAPS options4` | **`Native16BitShaderOpsSupported`** |
| `CAPS options9`, `options11` | 64-bit atomics on typed resources, group memory and descriptor heap resources; wave MMA tier |
| `CAPS options12`, `options13`, `options16` | enhanced barriers, relaxed format casting, buffer/texture copy rules, GPU upload heaps |
| `CAPS options21` | what Shader Model 6.8 added to the options (work graphs, extended command info) |
| `CAPS wave size` | whether the device reports the shader models a wave size chosen by the shader needs: `[WaveSize(n)]` is part of Shader Model 6.6 and the range form `[WaveSize(min, max, preferred)]` of 6.8, and the size has to be one the device has. There is no member for it in the options; the `wavesize` tests below try it |
| `CAPS architecture`, `gpu virtual address`, `shader cache`, `root signature` | UMA and cache-coherent UMA, address bits, shader cache flags, highest root signature version |
| `CAPS typed UAV load/store` | for the sample formats (`R8_UNORM`, `R16_UNORM`, `R16_UINT`, `R10G10B10A2_UNORM`, ...): load/store through a typed UAV, `1/1` when both are reported |
| `CAPS sm6test` | whether the test shaders are in this build, and the DXC that compiled them |

A query the device refuses is logged with its HRESULT (`CAPS options21: query failed
hr=0x80070057`) and the report goes on. The options structures are asked for by number and read
as 32-bit words, so the report is the same whatever Windows SDK the program was built with.

### The test shaders

`testing/sm6test/shaders`, compiled with the DXC of the Windows SDK the workflow builds with
(`dxc.exe` in the `10.0.26100.0` directory of the runner, DXC 1.9.2602.17 in run 43179921793, with
`dxil.dll` next to it, which validates the bytecode and signs it: D3D12 takes no DXIL without the
validator's hash). Each is one dispatch of 4 thread groups of 64 threads on known input; the
output is read back and compared with what the host computes.

| Test | Profile | What it checks |
| --- | --- | --- |
| `basic` | `cs_6_0` | the control: nothing of Shader Model 6 but the bytecode. When it does not run, the device takes no DXIL at all |
| `wave_ops` | `cs_6_0` | `WaveGetLaneCount`, `WaveGetLaneIndex`, `WaveIsFirstLane`, `WaveActiveSum`, `WavePrefixSum`, `WaveReadLaneFirst`, `WaveReadLaneAt` (the first lane, and the neighbouring lane as a filter would read the sample next to its own), `WaveActiveBallot`, `WaveActiveCountBits`, `WavePrefixCountBits`, `WaveActiveMin`/`Max`, `WaveActiveBitOr`/`And`/`Xor`, `WaveActiveAllEqual`, `WaveActiveAnyTrue`/`AllTrue`, and a sum and a count inside a branch, where only the lanes that took it count |
| `reduce_groupshared` | `cs_6_0` | the sum of the 64 values of a thread group and the sum before each thread, through group memory with six group syncs: what a Shader Model 5 shader does |
| `reduce_wave` | `cs_6_0` | the same result with `WaveActiveSum` and `WavePrefixSum` inside the wave and one group sync to put the waves together; written for waves of any size |
| `native16_math` | `cs_6_2`, `-enable-16bit-types` | `uint16_t`, `int16_t` and `float16_t` arithmetic on packed 8-bit and 10-bit samples: averages, weighted sums, differences, arithmetic shifts, clamps, a sum of absolute differences, products that wrap at 16 bits (also shifted afterwards, which is right only where the arithmetic really is 16 bits wide), a weighted sum in `float16_t` |
| `native16_load` | `cs_6_2`, `-enable-16bit-types` | 16-bit loads and stores in a byte address buffer of 16-bit samples (`Load<uint16_t4>`, `Store<uint16_t>`), also at addresses that are a multiple of 2 and not of 4 |
| `wavesize4`, `8`, `16`, `32`, `64` | `cs_6_6` | `wave_ops` with `[WaveSize(n)]`: the shader asks for waves of n lanes. A device without waves of that size refuses the pipeline state; where it runs, the lane count has to be n |
| `reduce_wave64` | `cs_6_6` | the reduction with `[WaveSize(64)]`, `WaveActiveSum` and `WavePrefixSum` and nothing else: right only where the 64 threads of a group are the 64 lanes of one wave, in order |
| `wavesize_range_pref32`, `_pref64` | `cs_6_8` | `wave_ops` with `[WaveSize(4, 128, 32)]` and `[WaveSize(4, 128, 64)]`: the lane count the device picks when the shader allows 4 to 128 and prefers 32 or 64 |

How a device packs the threads of a dispatch into waves is its own business. So a thread of
`wave_ops` also writes its lane and the thread number of the first lane of its wave; the host
groups the threads by that and computes every other value from the values of the group. The test
passes with any packing and says which one it saw.

### Run it

On the console, a task file `LocalState\args\args_av1.txt` with one line, and nothing else:

```text
-sm6test
```

The player logs the `CAPS` lines, runs the test, logs the `SM6TEST` lines and closes: no stream,
no decoder, none of the decoder's pipeline states. `-sm6test` may also stand on the line of a
stream (`-i /streams/sample.ivf -t 6 -frate -1 -limit 60 -sm6test`); the test then runs once,
before the pipeline states of the decoder are created, and the tasks follow. For an answer about
the device prefer the line on its own: a device that is removed by a test shader decodes nothing
afterwards.

On a desktop:

```bat
rav1g-dec -sm6test
rav1g-dec -sm6test -hw
```

the first on WARP, the second on the first hardware adapter. The `rust` job of the workflow
runs the first and shows the `CAPS` and `SM6TEST` lines in its summary (`Shader Model 6 test on
WARP`; the log is `warp.log` in the artifact `rav1g-dec-sm6test-<run id>`). What WARP
does with a shader never fails the job: a refused pipeline state is a result, and values that
differ put a warning on the run. The job fails when the test itself breaks.

### How to read it

```text
SM6TEST start: 14 tests, shaders compiled with dxcompiler.dll: 1.9(5184-21d28f72)(1.9.2602.17) - 1.9.2602.17 (21d28f727); the device reports shader model 6.8
SM6TEST root signature, command list and buffers created
SM6TEST basic: PASS | cs_6_0 -O3, 3248 bytes, validation hash present; 256 threads; 0 mismatches; pipeline state 3 ms, dispatch and readback 14 ms
SM6TEST wave_ops: PASS | cs_6_0 -O3, 5376 bytes, validation hash present; lane count 4; 64 waves in 4 thread groups of 64: 64 of 4 threads; lanes are consecutive threads in order; no wave across thread groups; 0 mismatches; pipeline state 2 ms, dispatch and readback 6 ms
SM6TEST wavesize64: PSO FAILED hr=0x80070057 | cs_6_6 -O3 -D WAVE_SIZE=64, 5980 bytes, validation hash present; CreateComputePipelineState refused the shader after 0 ms
SM6TEST summary: 14 tests: 9 PASS, 0 FAIL, 5 PSO FAILED (wavesize8, wavesize16, wavesize32, wavesize64, reduce_wave64), 0 not built, 0 broken
```

(WARP, run 43179921793.)

One line per test, `SM6TEST <name>: <result> | <details>`:

- **`PASS`**: the pipeline state was created, the shader ran, and every value is the one the host
  computed.
- **`FAIL`**: it ran and values differ. The details count the mismatches by what was compared and
  give the first three (`thread 5 WavePrefixSum got 0x.. expected 0x..`).
- **`PSO FAILED hr=0x...`**: `CreateComputePipelineState` refused the shader. That is the answer
  "this device does not take this" (a shader model above the device's, a wave size it does not
  have), and the run goes on with the next test.
- **`NOT BUILT`**: the DXC of the build could not compile the shader (only the `cs_6_8` ones may
  be left out that way).
- **`BROKEN`**: the test could not do its work: a dispatch that did not finish within 60 s, a
  removed device. The remaining tests are not run.

The details of the wave tests say what the device did: the lane count (`WaveGetLaneCount`), how
many waves the 256 threads were in and of how many threads each, whether the lanes of a wave are
consecutive threads in order (what a shader needs that takes `WavePrefixSum` for a prefix sum by
thread), and whether a wave had threads of two thread groups. `native16_math` says whether a
`float16_t` is a 16-bit float on the device or a wider one (reported, not judged). Every line has
the profile and DXC arguments of the shader, the size of its bytecode and whether it carries the
validator's hash, and the time of the pipeline state creation.

What the lines answer:

| Question | Lines |
| --- | --- |
| Does the device take DXC shaders at all? | `basic`; `CAPS shader model` |
| Wave intrinsics, and how wide is a wave? | `wave_ops` (the lane count and the waves in its details); `CAPS options1` |
| Is the wave path a replacement for the group memory path? | `reduce_wave` against `reduce_groupshared`: both `PASS` means the same sums and prefix sums |
| Native 16-bit types? | `native16_math`, `native16_load`; `CAPS options4` |
| Can a shader choose the wave size, and which sizes are there? | `wavesize4` to `wavesize64`: `PASS` where the device has the size, `PSO FAILED` where not; `CAPS wave size` |
| Is a thread group of 64 one wave of 64? | `reduce_wave64`, and the waves in the details of `wavesize64` |
| A range of sizes (Shader Model 6.8)? | `wavesize_range_pref32`, `_pref64`: the lane count the device picked |

### Results

**WARP** (the runner of run 43179921793; Microsoft Basic Render Driver, user mode driver
10.0.26100.33648), for reference:

| | |
| --- | --- |
| `CAPS shader model` | 6.8 (answer to a request for 6.9) |
| `CAPS feature level` | 12_1 |
| `CAPS options1` | `WaveOps 1, WaveLaneCountMin 4, WaveLaneCountMax 4, TotalLaneCount 16, ExpandedComputeResourceStates 1, Int64ShaderOps 1` |
| `CAPS options4` | `Native16BitShaderOpsSupported 1` |
| `CAPS options` | double precision 1, min precision 0x3, typed UAV load of additional formats 1, resource binding tier 3, resource heap tier 2 |
| `CAPS options9`, `options11` | 64-bit atomics on typed, group shared and descriptor heap resources 1; wave MMA tier 0 |
| `CAPS typed UAV load/store` | `1/1` for all fifteen formats asked |

| Test | Result | |
| --- | --- | --- |
| `basic` | PASS | |
| `wave_ops` | PASS | lane count 4; the 256 threads were in 64 waves of 4 threads, consecutive threads in order, none across thread groups |
| `reduce_groupshared` | PASS | |
| `reduce_wave` | PASS | lane count 4: the wave path gives the sums and prefix sums of the group memory path |
| `native16_math` | PASS | `float16_t` is a 16-bit float |
| `native16_load` | PASS | also the loads and stores at addresses that are 2 mod 4 |
| `wavesize4` | PASS | lane count 4 |
| `wavesize8`, `16`, `32`, `64` | PSO FAILED `hr=0x80070057` | WARP has waves of 4 lanes and no others; the pipeline state is refused at once (0 ms) |
| `reduce_wave64` | PSO FAILED `hr=0x80070057` | `[WaveSize(64)]`, the same |
| `wavesize_range_pref32`, `_pref64` | PASS | lane count 4 for both: of the range 4 to 128 WARP has 4 only, whatever the shader prefers |

So on WARP DXIL up to `cs_6_8` runs, the wave intrinsics and the 16-bit types compute what the host
computes, and a shader gets waves of 4 lanes or no pipeline state. The same output in all three
attempts of the run.

**Console** (package 0.2.34.0): shader model 6.4, waves of 64 lanes, no native 16-bit operations, no
`[WaveSize]`. 3 PASS (`basic`, `reduce_groupshared`, `reduce_wave`), `wave_ops` FAIL only in
`WaveReadLaneAt(lane ^ 1)` (a per-thread lane index is undefined in Shader Model 6.0; the console reads one
lane for all), 10 PSO FAILED (`0x80070057`): both 16-bit tests and every `[WaveSize]` test. Details and
reading in [gpu-av1-decoder.md](gpu-av1-decoder.md#shader-model-6-feasibility-2026-11-12).

### How it is built

The script `testing/sm6test/compile.py` compiles the test shaders separately from the
decoder shader cache.

```bat
python testing\sm6test\compile.py --dxc "<Windows SDK>\bin\10.0.26100.0\x64\dxc.exe" --out sm6test-build
set RAV1G_SM6TEST_SHADER_DIR=%CD%\sm6test-build
cargo build --release
```

The script writes the bytecode of every shader as a C array (`sm6test_generated/shaders.h`), DXC's
listings (`asm/`) and a report, and fails when a shader does not compile or its bytecode has no
validation hash. `RAV1G_SM6TEST_SHADER_DIR=<directory>` puts the arrays into `rav1g-dec`,
`/p:Rav1gSm6TestShaders=<directory>` into the player (`uwp_common`); a build without it has no test
shaders, logs `CAPS sm6test: the test shaders are not built in`, and `-sm6test` says the same. The
workflow compiles them in both Windows jobs (`.github/actions/sm6test-shaders`), checks that their
bytecode is in the packages and in `rav1g-dec.exe` (`compile.py --verify`), and puts the listings and
the report into the
player artifact as `sm6test-shaders/`.

The comparisons have a self-test on Linux (`sh testing/sm6test/run.sh`, part of the `intra-check`
job): the shaders, emulated from their HLSL with waves of 1 to 64 threads, lanes in thread order
and reversed, must pass, and every output with one word changed must fail.

## Shader build artifacts

The default package carries DXIL listings in `shader-survey/asm/` and the compiler report
in `shader-survey/build.json`. The shader-pick package carries the default listings in
`dxc-shaders/asm/`, the `-Od` listings in `dxc-shaders/asm/od/`, and its report in
`dxc-shaders/build.json`. CI verifies the embedded bytecode against the generated headers.

The FXC listing survey, inter instruction counts and DXBC scan are available on
`fxc-sm5`. [History of the DXBC scan](gpu-av1-decoder.md#a-paired-read-before-an-overlapping-in-place-write-2026-11-12)

### Shader cache of the workflow

The action in `.github/actions/shaders` runs `testing/shader_cache/shaders.py` for the
`.hlsl` files of `libav1/dx/shaders`. DXC builds the default and uavsync variants and both shader-pick sets.

- Each cache key covers the compiler and its libraries, the compiler options, and the
  shader source and transitive includes.
- A cache entry holds the bytecode as DXC wrote it (`<name>.dxil`), the listing, and the compiler
  messages.
  The action stores the set of entries under a key specific to the variant.
- `RAV1G_SHADER_DIR` points to the build root with `dx/shaders/dxil` and `shader_set.txt`.
  `crates/rav1g-sys/build.rs` embeds the `.dxil` files as they are (`include_bytes!`).
  The latter records the DXC version and profile. The Linux cross-build in CI uses the
  same generated DXIL as the Windows builds.

Build the default shaders and decoder on Windows:

```bat
uv run python testing\shader_cache\shaders.py build --dxc "<path>\dxc.exe" --cache shader-cache ^
  --root shader-build\normal --listings shader-build\normal\asm --report shader-build\normal\report.json
set RAV1G_SHADER_DIR=%CD%\shader-build\normal
cargo build --release --locked
```
