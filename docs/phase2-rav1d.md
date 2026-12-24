# Phase 2: rav1d's parser in place of the C parser: design

Status: design, written 2026-11-12, with measurements on a development machine; steps 1 to 4 of the
[plan](#plan) are in the tree ([Progress](#progress)): the decoder runs on either parser, chosen when it is
created, since the console timed them rav1d's is the default
([Console after step 3](#console-after-step-3-rav1d-is-the-default)), and a decoder can have more than one
frame in parse ([Step 4](#step-4-frames-in-parallel)). Phase 1 ([rust-port.md](rust-port.md)) moved the host to Rust and kept the libaom-derived C parser;
phase 2 replaces that parser with the one of rav1d (<https://github.com/memorysafety/rav1d>, the Rust port
of dav1d, BSD-2-Clause).

## Summary

- **The cut is rav1d's first pass.** With frame threads rav1d (like dav1d) decodes every tile row twice:
  a parse pass that stores blocks, coefficients and palette data, and a reconstruction pass. The parse pass
  needs nothing back from reconstruction: no pixel is read. rav1g keeps the parse pass with everything it
  depends on (OBU and header parsing, CDFs and their adaptation, motion vector prediction, segmentation
  maps, palette and coefficient reading, reference bookkeeping, the task scheduler) and drops the rest.
- **The hand-off keeps today's GPU formats.** The parse pass calls a sink in the host for every block,
  as the C parser calls `av1_mi_push_block` today. The sink writes the mode info record, the grid and the
  block lists the shaders read now; the coefficient reader writes dequantised coefficients in scan order
  straight into the mapped coefficient buffer. No shader changes, and the C parser is a byte-exact oracle
  for the new code. rav1d has to be vendored and patched for this: its public API returns pictures only.
- **Measured: rav1d's parse pass takes 0.42 to 0.44 of the time of the current parser on heavy 4K 10-bit
  at 40 Mbps** (22.0 against 51.8 ms of CPU time per frame, and 19.3 against 44.1, on the same machine),
  0.64 to 0.70 on lighter 4K streams. Scaled to the console, where the current parser takes 44 and 34 ms
  on these two clips: about 19 and 15 ms per frame on one core.
- **So one parse thread is enough for 4K30 on the CPU side**, 95th percentile included (about 27 ms).
  The faster parser is the gain, not frame parallelism: a frame's parse needs the final CDFs of an earlier
  frame, and on the 1-tile 4K clips that chain limits two frame threads to 1.4 to 1.8 times one, three to
  at most 2.2.
- **After phase 2 the GPU is not the limit either.** Measured on the console with `-gputime` (2026-11-12,
  packages 0.2.116.2/.3 and 0.2.117.0, two runs each): the GPU is busy 18.5 ms per frame on the heaviest
  clip (`j4k40`, p50 15.1 ms) and 12.1 ms on the SVT low-delay 40 Mbps clip, while the decode thread takes
  50.3 and 43.5 ms, 42.6 and 34.7 of them in the parser. The figures of about 50 and 31 ms GPU time used
  earlier came from `-gputimedetail`, whose per-stage timestamps and barriers inflate GPU time (same clip,
  same shaders: 49.3 ms with `-gputimedetail`, 18.5 ms without). With the parser at about 20 ms, both
  clips are projected under 33.3 ms.
- **Memory:** with one frame parsed at a time the D3D12 buffers stay as they are. A second frame in parse
  costs one more slot (about 110 MiB at 4K 10-bit) until the shares of a slot are replaced by a shared
  pool; the measured frames fill 1 to 11 % of a share on average, the largest one 44 %.
- **Efficiency:** about 0.6 of a core for 4K30 at 40 Mbps, where the current parser would need 1.3 cores
  of work that cannot be split on a 1-tile stream.

## Goal and scope

The goals of the project, in order: heavy 4K at 30 fps in real time (at most 33.3 ms per frame), then
faster, then efficiency (CPU, GPU and memory left to the application). The target is the console: a UWP
application, D3D12, eight Zen 2 cores of which the application gets some, 1 GiB of application memory
(more for an application that declares `hevcPlayback`:
[test-player.md](test-player.md#the-two-memory-pools-memory-pools-hevcplayback)).

Today the CPU limits heavy 4K: the parser takes 34 to 45 ms per frame on one core on 1-tile streams, and
setup and recording share its thread ([gpu-av1-decoder.md](gpu-av1-decoder.md), "Next CPU target").

Phase 2 changes the parser and the boundary between parser and host. It does not change the shaders, the
stages of the GPU pipeline or the interfaces of the library (`rav1g::Decoder`, `rav1g.h`). Output stays
byte-identical.

## What was measured

Machine: Intel Core i7-10610U (4 cores, 8 threads, AVX2, 15 W), Linux 7.2, 16 GB. It is a laptop: short
runs get a higher clock than long ones, so each table says which it is. rav1d: commit
`2e7216c20ac2a75de204d6c8d7268b75a45959b4` (version 1.1.1, 2026-10-27), `cargo +stable build --release`
(rustc 1.99.1, its release profile: fat LTO, one codegen unit, panic abort), assembly on (nasm 3.02).
Film grain off in every run, output discarded.

Clips, 300 frames each (local, not in the repository):

| Name | What |
| --- | --- |
| `j4k40` | 4K 10-bit, 40 Mbps, 1 tile, every frame shown; the heaviest console clip |
| `t40x1ld` | 4K 10-bit, SVT-AV1 low delay, 40 Mbps, 1 tile |
| `t12x1` | 4K 10-bit, SVT-AV1 random access, 12.6 Mbps, 1 tile, hidden frames |
| `fg4k_300` | 4K 10-bit, libaom, film grain, 8 tile columns, hidden frames |
| `a1_8b4k_300` | 4K 8-bit, 1 tile, hidden frames |

### rav1d as it is: whole decode

Short runs (5 to 13 s). Threads 2 and 4 give two frame contexts, 8 gives three (rav1d's default).

| Clip | 1 thread | 2 | 4 | 8 | CPU seconds, 1 → 8 threads |
| --- | ---: | ---: | ---: | ---: | --- |
| `j4k40` | 23.9 fps | 38.6 | 52.7 | 59.6 | 12.3 → 25.8 |
| `t40x1ld` | 32.1 | 51.5 | 62.7 | 69.0 | 9.3 → 16.8 |
| `fg4k_300` | 27.2 | 44.3 | 61.0 | 64.5 | 10.9 → 29.3 |
| `a1_8b4k_300` | 63.8 | 99.6 | 107.8 | 99.6 | 4.6 → 9.8 |

This is software decoding and only here for scale: the machine has four cores, and the largest resident
size grows from 212 MB (one thread) to 483 MB (eight) on `j4k40`.

### The parse pass alone

A throwaway patch (see [The experiment patch](#the-experiment-patch)) times the `TileEntropy` tasks and,
with a switch, makes the reconstruction pass and the filters return at once, so that only the parse pass
and the scheduler run. Frame contexts equal to worker threads; short runs.

| Clip | Parse, CPU ms per frame | 2 threads | 3 | 4 | 6 | 8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `j4k40` | 18.3 | 91.9 fps | 100.4 | 126.8 | 120.1 | 119.9 |
| `t40x1ld` | 15.4 | 92.5 | 98.5 | 113.7 | 117.1 | 117.0 |
| `t12x1` | 6.8 | 187.0 | 213.6 | 214.7 | 249.3 | 240.5 |
| `fg4k_300` | 11.8 | 141.2 | 181.7 | 191.9 | 218.4 | 225.0 |
| `a1_8b4k_300` | 6.5 | 182.3 | 204.4 | 209.6 | 210.1 | 211.3 |

- The parse pass is 44 % of rav1d's single-threaded decode of `j4k40` (18.3 of 41.8 ms per frame).
- Two threads parse two frames at once where the stream allows it: 1.7 times the serial rate on `j4k40`
  (one frame per 18.3 ms would be 54.6 fps), 1.4 times on `t40x1ld`.
- More than four threads are hyper-threads here: the CPU time per frame rises (to 25 to 27 ms on `j4k40`)
  and the rate does not. The console's cores are real ones; the next section says what the streams allow.

### What the streams allow: the CDF chain

A frame starts from the CDFs an earlier frame ended with (`primary_ref_frame`; all clips update the CDFs
at the end of the frame, none sets `disable_cdf_update`). The patch logs for each frame how many frames
back, in decode order, that earlier frame lies:

| Clip | 1 back | 2 | 3 | 4 | further | none (default CDFs) | temporal motion vectors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `j4k40` | 25 % | 0 | 25 % | 49 % | 0 | 1 frame | off |
| `t40x1ld` | 50 % | 25 % | 0 | 25 % | 0 | 1 frame | off |
| `t12x1` | 26 % | 25 % | 12 % | 6 % | 31 % | 1 frame | on 9 % of the frames |
| `a1_8b4k_300` | 16 % | 2 % | 24 % | 18 % | 39 % | 1 % | off |
| `fg4k_300` | 63 % | 7 % | 14 % | 0 | 10 % | 6 % | on every inter frame |

A frame whose source is the frame right before it cannot overlap with it at all on a 1-tile stream. A
schedule computed from these dependencies alone (a frame starts when its CDF source has finished, frames
start in decode order, cost of a frame proportional to its bytes) gives, in multiples of one thread:

| Clip | 2 threads | 3 | 4 | 6 |
| --- | ---: | ---: | ---: | ---: |
| `j4k40` | 1.76 | 2.16 | 3.10 | 3.10 |
| `t40x1ld` | 1.53 | 1.53 | 1.53 | 1.53 |
| `t12x1` | 1.78 | 2.12 | 2.79 | 3.09 |
| `a1_8b4k_300` | 1.44 | 1.69 | 1.69 | 1.75 |

The measured 1.7 and 1.4 with two threads agree with it. rav1d also makes the parse of a frame wait, tile
row by tile row, for the parse of all seven references, which is only needed for temporal motion vectors
and for the segmentation map of the primary reference. Waiting only where needed changed nothing
(`j4k40` 92.5 against 92.5 fps with two threads, 126.8 against 129.6 with four): the CDF chain is the limit.

### Against the current parser, same machine

The current parser was timed with `rav1g-dec -hw -gputime -t 1` under wine (vkd3d on lavapipe, two
lavapipe threads): `entropy_sum`, the time of the tile decode with the block lists, of the clang-cl build
with link time optimisation of the C; the MSVC build of CI gave the same on `j4k40` (51.9 ms). The run
takes minutes, so the clock was the sustained one (2.7 to 3.1 GHz sampled). rav1d's parse pass was
therefore timed again in the same state: the 300 frames in a loop for a minute or more, two frame threads
and a busy thread next to them (2.6 to 2.8 GHz sampled, so slightly to rav1d's disadvantage). Milliseconds
per frame, without the first ten frames:

| Clip | Current parser, mean (p50, p95) | rav1d parse pass, mean (p50, p95) | Ratio of the means |
| --- | ---: | ---: | ---: |
| `j4k40` | 51.8 (50.6, 81.5) | 22.0 (20.8, 31) | 0.42 |
| `t40x1ld` | 44.1 (37.7, 83.8) | 19.3 (18.2, 34) | 0.44 |
| `fg4k_300` | 21.4 (10.7, 84.7) | 13.7 (11.6, 38) | 0.64 |
| `a1_8b4k_300` | 10.0 (3.9, 68.0) | 7.0 (3.2, 38) | 0.70 |

- rav1d's parse pass is 2.3 to 2.4 times as fast where coefficients dominate, 1.4 to 1.6 times on the
  lighter streams, and its large frames are much cheaper (p95 31 against 81.5 ms).
- What each side contains is not quite the same. The current parser's time includes its block lists, the
  mode info grid and the dequantised coefficients in the GPU's layout. rav1d's includes things rav1g will
  not need (loop filter masks, the lowest reference row of every inter block, a dense coefficient buffer of
  12.7 MB per frame on `j4k40`) and lacks the sink of this design (about 1 ms on a heavy frame, see
  [CPU cost](#cpu-cost-of-the-hand-off)).

### Data per frame

Counted by the patch in the parse pass; maxima from single-threaded runs.

| Clip | Blocks, mean (max) | Coded transform blocks, mean | Coefficients up to the last one, rounded up to 4, mean (max) | The same as rav1d stores them (whole transform blocks), mean |
| --- | ---: | ---: | ---: | ---: |
| `j4k40` | 12,958 (27,584) | 14,311 | 466,398 (660,380) | 3,195,156 |
| `t40x1ld` | 3,438 (15,582) | 5,441 | 692,409 (1,276,664) | 3,703,797 |
| `t12x1` | 2,888 (18,648) | 3,338 | 236,595 (1,018,608) | 2,374,784 |
| `fg4k_300` | 3,817 (12,095) | 3,428 | 125,703 (2,755,292) | 999,354 |
| `a1_8b4k_300` | 3,754 (27,678) | 2,605 | 78,820 (2,247,532) | 315,562 |

Two things follow. The layout of today's coefficient buffer (scan order up to the last coefficient) is 4
to 10 times smaller than rav1d's own, so the hand-off writes that and not rav1d's. And a 4K frame fills
little of what a slot reserves for it: at most 27,678 mode info records (6.2 MB, a low-memory share is
27.9 MiB) and 2.76 million coefficients (11 MB, 44 % of a share of 23.9 MiB); the means are 0.6 to 2.9 MB
and 0.3 to 2.8 MB, 1 to 11 % of the shares.

## Where rav1d is cut

### The two passes, in the source

- `src/thread_task.rs`, `rav1d_worker_task`: with more than one frame context every tile row is two tasks.
  `TileEntropy` runs `rav1d_decode_tile_sbrow` with `tc.frame_thread.pass = 1`, `TileReconstruction` with
  `2`; with one frame context there is one task and `pass = 0` does both at once. The filters are tasks
  of their own behind them (`DeblockCols`, `DeblockRows`, `Cdef`, `SuperResolution`, `LoopRestoration`),
  film grain is `FgPrep` and `FgApply`.
- `src/decode.rs`, `decode_b`: the first pass (`FrameThreadPassState::First`) reads the block from the
  bitstream into `f.frame_thread.b[t.b.y * f.b4_stride + t.b.x]` and, where pass 0 calls `recon_b_intra`
  or `recon_b_inter`, calls `read_coef_blocks` instead. The second pass takes the stored block, calls
  `recon_b_*`, repeats a few context updates and returns.
- `src/recon.rs`, `rav1d_read_coef_blocks` and `read_coef_tree`: every transform block goes through
  `decode_coefs`, which writes into `f.frame_thread.cf` (`CfSelect::Frame`), and its last coefficient and
  transform type go to `f.frame_thread.cbi`. Palette colours go to `f.frame_thread.pal`, the index map,
  packed, to `f.frame_thread.pal_idx`.
- The first pass also produces, per tile row: the loop filter masks and levels (`rav1d_create_lf_mask_*`,
  `f.lf.mask`, `f.lf.level`), the CDEF index of each 64x64 (`f.lf.mask[..].cdef_idx`), the loop
  restoration units (`read_restoration_info`, `f.lf.lr_mask`), the segmentation map (`f.cur_segmap`), the
  motion vectors for later frames (`save_tmvs` into the picture's `mvs`), the lowest reference row each
  block reads (`f.lowest_pixel_mem`, for the waits of the second pass), and at the end of the tile named by
  `context_update_tile_id` the CDFs for later frames (`rav1d_cdf_thread_update` into `f.out_cdf`).

### What the parse pass waits for

- `InitCdf` waits for `fc.in_cdf().progress()`: the frame whose CDFs this one starts from must have
  finished the parse of its context tile.
- `check_tile`, for a `TileEntropy` task: each of the seven references must have parsed the same
  superblock row (its entropy progress, `progress[0]`). That serves temporal motion vectors (`load_tmvs` reads the references'
  `mvs`) and the previous segmentation map.
- Only `TileReconstruction` waits for pixels (`progress[1]`, up to the lowest row read).

### What the parser needs back from reconstruction

Nothing. No symbol's meaning depends on a reconstructed sample, and the first pass reads none. From
earlier frames it reads: the CDFs (`state.cdf[..]`), the segmentation map and the motion vectors of
reference pictures (`state.refs[..].segmap`, `.refmvs`), and header state that the references carry (sizes,
order hints, global motion, loop filter deltas, film grain parameters). All of it is made by parsing.

From the host it needs two things:

- **A picture for every frame.** `rav1d_submit_frame` refuses a frame whose reference has no picture data
  (`state.refs[..].p.p.data.is_none()`). The host supplies the picture allocator; a picture is a handle of
  the host with no pixels behind it. rav1d's reference counting then tells the host when no later frame
  can name the picture any more (the release callback).
- **Room.** The sink may block the thread that submits a frame until a slot is free; that is the back
  pressure the decode thread has today in `av1_setup_frame`.

### Kept and dropped

Kept (about 33,000 of rav1d's 55,000 lines of Rust, 1,700 lines of assembly): `obu.rs`, `decode.rs`, the coefficient reader of
`recon.rs` (the first 1,760 lines), `msac.rs`, `cdf.rs`, `env.rs`, `refmvs.rs`, `warpmv.rs`, `pal.rs`,
`intra_edge.rs`, the tables, `picture.rs`, `thread_task.rs`, `lib.rs`, `internal.rs`; `msac.asm`,
`refmvs.asm`. (`cpuid.asm` was on this list; rav1d does not use it, the CPU features come from the
`raw-cpuid` crate. `pal.rs` went with the pixel code: its one function packs the palette indexes for the
second pass. [Progress](#progress) has what the copy is.)

Dropped: the second pass (`recon_b_intra`, `recon_b_inter` and below), `ipred`, `mc`, `itx`,
`loopfilter`, `cdef`, `looprestoration`, `filmgrain` and their `*_apply` files, 44 of the 47 x86 assembly
files, the pixel buffers (`ipred_edge`, the CDEF and loop restoration line buffers, the pictures), and
`f.frame_thread.b`, `cbi`, `cf`, `pal`, `pal_idx`, which the sink replaces. The loop filter masks and
the lowest-row bookkeeping can stay in the first step and go later; the GPU builds its edge lists from
the mode info.

### How it is run

A mode of the patched rav1d ("parse only"): every frame goes through the task scheduler with pass 1 and
nothing else, whatever the number of frame contexts. `Init`, `InitCdf`, one `TileEntropy` chain per tile,
then the frame is done. Frame contexts are the frames that may be in parse at once; worker threads serve
tiles and frames alike.

rav1d must be vendored: its Rust API (`src/rust_api.rs`: `Decoder`, `Settings`, `Picture`) and its C API
hand out pictures and nothing of the parse, and everything named above is `pub(crate)`. Proposed:
`third_party/rav1d` at the pinned commit with rav1g's changes as a short list of patches on top, so that a
newer rav1d is a rebase.

## The hand-off

### The sink

The parse pass calls the host at fixed points. In Rust terms (names are placeholders):

| Call | Where in rav1d, which thread | What the host does |
| --- | --- | --- |
| `sequence` | a new sequence header, submitting thread | fits or reconfigures the decoder (`av1_sequence_fits_decoder` today) |
| `frame_begin` | `rav1d_submit_frame`, submitting thread, decode order | takes a slot (may wait), sets up the frame's constants and tile data; holds the frame's references |
| `block` | end of the first pass of `decode_b`, worker thread | writes the mode info record and the grid, then counts the block into the lists (`av1_mi_push_block`) |
| `transform block` | `read_coef_blocks`, `read_coef_tree`, worker thread | the 16-byte record of the block; the coefficients are already in the mapped buffer |
| `palette` | after `read_pal_indices`, worker thread | writes the block's pixels into the palette buffer (`av1_intra_palette`) |
| `superblock` | `rav1d_decode_tile_sbrow`, worker thread | CDEF index of each 64x64, loop restoration units |
| `frame_end` | the last tile's last row, worker thread | queues the frame for recording and submission in decode order |
| `show_existing` | the `show_existing_frame` branch of `obu.rs`, submitting thread | queues an output copy of the picture (`av1_decode_sef`) |
| picture alloc, release | rav1d's picture allocator | hands out and takes back picture handles |

It is a trait the host implements and the parser is generic over, or a table of functions; one call per
block is not what costs (a block of `j4k40` is 1.7 microseconds of parsing on average).

### Blocks

The shaders read the mode info pool as 224-byte records (`libav1/dx/shaders/mode_info.h`, the layout of
`MB_MODE_INFO` in `libav1/av1/common/blockd.h`), found through a grid with one 8-byte pointer per 4x4
unit. Three shaders read records (`gen_pred_blocks.hlsl`, `gen_lf_blocks_vert.hlsl`,
`gen_lf_blocks_hor.hlsl`); the host reads them in `av1_mi_push_block` (`crates/rav1g/src/host/blocks.rs`),
in the CDEF and loop restoration lists and for palette blocks. rav1d's block is `Av1Block`
(`src/levels.rs`): `bl`, `bs`, `bp`, `seg_id`, `skip_mode`, `skip`, `uvtx` and either `Av1BlockIntra` or
`Av1BlockInter`.

| Record field | Read by | From rav1d | Kind |
| --- | --- | --- | --- |
| `sb_type` | shaders, host | `bs` (`BlockSize`, largest first) | table of 22 |
| `partition` | host (top-right and bottom-left availability) | `bp` (`BlockPartition`, same order) | copy |
| `mi_row`, `mi_col` | shaders, host | `t.b.y`, `t.b.x` | copy |
| `ref_frame[2]` | shaders, host | `ref[2]` plus one; intra 0 and none; inter-intra: second is 0 | cheap |
| `mode` | shaders, host | `y_mode` (intra: same numbers), `inter_mode` plus 13, or plus 17 for compound | cheap |
| `uv_mode` | `gen_pred_blocks` | `uv_mode` (CFL is 13 in both) | copy |
| `angle_delta[2]` | `gen_pred_blocks` | `y_angle`, `uv_angle` | copy |
| `filter_intra_mode_info` | `gen_pred_blocks` | `y_mode == FILTER_PRED`, the filter in `y_angle` | cheap |
| `cfl_alpha_idx`, `cfl_alpha_signs` | `gen_pred_blocks` | `cfl_alpha[2]`, the two signed values | cheap (index and joint sign back from the values) |
| `palette_size[2]` | `gen_pred_blocks` | `pal_sz[2]` | copy |
| palette colours (48 bytes) | host only, for the pixels | rav1d's palette of the block | not in the record; see `palette` above |
| `tx_size` | shaders, host | intra `tx`, inter `max_ytx`; 4x4 when lossless | copy |
| `inter_tx_size[16]` | loop filter lists (inter blocks with coefficients) | `max_ytx`, `tx_split0`, `tx_split1` | cheap: the split tree written out, at most 16 entries |
| `skip` | loop filter lists, CDEF list | `skip` | copy |
| `segment_id` | loop filter lists, host | `seg_id` | copy |
| `mv[2]` | `gen_pred_blocks` | `nd.one_d.mv[2]` (`y`, `x` in eighths, the layout of `MV`) | copy |
| `interp_filters` | `gen_pred_blocks` | `filter2d` | table of 10 |
| `motion_mode` | shaders, host | `motion_mode` (same order) | copy |
| `wm_params` (matrix, shears, invalid) | `gen_pred_blocks`, host | `t.warpmv` of the task at the time of the block | copy of the values the specification defines |
| `interinter_comp` (type, mask type, wedge index, sign) | `gen_pred_blocks`, host | `comp_type`, `mask_sign`, `wedge_idx` | table of 4 |
| `interintra_mode`, `use_wedge_interintra`, `interintra_wedge_index` | `gen_pred_blocks`, host | `interintra_mode`, `interintra_type`, `wedge_idx` | cheap |
| `use_intrabc` | shaders, host | an inter block in a frame with `allow_intrabc` | cheap |
| `delta_lf_from_base`, `delta_lf[4]` | loop filter lists | `ts.last_delta_lf` | copy |
| `index_base` | `gen_pred_blocks` | the host's own | as today |
| `cdef_strength` | host, CDEF list | `f.lf.mask[..].cdef_idx`, per 64x64 | straight into `cdef_indexes`, no record field |
| `current_qindex`, `num_proj_ref`, `comp_group_idx`, `compound_idx`, `skip_mode`, `seg_id_predicted`, `ref_mv_idx`, `interintra_wedge_sign` | no shader | not needed (the sign is 0) | dropped or constant |

No field needs a shader change. What `av1_mi_push_block` takes from the C parser besides the record
(`up_available`, `left_available`, `mi_stride`, `cur_frame_force_integer_mv`, `lossless[]`, the tile's
data) the sink has from the tile and the frame header. Its two calls into libaom, `has_top_right` and
`has_bottom_left` of `reconintra.c`, are ported with their tables (pure functions of block size,
partition and position); neighbours are read from the host's own grid, as now.

### Coefficients

| GPU input | Written today by | In rav1d | Kind |
| --- | --- | --- | --- |
| `idct_coefs`: 32-bit dequantised coefficients in scan order, the count rounded up to four, zero elsewhere (the transform shader clears what it reads) | `av1_read_coeffs_txb` (`libav1/av1/decoder/decodetxb.c`) | `decode_coefs` writes each coefficient at its position in the transform block, 16-bit for 8-bit video, 32-bit above | a change in `decode_coefs`: the second loop, which visits the non-zero coefficients in rising scan order to read sign and remainder and to dequantise, stores at `base + inverse_scan[position]` in the mapped buffer; the token loop keeps the task's own block as scratch |
| `idct_blocks_unordered`: 16 bytes per coded transform block (count, type bits, plane, scan class; coefficient offset; position; sort key) | the same function | last coefficient and `TxfmType` from `decode_coefs`, size and position from the loops of `read_coef_blocks` | cheap; `TxfmSize` and `TxfmType` have the numbers of `TX_SIZE` and `TX_TYPE` |
| the tile's counts per transform size | the same function | the sink, per tile | as today |

- Dequantisation is the same arithmetic in both (`level * dqv`, masked to 24 bits, shifted; the quantiser
  matrix as `(dqv * qm + 16) >> 5`). rav1d also clamps to the range of the bit depth; the transform
  shader clamps its input to that range (`row_clamp`), so the samples are the same.
- The writes stay as sequential as today's: rising scan order within a block, blocks in decode order.
- Writing rav1d's own layout instead would move 4 to 10 times the bytes ([Data per frame](#data-per-frame))
  and need the 19 transform shaders to read another layout. Not proposed.

### Frame level

The host reads about 60 fields of the frame and sequence headers through `AV1_COMMON` (frame and tile
sizes, loop filter levels and deltas, segmentation features, CDEF and loop restoration parameters, the
superres denominator, global motion, reference order and scale factors, film grain; mostly in
`frame.rs`, `loopfilter.rs`, `postfilter.rs`, `prediction.rs`, `film_grain.rs`). `Rav1dFrameHeader` and
`Rav1dSequenceHeader` hold the same syntax elements; a small module of the host turns them into what the
stage modules take, so those do not see which parser ran. Loop restoration units come from
`f.lf.lr_mask` instead of `cm->rst_info`. The quantiser tables are no longer the host's business.

Which frame of a temporal unit is output (`av1_frame_is_output` of `obu.c`, a look ahead over OBU headers)
moves to Rust with the rest of what `av1_dx_iface.c` does around the parser.

### CPU cost of the hand-off

- The record and the grid: a microbenchmark of a translation of this shape (the fields above into a
  224-byte record, the pointer written to every 4x4 unit of the block) takes 52 to 96 ns per block on the
  development machine: 0.33 ms per frame at 3,438 blocks, 0.85 ms at 12,958 (the mean of `j4k40`),
  1.45 ms at 27,678 (the largest frame seen). Most of it is the grid, 4.2 MB per 4K frame, which the C
  parser fills as well.
- The block lists are the code of today: 131 to 143 microseconds per frame for the 3,754 blocks of the
  light 4K stream on a CI runner, so about 0.5 ms for the 13,000 of `j4k40`.
- Transform block records: 22,000 per frame on `j4k40`, a few nanoseconds each.

Together about 1 to 1.5 ms on a heavy 4K frame, 0.5 ms on a light one, on the parse thread. Against
that, the first pass no longer fills `f.frame_thread.b`, `cbi` and `cf`.

## Frame parallelism and the host

### What the host has to change

Today one frame is being built at a time: `Av1Core::curr_frame_data`, the timers of "the" frame, the
functions the tile threads call without saying which frame. With rav1d the parse of a frame is a set of
tasks on worker threads, and with more than one frame context several frames are in parse.

1. **A frame is a value, not the current one.** `frame_begin` returns the frame's slot and every call of
   the sink carries it. The timers and the inter breakdown belong to the slot.
2. **Recording and submission leave the parse thread.** `frame_end` queues the frame; frames are recorded
   and submitted in decode order (the GPU needs the references complete, and its queue is serial). A
   frame that finishes its parse before an earlier one waits in the queue. Show-existing copies go
   through the same queue, so the output order is the order of the bitstream, as now.
3. **Frame buffers are bound at submission.** A picture handle gets its frame buffer when the frame is
   recorded, not when its parse starts: a frame in parse holds parse data only.
4. **References are counted by the host as well.** rav1d drops a picture when a later frame's parse
   overwrites its slot, which can be before the GPU work that reads it is even recorded. `frame_begin`
   takes a reference on the frame's seven references and on its own picture; the completion thread
   returns them behind the frame's fence. A frame buffer goes back to the pool when both rav1d and the
   host have let go, which is today's rule with the roles renamed.
5. **Errors.** A frame that fails returns its slot and is not submitted; rav1d marks the picture, and
   frames that depend on it fail or are decoded as rav1d decides. No `longjmp` remains (`host_entry.c`
   goes).
6. **Flush** (seek, end of stream): `rav1d_flush`, then the host's drain.

### Slots and memory

A slot holds what one frame's parse writes and its command list reads. At 4K 10-bit with the low-memory
parts: mode info share 27.9 MiB, coefficient share 23.9, transform block records 12.0, the block maps
7.2, block indexes 6.0, wavefront grid 4.2, grid 4.0, CDEF, loop restoration and constants 3.3: 88.5
MiB. With the frame buffer every slot above two adds (24.2 MiB) that is the 110 MiB a third slot costs on
the console (663.4 to 773.5 MiB of application memory, limit 1024).

- **One frame in parse (F = 1):** slots as today, two or three. Nothing changes in the D3D12 buffers. The
  C parser's host memory goes; rav1d's parse state comes, an estimated 5 MiB per frame context at 4K plus
  about 1 MiB per reference picture (motion vectors and segmentation map) once the buffers of
  [Kept and dropped](#kept-and-dropped) are gone. rav1d unpatched takes 76 MB per frame context (largest
  resident size 160 MB with two, 618 MB with eight, in the parse-only runs).
- **F frames in parse:** F slots for them and at least one for the frame on the GPU; two keep CPU and GPU
  from waiting for each other (step 2 of [gpu-av1-decoder.md](gpu-av1-decoder.md)). F = 2 means four
  slots: about 884 MiB of application memory at 4K 10-bit. That is too much next to an application.
- **A pool instead of shares** removes the problem: mode info, coefficients and transform block records
  of all frames in flight come from one pool each, in pieces as the parse proceeds. A frame takes what it
  uses (4 to 6 MB on average on the 40 Mbps clips, 17 MB for the largest frame seen) instead of 64 MiB
reserved. A parse that finds the pool
  empty waits for the GPU to finish an older frame; one frame of the worst case must fit, as two shares
  must today. The shaders already address these buffers by offset; the dispatches that run over a tile's
  records become dispatches per piece. This is a step of its own, after frame parallelism works with
  slots.

What became of it: [Step 5: the pools](#step-5-the-pools). Two frames in parse on three slots are
646.5 MiB of device buffers at 4K 10-bit.

### How many threads

Projection to the console. The current parser takes 44 ms per frame there on `j4k40` and 34 ms on
`t40x1ld` (31.7 to 36.3 over runs), 0.85 and 0.77 of what it takes on the development machine in the
sustained state. With the measured ratios:

| Clip | Current parser, console | rav1d parse pass, projected | With the sink | p95, projected |
| --- | ---: | ---: | ---: | ---: |
| `j4k40` | 44 ms | 18.5 ms | about 19.5 ms | about 27 ms |
| `t40x1ld` | 34 ms | 15 ms | about 16 ms | about 27 ms |

The projection assumes that the ratio carries over from a Comet Lake core to a Zen 2 core (both run the
AVX2 and SSE2 paths of `msac.asm`); take it as 15 to 23 ms for `j4k40` until the console has measured it.

- **One worker thread reaches 4K30 on the CPU side**: 19.5 ms per frame is 51 frames per second of
  parsing, and the 95th percentile stays under 33.3 ms. Recording (about 1.6 ms) and submission are no
  longer on that thread.
- **A second worker and a second frame context** raise the rate by 1.5 to 1.8 on these streams and cover
  runs of large frames. They are the reserve for goal 2, and they cost a slot until the pool exists.
- **More than three frame contexts gain nothing** on four of the five clips; `t40x1ld` gains nothing
  beyond two.
- Tiles are served by the same workers: `fg4k_300` (8 tile columns) parses in 13.7 ms of CPU time per
  frame, spread over as many workers as there are.

Sizing to the target (goal 3): the settings of the decoder get the number of worker threads and of
frames in parse, with defaults by frame size: one and one up to 1440p, two workers at 4K, two frames in
parse at 4K when the memory guard allows the slot (always, once the pool exists). Idle workers are
parked by rav1d's scheduler and cost nothing. The work itself does not grow with threads: at 4K30 and
40 Mbps the parse is about 0.6 of a core (19.5 ms of 33.3), at 12.6 Mbps about a quarter. The current
parser would need 1.3 cores of work at 30 fps on `j4k40`, on one thread.

### What 4K30 then depends on

Measured on the console with `-gputime` (2026-11-12, the C++ reference package 0.2.117.0 and the two Rust
packages, two runs each, ms per frame, mean):

| Clip | Decode thread | of it, parser | Other decode-thread work | GPU busy |
| --- | ---: | ---: | ---: | ---: |
| `j4k40` | 50.3 | 42.6 | 7.7 | 18.5 |
| `t40x1ld` | 43.5 | 34.7 | 8.8 | 12.1 |

The GPU is busy well under 33.3 ms on both, so after phase 2 the decode thread decides: a parse of about
20 ms (projected above) plus the other 8 to 9 ms of the decode thread (setup, memsets, recording) is about
28 to 29 ms, under 33.3 ms with little margin, so the setup and memsets are the next CPU target after the
parser. Earlier figures of about 50 ms (`j4k40`) and 31 ms (`t40x1ld`) GPU time came from
`-gputimedetail`, which adds a timestamp and barrier per stage and inflates GPU time (same clip and
shaders: 49.3 ms with it, 18.5 ms without); they are not the GPU's cost in normal decoding.

## Console and UWP

- **Toolchain.** rav1d builds on stable (1.99.1 here) for `x86_64-unknown-linux-gnu` and, checked with
  `cargo xwin build --release --lib --target x86_64-pc-windows-msvc`, for Windows; its
  `rust-toolchain.toml` pins a nightly for its own development only, and a build inside rav1g's workspace
  does not read it. Edition 2021 inside an edition 2024 workspace is fine.
- **Assembly.** `build.rs` runs nasm (2.14 or newer) through `nasm-rs` and archives the objects with
  `cc`. The cross build needs nasm in the build image; the Windows runner needs it installed (it is not
  part of the image). Only two files are needed (`msac`, `refmvs`), so the build script of the
  vendored copy lists those.
- **Imports.** rav1d has no file, environment or console access outside logging (`src/log.rs`, a callback
  or standard error) and debug prints that are compiled out; it uses `libc` only for types and error
  numbers. Its threads are `std::thread` (workers named by rav1d, parked when idle), its locks
  `parking_lot`. On Windows `parking_lot_core` 0.9.10 declares five functions of `kernel32.dll` through
  `windows-targets`: `GetLastError`, `CloseHandle`, `GetModuleHandleA`, `GetProcAddress`, `Sleep`; it
  looks up `WaitOnAddress` and `WakeByAddressSingle` at run time and falls back to keyed events of
  `ntdll.dll`, also looked up at run time. In the Windows library the objects of rav1d and
  `parking_lot` name `Sleep`, `CloseHandle`, `GetModuleHandleA`, `GetProcAddress` and
  `WakeByAddressSingle` and nothing else of Win32. All of them are in `WindowsApp.lib`; with the rule of
  step 5 (no import member for a desktop DLL in `rav1g.lib`, `WindowsApp.lib` ahead of the system
  libraries; `testing/uwp_imports`) they come from the API sets. If the console objects, `parking_lot` is
  replaced by the locks of `std` in the vendored copy; that is mechanical. Nothing here touches the
  question of the standard library's two `ntdll.dll` imports or the fallback to the UWP target with
  `-Zbuild-std`: rav1d adds no import of its own kind.
- **Symbols.** The library built here has 1,913 global functions named `dav1d_*` (the assembly, through
  `private_prefix`, and the C API in `lib.rs`). An application that links dav1d statically and rav1g
  statically would have them twice. The vendored copy drops the C API and gives the assembly another
  prefix (`build.rs` and the declarations in `msac.rs`, `refmvs.rs`, `cpu.rs`).
- **Panics.** rav1d returns errors for invalid streams, but it is Rust with bounds checks and
  `unwrap`: a bug shows as a panic. rav1g's workspace unwinds, so the worker loop can catch a panic and
  fail the frame; rav1d's own profile (panic abort) is not used. With the fallback target and
  `-Cpanic=immediate-abort` that is not possible; noted for that decision.
- **Memory.** The parse state per frame context and the removal of the pixel buffers are in
  [Slots and memory](#slots-and-memory). The picture allocator must not allocate.

## Alternatives

- **Tile threads only, with the C parser.** Exists (`-t`). It does nothing for 1-tile streams, which
  three of the five 4K clips are, the heaviest among them, and nothing for the work per frame.
- **A faster single-thread parser by other means.** rav1d's entropy kernels inside the libaom-derived
  parser: the symbol decoder is one part of the difference, the rest is how contexts, coefficients and
  CDFs are laid out, which is the parser. The measured ratio is that of the whole first pass; the design
  takes it whole.
- **dav1d (C) instead of rav1d.** The same algorithms and the same assembly; rav1d's authors report it a
  few percent behind dav1d, not measured here. It would be patched as deeply. Against it: the decoder is
  to end without C, the build is cargo with `cc` only for assembly, the sink can be inlined into the
  parser when both are Rust, and the parser is the part that reads untrusted bytes.
- **The current parser, frame-parallel.** Its state is one `AV1_COMMON` and one current frame in the
  host; frame threads mean per-frame contexts and the CDF and motion vector waits rav1d has. The gain is
  bounded by the same CDF chain (1.5 to 1.8 with two threads) at 2.3 times rav1d's work per frame.

For goal 1 the chosen design wins because it removes the CPU limit with one thread; for goal 3 because
it does less than half the work, needs no second thread for it, and frees the 85,000 lines of C and
their memory.

## Plan

Each step leaves a decoder that works; both parsers are in the program until step 5, chosen at run time
(`rav1g-dec -parser`), so every gate can compare them.

1. **Vendor and build.** `third_party/rav1d` at the pinned commit with its `COPYING`; the patches that
   only remove (C API, pixel code, assembly other than the two files, the symbol prefix). nasm in the
   three build environments (Windows runner, cross build, the application-container library).
   Gate: builds green; the import scan of the application-container library unchanged except for the
   five functions above; on a Linux runner the unpatched rav1d decodes the conformance set to the
   reference md5 (a second software reference next to dav1d, cheap to keep).
2. **Parse-only mode and the sink, with an oracle.** The mode, the sink trait, the change in
   `decode_coefs`. A sink that fills plain memory in the GPU layouts, and a dump of the same buffers
   from the C parser (the stage dumps already write mode info and block lists). Gate: for every frame of
   the conformance set the records (fields that anything reads), the grid, the block lists, the
   transform block records and the coefficients are equal between the two parsers. No GPU involved; runs
   on Linux.
3. **The host on the sink, one frame in parse.** `frame_begin` and `frame_end`, the picture allocator,
   the header module, output and show-existing, errors. Gates: 251 of 251 on WARP with `-parser rav1d`,
   md5 against dav1d and AOM; stage dumps equal to the C parser's on the seven dump streams; the
   "MEMORY" lines; then the console md5 set and `-gputime` against the C parser: tile decode time, decode
   thread, frames per second on the 4K clips.
4. **Frames in parallel.** Frames as values, the ordered submission queue, references counted by the
   host, settings for workers and frames in parse. Gates: the conformance set on WARP with one to four
   frames in parse and one to eight workers, equal md5 in every combination (run repeatedly: the order of
   threads is the risk); console md5 set; console timing with two frames in parse, slots three and four.
5. **The pool** in place of the per-slot shares, and the defaults by frame size
   ([done](#step-5-the-pools)). Gates: conformance;
   "MEMORY" lines; console application memory with two frames in parse not above today's three slots;
   a stream that exhausts the pool decodes (the parse waits).
6. **The C parser leaves** ([done](#step-6-the-c-parser-leaves), with what it left of this list).
   `libav1/av1`, `aom*`, their build in `rav1g-sys`, `host_entry.c`, the
   bindings to parser structs, `-parser`. Gates: everything of CI; console md5 set and timing; licence
   files reviewed.

Behind step 6, the last item, decided 2026-11-14 ([done](#p010-output)): **P010 output mode.** rav1g's existing single output
pass (output copy + film grain) writes P010 (MSB-aligned, interleaved UV) into a shareable D3D12
texture plus shared fence, for the owner's app's D3D11 path. Tone mapping is done by that app
(decoder-neutral), not by rav1g. Until then, keep the output stage a single fused pass.

Console decision points: after step 3 (is the projected parse time real, and is 4K30 reached on
`t40x1ld`), after step 4 (is a second frame in parse worth its memory before the pool exists).

### Risks

- **Byte identity of the translation.** libaom derives some record fields in its own way (the transform
  size of skipped inter blocks, `inter_tx_size` for blocks cut by the frame edge, the vector of global
  motion blocks, chroma positions of blocks under 8x8, the warp validity flag). The oracle of step 2
  finds these before a shader runs.
- **Behaviour around the parser:** operating points and spatial layers, which frame of a temporal unit
  is output, sequence changes with a new size, intra-only frames, show-existing of a key frame, film
  grain seeds. The conformance set has streams for each; the rule for output frames is ported, not
  replaced by rav1d's.
- **The projection.** Zen 2 against the development machine, and the mapped coefficient buffer on the
  console; step 3 measures both.
- **The fork.** The patches touch `decode_b`, `decode_coefs`, `read_coef_blocks`, the task scheduler and
  frame setup. Kept as a list on a pinned commit; updates of rav1d are optional.
- **Thread order.** Out-of-order completion, references released early, errors in one frame while others
  are in parse. Step 4's repeated runs with varied thread counts are the test.
- **Memory** until step 5: two frames in parse at 4K 10-bit only where a fourth slot fits.
- **The decode thread's other work** (about 8 ms per 4K frame: setup, memsets, recording) leaves little margin under 33.3 ms once the parser is about 20 ms; it is not addressed here.

### Estimate

Steps 1 and 2: two to three days. Step 3: three to four. Step 4: two. Step 5: two to three. Step 6: one.
About two working weeks to the removal of the C parser, with the console tests of steps 3 and 4 as the
points where the plan can change.

## Progress

### Steps 1 and 2 (2026-11-13)

Done, on Linux and in the Windows builds; no GPU stage reads anything of the new parser yet. The
decoder is the decoder it was.

**What is in the tree.**

- `third_party/rav1d`: rav1d at `2e7216c`, the parse pass only, behind a sink (`src/parse.rs`):
  67 files, 1.4 MB, 39,100 lines, against 1,364 files upstream (329,000 lines under `src`). 51 files are
  upstream's byte for byte, 12 are changed (+549 −4,852 lines), 4 are ours. `PATCHES.md` there lists
  every change and why; `upstream_diff.sh` holds the directory against a checkout of upstream and writes
  the diff. The changes take away, or hand what is read to the sink; none changes how a syntax element
  is read. The scheduler is upstream's: the reconstruction task of a tile returns at once, the filter
  tasks do nothing, a picture is a handle without samples. (Since 2026-12-23 the threads have a queue of
  rav1g's: [The queue of the one pass](#the-queue-of-the-one-pass-2026-12-23).)
- `crates/rav1g-parse`: `record` (a block of rav1d as a mode info record), `sink` (the sink that writes
  records, grid, transform block records and coefficients into memory a host gives it, and counts the
  block lists with the host's `av1_mi_push_block` at the end of a tile), `digest` (what the parser reads
  from a stream as one number).
- `tools/rav1g-parse-check`: the oracle of step 2, below. Linux only. (Since 2026-11-14 its reference is
  rav1d's own parse with one thread, not libaom: see "The libaom sources leave `main`" at the end.)
- `testing/rav1d_md5`: upstream rav1d, unchanged, as a decoder on the conformance streams.
- The library has rav1d linked: `rav1g_parse_digest_*` in `rav1g.h`, `rav1g-dec -parsedigest`.
- `crates/rav1g-sys` builds on Linux as the entropy decoder alone (no shaders, no D3D12 host), which
  is what the oracle links.

**Step 1, the gates.**

- *Builds.* nasm on the Windows runners through `.github/actions/nasm` (the release of nasm.us, checked
  by its SHA-256, kept in the Actions cache), `apt-get install nasm` in the cross build. rav1d builds
  with the workspace on stable, for MSVC, for clang-cl through `cargo xwin`, and in the two libraries of
  the test player's packages.
- *Imports of the application-container library.* The probe DLL of the cross build (every function of
  `rav1g.h`, `WindowsApp.lib` first) imports the same 98 functions of the same 30 DLLs as before rav1d
  was in it: no line of its import table changed. The functions the list above expected
  (`GetLastError`, `CloseHandle`, `GetModuleHandleA`, `GetProcAddress`, `Sleep`,
  `WakeByAddressSingle`) were already imported by the standard library. Two imports did appear at first,
  `GetSystemInfo` and `ceil`, both from rav1d choosing its own number of threads (the number of
  processors and its square root); the copy now takes the numbers from the application, and they are
  gone. The same holds for the test player's packages: the import tables of `rav1g.dll` and the player
  of the default package (95 functions of 29 DLLs, and 284 of 36) and of the player of the MSVC package
  (305 of 48) are line for line those of the run before. `rav1g.dll` grows from 3,674,112 to 4,382,720
  bytes.
- *Upstream rav1d on the conformance set.* `testing/rav1d_md5` builds upstream's crate at the commit
  from its repository and compares the md5 of every output frame with the references (AOM's md5 files,
  and dav1d's through ffmpeg for the others). CI job `rav1d`, on a Linux runner: 252 of 252 streams,
  1,045 frames. The same job runs `upstream_diff.sh`.

**Step 2, the oracle.** (As it was until 2026-11-14, with the entropy decoder of libaom as the
reference.) `rav1g-parse-check` runs both parsers on a stream, temporal unit by temporal
unit, each into plain memory laid out as a pipeline slot of the D3D12 host lays it out
(`av1_setup_macroblockd`): the entropy decoder of libaom with a host that has no GPU (the functions of
`dx/av1_core.h`, about 20), rav1d with the sink. The block lists of both are counted by the host's own
`av1_mi_push_block`, compiled into the program from `crates/rav1g/src/host/blocks.rs` as it is. Then
every buffer of a frame is compared over its whole size: the mode info pool record by record and field
by field, the grid as record indexes, the transform block records, the coefficient buffer (it starts
as a pattern, so a coefficient one side writes and the other does not is seen), the block index list,
the block maps, the wavefront grids of intra prediction, the tiles' cursors and counters, the palette
blocks and the loop restoration units. CI job `parse-check`, with one and with four parser threads.

What it found, and how the sink reproduces libaom:

| What | libaom | rav1d | In the sink |
| --- | --- | --- | --- |
| `partition` of the four 4x4 blocks of a split 8x8 | `PARTITION_NONE`: no partition is read under 8x8 | the split of the 8x8 | a split becomes none (it only occurs there) |
| `ref_mv_idx` | counted from the second entry of the list for modes with a NEARMV | counted from the first for every mode | one less for NEARMV, NEAR_NEARMV, NEAR_NEWMV, NEW_NEARMV |
| Coefficients that are zero | not written: the buffer is zero where a frame did not write (the transform stage clears what it read) | the sink's memory, 32 bits each | not written either |
| Coefficient values | dequantised, masked to 24 bits, not clamped to the bit depth | clamped | the clamp is removed in the copy (`recon.rs`) |
| Count in a transform block record | coefficients up to the last, rounded up to four | index of the last | `(eob + 4) >> 2` |
| Transform size of a skipped inter block, of a lossless block | `read_tx_size`: the largest of the block (4x4 if lossless, or in a frame of 4x4 transforms), written to all 16 entries of `inter_tx_size` | the block's `max_ytx`, split bits unused | the same rule from block size and segment |
| `inter_tx_size` of a block with a coded tree | written leaf by leaf; entries of the part outside the frame are never written; `tx_size` is the last leaf | two words of split bits | the tree is walked as `read_tx_size_vartx` walks it, from the split bits; entries outside the frame stay zero |
| CDEF index | in the record that the top left 4x4 unit of each 64x64 points to; −1 if all its blocks are skipped; not written in a lossless or intra-block-copy frame | per 64x64 in the loop filter masks | written through the grid at the end of the superblock |
| Lossless 4x4 transform | `DCT_DCT` with its own counter (`TX_SIZES_ALL`) | `WHT_WHT` | mapped |
| Filter intra | DC mode with the filter next to it | a mode of its own | mapped |
| Chroma from luma | index and joint sign | two signed values | computed back |
| Reference of an inter-intra block, of a single reference | second reference `INTRA_FRAME`, `NONE_FRAME` | a flag | mapped |
| Local warp that cannot be fitted | `wm_params.invalid` | the model's type stays identity | the mark is set, the numbers are not written (see below) |
| Palette index map | extended to the whole block: columns and rows outside the frame repeat the last one inside | columns filled, rows not | the host of the sink repeats the last row |

Equal without any work: the vector of a block with a global motion mode (rav1d stores the vector
libaom derives from the model), the positions of chroma transform blocks of blocks under 8x8, the
warp flag of a reference under global motion (`gm_warp` of the slot, against rav1d's
`gmv_warp_allowed`), the delta of the loop filter and the quantiser index of a block, segment ids,
compound types and masks, the interpolation filters, intra block copy, loop restoration units.

Two things are not compared. `num_proj_ref`, the number of samples libaom found for a local warp:
nothing behind the parser reads it. The numbers of a local warp that libaom marked as not valid: the
fit stopped somewhere and the block is predicted from its vector; the mark itself is compared. **No
stream we have contains such a block** (0 of 470,000 local warps), so that mark is the one field the
oracle has not exercised.

Results. In CI, on a Linux runner, the 252 streams of the conformance set are equal in all 1,108
frames, with one parser thread and with four: 1,241,146 records, 1,483,395 transform blocks,
44,829,632 coefficient slots, 477 palette planes, 6,559 loop restoration units. Among the records:
768,000 inter blocks (481,000 skipped, 184,000 with transform sizes that are not all one), 202,000
compound (44,000 with a wedge or difference mask), 31,000 inter-intra, 132,000 with overlapped motion,
42,000 local warps, 11,600 with a global motion mode (4,900 warped), 17,000 intra block copies, 354,000
blocks that are 4 wide or high, 10,700 that cross the frame edge.

Locally, beyond that set, these are equal too: 13 small streams encoded
for the purpose with libaom, rav1e and SVT-AV1 (segmentation, loop filter deltas, lossless, screen
content with palettes and intra block copy, monochrome, 128x128 superblocks with tiles, error
resilient; 330 frames), and longer clips (a 1080p clip of 14,645 frames with 19 million records, 4K
clips of 300 frames, a 4K clip with 40x8 tiles; the small streams and the tiles clip also with four
parser threads). Among the records compared: 4.7 million compound blocks (1.4 million with a wedge or difference mask), 1.2
million inter-intra, 3.9 million with overlapped motion, 470,000 local warps, 260,000 with a global
motion mode (46,000 of them warped), 5.2 million inter blocks whose transform sizes are not all one,
480,000 blocks that cross the frame edge, 23,500 in a segment that is not 0, 1,600 with a loop filter
delta, 17,000 intra block copies. The conformance set itself has no block in a segment other than 0
and none with a loop filter delta: those two come from the streams encoded for the purpose, which are
not in CI.

What the entropy decoder of libaom needed from the plain host, and so from the D3D12 host today (step
3 has to give the new parser the same, or not need it):

- The frame buffer description of a frame with super-resolution is rewritten to the upscaled width
  after the frame (`postfilter.rs`); libaom takes the size of a reference from there. Without it the
  parse of a later frame goes wrong. rav1d keeps this itself.
- Per frame buffer, the motion vectors and the segment map of the frame in it; the context arrays above
  a tile row; the loop restoration units; the motion field. rav1d owns all of these.

Found on the way: `end()` of `aom_util/aom_thread.c` joined a thread that was never started (the
worker that runs on the calling thread), which the Windows emulation of pthreads tolerates and glibc
does not; it now ends only workers that have a thread. Two `#include` lines of the entropy decoder had
backslashes. The bindings give a C enum the type `int` on every target (a Linux compiler takes
`unsigned int`; the host is written against the Windows type).

On damaged streams the two parsers do not behave alike, as expected: libaom reports the frame and goes
on with the next temporal unit, rav1d returns an error for the unit and drops the rest of it (seen on
the cut-tile streams; the frames both parse are equal). What an application sees for a damaged stream
is decided in step 3.

**The digest.** `rav1g_parse::digest` folds what the parser hands the sink (the record of every block,
transform blocks, coefficients, palettes, CDEF indexes, loop restoration units) into a 64-bit number
per stream. `rav1g-dec -parsedigest` prints it in the Windows builds, `rav1g-parse-check -digest` on
Linux, and CI job `parse-digest` requires the same lines from the MSVC build, the Linux cross build
(both with four threads) and the Linux build (one thread). It is the cheap check that the parser,
with its assembly, runs the same in every build; the values are checked on Linux.

**CPU cost of the sink** (`rav1g-parse-check -time`: the stream parsed with a sink that keeps
nothing, and with the sink writing the buffers; one thread, best of three, the difference is the
sink). On the development machine, 3840x2160, milliseconds a frame:

| Clip | Parse alone | With the sink | Sink | of which block lists |
| --- | --- | --- | --- | --- |
| `a1_8b4k_300` (light) | 4.7 ms | 5.3 ms | 0.6 ms | 0.2 ms |
| `fg4k_300` | 8.1 ms | 9.0 ms | 0.8 ms | 0.3 ms |
| `j4k40` (heavy) | 14.6 ms | 16.2 ms | 1.6 ms | 1.5 ms |
| `t40x8` (40x8 tiles) | 11.8 ms | 11.9 ms | 0.1 ms | 0.5 ms |

The difference of two runs is noisy at this size (the last row has a sink smaller than its block
lists), but the estimate of [CPU cost of the hand-off](#cpu-cost-of-the-hand-off) holds: about 0.5
ms on a light 4K frame, 1.5 ms on a heavy one. Most of it on a heavy frame is `av1_mi_push_block`,
which the tile threads of the entropy decoder run today as well; the records, the grid and the
transform block records are the smaller part.

On the Linux runner of CI (`parse-check`, the two largest streams of the set): the 4K stream
`nf-dvbdash-a1-8b-2160p`, 23 frames, parse 5.7 ms, with the sink 7.6 ms, the sink 1.9 ms (block lists
0.4 ms); `nf-chimera-10b-1080p`, 33 frames, parse 3.7 ms, with the sink 4.4 ms, the sink 0.75 ms (block
lists 0.3 ms). That 4K stream is the source of `a1_8b4k_300` above, where the sink is 0.6 ms: the runner
is the slower machine for this, and 23 frames are few. What is left when the block lists are taken off
is mostly memory: the grid alone is one pointer per 4x4 unit, 4 MB written for a 4K frame, which the
entropy decoder of libaom writes as well.

**What step 3 starts from.**

- `ParseSink` and `rav1g_parse::sink::Sink` with its `SinkHost`: the D3D12 host implements `SinkHost`
  on the mapped buffers of a slot (`frame_begin`, `tile_begin` with the cursors of
  `av1_setup_macroblockd`, `palette` in place of `av1_intra_palette`, `superblock` for the loop
  restoration units, `tile_end`, `frame_end` in place of `av1_decode_frame_gpu`).
- The sink calls `av1_mi_push_block` through structs of the entropy decoder that it fills itself (an
  `AV1Decoder` with the frame's size, grid and superblock size; a `MACROBLOCKD` per tile). That works
  unchanged with the real host; a block context of the host's own is step 6.
- One frame is in parse at a time (`Sink` keeps one frame's state); the tiles of a frame may be parsed
  side by side.
- The sink leaves the second share of a slot alone: the oracle gives a tile room for all its blocks and
  the worst-case coefficient layout. The real host has to switch shares as `av1_setup_sec_data` and
  `av1_setup_ext_coef_buffer` do, or size the parts for the worst case (step 5 replaces the shares).
- Still to come from rav1d for the host, and not part of the sink yet: the frame header in the host's
  terms (quantiser matrices, loop filter levels, CDEF and loop restoration parameters, film grain,
  reference list and scale: `ParseFrame` has the headers), the picture allocator, output order and
  show-existing, operating points, errors.
- The warp validity mark needs a stream that has such a block.

**Runs.** Commits `85f6fbe` (rav1d as published), `5632c6c` (the changes to it), `e5e9e42` (the
workspace, the sink, the oracle, CI), `159fb21` (this section). CI run 43429728285 on `159fb21`, all 17
jobs green: 252 of 252 on WARP with `rav1g-dec` of the MSVC build and of the cross build, also through
`rav1g.h`, with `-poisonmi`, `-poisonbuf` and `-interfast`; order check, cut-tile, player smoke, memory
check, the equality with the C++ decoder; no device removal; the import checks of both packages and of
the application-container probe; `rav1d` 252 of 252; `parse-check` 252 of 252 with one and with four
threads; `parse-digest` the same 252 lines from the three builds. The sink on that run's runner: 1.8 ms
on the 4K stream, 0.6 ms on the 1080p stream. Before it, on a throwaway branch: run 43426711444 (the
whole workflow; everything green but the build of `parse-check`, where bindgen loaded a libclang of
another version than the headers clang gave it) and run 43429200887 (that job alone, with one LLVM
version as in the cross build).

### Step 3 (2026-11-13)

Done: the D3D12 host runs on the sink, one frame in parse at a time. A decoder is created with one of
the two parsers and keeps it; the entropy decoder of libaom is the default until the console has timed
both. (It has: the default is rav1d now, and the table below is the state of step 3. See
[Console after step 3](#console-after-step-3-rav1d-is-the-default).)

| Where | The choice |
| --- | --- |
| Rust | `Settings::parser`: `Parser::Libaom` (default) or `Parser::Rav1d` |
| C (`rav1g.h`) | `Rav1gSettings::parser`: `RAV1G_PARSER_LIBAOM` (default) or `RAV1G_PARSER_RAV1D` |
| `rav1g-dec` | `-parser c` (default) or `-parser rav1d`, per task |
| Test player | `-parser c` (default) or `-parser rav1d`, per task line ([test-player.md](test-player.md#parser--parser)) |

**What is in the tree.**

- `crates/rav1g/src/host/rav1d_host.rs`: the host of the sink (`SinkHost` on the mapped buffers of a
  slot) and the decode call of such a decoder. `aom_codec_dec_cfg_t::parser` selects it; the decode call
  of the C interface (`decoder_decode` of `av1/av1_dx_iface.c`) hands the temporal unit to it instead of
  to the entropy decoder. Everything else of a decoder is the same code: creation, slots, frame buffers,
  recording, submission, the completion thread, the drain.
- The stage modules read a frame's header through the structs of the entropy decoder. The new host
  keeps such structs of its own, cleared, and writes into them what the stages read (about 60 fields)
  from the headers rav1d has parsed; it then calls the functions the entropy decoder calls. A field
  libaom does not write for a frame is not written either, so the structs hold the same values frame
  for frame, also the ones that are left over from an earlier frame. The stages do not see which parser
  ran, and no stage module changed. This is the "small module" of [Frame level](#frame-level); it goes
  with the C structs in step 6.
- The sink (`crates/rav1g-parse/src/sink.rs`) switches to the second share of a slot as the entropy
  decoder does: a tile whose part of the mode info pool is full goes on in the part of the frame's second
  slot, and a tile whose coefficients have reached the mark of their part goes on there at the next
  superblock (`av1_setup_sec_data`, `av1_setup_ext_coef_buffer`, now also as Rust functions of
  `frame.rs`). A frame takes a second slot under the same conditions with both parsers.
- `third_party/rav1d`: the sink is told about a sequence header (and can refuse it), about a frame
  header that shows a reference slot, and where the OBU of a frame lies in the data; it says at the end
  of a frame whether the frame stands; the parse of a tile is timed for it. `PATCHES.md` has the list
  (13 files changed, 50 as upstream).

**How each duty of the host is done.**

| Duty | With the entropy decoder of libaom | With rav1d |
| --- | --- | --- |
| Frame begin | `av1_setup_frame`: a slot, the clears, the frame's buffers and references counted | the same three functions, from `frame_begin` of the sink, on the thread of the decode call |
| Tiles | `av1_setup_macroblockd` per tile thread | `tile_begin` of the sink, the same function, on rav1d's thread for the tile |
| Palette | `av1_intra_palette` | `palette` of the sink into the same writer; the rows of a block outside the frame repeat the last one inside |
| Loop restoration units | the entropy decoder writes `rst_info[].unit_info` | `superblock` of the sink writes the same array (the host memory the decoder has for it) |
| Frame end | `av1_decode_frame_gpu`: record, output image, submit | the same two functions from `frame_end`; the time between `frame_begin` and `frame_end` is `entropy_wall` |
| Frame buffers | libaom's buffer pool calls the host for a buffer and when it lets go | the host keeps the eight reference slots itself, as libaom does: a frame that stands refreshes its slots, a key frame shown by `show_existing_frame` takes all, a new sequence empties them. rav1d's pictures are handles without samples and are not looked at |
| Output order | the completion thread hands frames over in the order of submission | the same: frames are submitted in decode order |
| Which frame of a temporal unit is output | `av1_frame_is_output`, a look ahead over the OBU headers behind the frame | the same function, asked with the place of the frame's last OBU in the data of the call (rav1d's own rule and picture queue are not used) |
| `show_existing_frame` | `av1_decode_sef`: an output copy with the film grain of the shown frame | the same two functions from `show_existing` of the sink, with the film grain parameters the host kept for the frame |
| Operating point, all layers | `AV1D_SET_OPERATING_POINT`, `AV1D_SET_OUTPUT_ALL_LAYERS` | the operating point goes to rav1d when the parser is made (the first decode call) and decides which OBUs are parsed; all layers is libaom's output rule |
| A sequence the decoder was not created for | `AOM_CODEC_NEEDS_RECONFIGURE` before anything of it is decoded | the sink refuses the sequence header with the same code and the same text; rav1d keeps the state it had |
| Superres | the host rewrites the frame buffer's width to the upscaled one, which the entropy decoder reads for later frames | the same rewrite, for the host's own stages; rav1d keeps the sizes of its references itself |
| Film grain | `cm->film_grain_params`, kept per frame buffer | from rav1d's header, in libaom's numbers (the chroma multipliers and offsets as coded), kept per frame; a frame that takes the parameters of a reference gets what was kept for that reference |
| Global motion | the models with their shears | the matrices of rav1d's header through libaom's `get_shear_params` |
| The slot's second share | `av1_setup_sec_data`, `av1_setup_ext_coef_buffer` | the sink, at the same points (above) |
| Timers | `entropy_sum` per tile thread, `entropy_wall` around the tiles | `entropy_sum` around every superblock row of a tile, `entropy_wall` from the end of the frame's set-up to the start of its recording: both have the sink inside, and rav1d's set-up and wrap-up of the frame's parse |

Only 4:2:0 and monochrome sequences are taken with rav1d (the sink and the shaders are for those); the
entropy decoder reads other layouts and the stages then decode them wrongly.

**A damaged stream.** (Since 2026-12-22 the rule covers every kind of damage: ["Lost
frames"](#lost-frames-2026-12-22) at the end of this section. This is what step 3 did.) The two parsers
do not do the same, and step 3 keeps rav1d's rule:

- The frame whose parse fails returns its slot and its buffers and is not submitted, and the decode
  call returns the error (`Corrupt frame`, "Failed to decode tile data: the parse of the frame ended
  with an error"). The rest of its temporal unit is dropped. This is the same with both parsers.
- With the entropy decoder of libaom the reference slots stay as they were before the frame, and the
  frames that follow are decoded from them: wrong pictures, or further errors when the wrong state does
  not parse, until a key frame.
- With rav1d the slots the failed frame was to refresh are empty afterwards (rav1d's own bookkeeping,
  and the host's map does the same). A later frame that names an empty slot fails before anything of it
  is set up: the decode call returns `Corrupt frame`, "The temporal unit could not be parsed
  (InvalidArgument): ...", and that frame's own slots stay as they were. A frame whose references are
  all whole is decoded. (A slot that no frame was ever decoded into, as at a start in the middle of a
  stream, is another case since 2026-11-26: the frame that names it is skipped without an error,
  [integration.md](integration.md), "Starting in the middle of a stream"; rav1d keeps the spec's
  RefValid apart from the slot's picture for that, so a slot that is empty because its frame failed
  still fails the frames that name it.)
- With both, decoding is right again from the first frame whose references are whole, at the latest
  the next key frame, and the frames before the damage are right.

Why rav1d's rule and not libaom's: with frames in parallel (step 4) the references of a failed frame
cannot be put back, because later frames have already taken them; "a frame that depends on a failed
frame fails" is a rule the host can keep there, and it never gives the GPU a frame that was parsed
against the wrong references. For an application it means missing frames instead of wrong ones, each
with an error from the decode call. The checks keep their meaning: the cut-tile check
(`testing/conformance/cut_tile_check.py --parser rav1d`) holds the same things as with the C parser (the
task ends with the error and has the frames before the damage; the stream behind it is right; with
`-continue_on_error` the decoder goes on, the frames before the damage and from the next key frame on
are those of the reference; no lost device), with rav1d's words for the error. Measured on the two
streams of that check and on the one-tile stream followed by itself whole: the frames from the next key
frame on are the same with both parsers, frame for frame.

Two things had to be right for this. `Parser::send` of the copy leaves nothing of the data with the
parser after an error: upstream's queue of pictures keeps unread data when a picture is ready, also
behind an OBU it could not read, and the next call then read that OBU again in front of its own data
and failed, key frame or not (since 2026-12-22 `Parser::send` reads the OBUs itself and the copy has no
such queue). And the sink's verdict on a frame reaches rav1d (`frame_end` returns
whether the frame stands), so that a frame the host could not take (a tile without room in two shares)
is a failed frame in rav1d's bookkeeping as well.

A panic in rav1d (a bug, not a damaged stream) is caught at the decode call when the parse runs on its
thread: the call returns an error and the decoder decodes nothing more. With more than one parser
thread a panic on a worker thread is not caught yet (step 4).

<a id="lost-frames-2026-12-22"></a>**Lost frames** (2026-12-22). The rule is: a frame comes out right or
not at all. Up to then it held only for a frame whose parse failed. A frame that was lost in any other way
(its header or an OBU of it could not be read, a tile group was missing, a reference of it was lost, the
host had no buffer for it) left its reference slots as they were, with the frames that it was to replace, and
the frames that followed were predicted from those: wrong pictures without an error. With one frame in parse
it also took the rest of its temporal unit with it, whose slots stayed as they were too. Now:

- Wherever a frame is lost, the slots it was to refresh are empty from there on, in rav1d (`lose` of
  `obu.rs`) and in the host (`SinkHost::lost`). When its header could not be read those are all eight: it may
  have been a frame for any of them. The specification has no words for it, since such a stream does not
  conform; it is what 7.20 and 5.9.2 do with frames that never came (`RefValid` 0 for a slot whose
  `ref_order_hint` does not fit).
- A frame that names an empty slot is lost too, and so on; a `show_existing_frame` of one shows nothing and,
  when the lost frame was a key frame or may have been, empties every slot (7.21).
- What is behind a damaged OBU in the same call is decoded, with one frame in parse as with several, unless
  it cannot be found (the size of an OBU) or read (behind a sequence header that is lost, nothing is decoded
  up to the next one). The call returns the first error.
- A frame without all its tile groups is lost where the next frame begins, and at the end of the call: a
  call is a temporal unit. A metadata OBU that cannot be read is an error of the call and loses no frame.

What cannot be seen is not covered: tile data that is damaged and still parses, a frame whose OBU is not
there at all or has another type, and a damaged frame header that reads as a right one.

Two tests hold it. `crates/rav1g-parse/tests/lost_frames.rs` makes small streams of random frames, damages
them in every one of these ways and compares what the parser and the slots of the sink do with a model of the
rule, with one and several threads and frames in parse. On the parser and the host's slots before the change,
18 % of the frames that were decoded from these 1,600 streams were predicted from other frames than in the
whole stream (10,798 of 58,212 with one frame in parse, 10,189 of 58,658 with several).
`testing/conformance/lost_frames_check.py` does it with two streams of the conformance set and the whole
decoder: the frames out are exactly those that do not depend on the damage, with the md5 of the whole stream.
It also decodes a whole stream with a decoder that is told once that memory is short, so that a hidden frame
gets no palette buffer.

**Gates** (CI run 43447155433 on `a2fb4be`, all 17 jobs green; WARP):

| Gate | With `-parser rav1d` |
| --- | --- |
| Conformance set, md5 against dav1d and AOM | 252 of 252 with `rav1g-dec` of the MSVC build and of the cross build, four threads |
| The two parsers against each other | md5 per output frame: 252 of 252 streams equal, 1,045 frames |
| Stage dumps of the seven dump streams | every frame buffer behind every stage and every list the stages read equal (block lists, loop filter lists and parameters, CDEF and loop restoration lists, the info line); the mode info records equal in what a stage reads of them, see below |
| MEMORY lines | the same as with the C parser in all 10 cases |
| Through `rav1g.h` (`-capi`) | the part of the set, and the cut-tile check |
| Cut-tile check | the program, the program through `rav1g.h`, the player's decoder code; MSVC build and cross build |
| Order check, memory check | both builds; 40 decoders md5 pass, video memory back at the start after every release |
| `-poisonmi`, `-poisonbuf` (part of the set), `-interfast` (whole set) | both builds |
| Player smoke with `-parser rav1d` | 4 of 4 tasks: MD5 is OK, both builds |
| `D3D12 DEVICE REMOVALS` | 0 in every run |
| Everything that existed, with the C parser | green, with the equality to the C++ decoder (`rust-equal`) |
| Import checks | unchanged: `rav1g.dll` 95 functions of 29 DLLs, the player of the default package 284 of 36, the player of the MSVC package 305 of 48 |

The mode info records in the dumps. The comparison of the two parsers (`stage_dump.py compare
--two-parsers`) lists the records and does not hold them equal byte for byte, for two reasons that are
not the new parser's: the entropy decoder of libaom does not clear a record, so a field the block's
kind does not have (the filter intra mode of an inter block, the warp model of a block without one, the
CDEF index of a record that is not the first of its 64x64, ...) holds what a frame before left at that
place of the pool, and it keeps `num_proj_ref`; the sink clears the record. On the first two frames of a
decoder the records differ in `num_proj_ref` alone; later in such left-over fields. No stage reads
them: what the stages make of the records (`pred_blocks`, `lf_blocks`, `cdef_info`) and every frame
buffer are equal, and the runs with `-poisonmi` pass with both parsers. Reproducing the left-over bytes
would mean writing each field only where libaom writes it; that was not done.

Found on the way to green: the superres denominator in a sequence without superres (libaom does not
write it; the info line of a dump printed 0 against 8), fixed in the host.

**Timing on CI.** (Since 2026-11-13 not a step of a push: the job `parser-timing`, once a week and
when the workflow is started with the `parser_timing` input,
[warp-decoder.md](warp-decoder.md#paired-timing-of-the-parsers).)
`testing/conformance/parser_timing.py`: `rav1g-dec -gputime` with `-parser c` and
`-parser rav1d` in turns on one runner, three rounds each, milliseconds a frame (the mean of the rounds'
means). WARP is a CPU rasteriser on the same cores, so `setup` is the wait for a slot and `frame` is
mostly that; the parse is what compares. One parser thread, except the last stream (eight tiles, four
threads). Run 43447155433:

| Stream | Timer | `-parser c` | `-parser rav1d` | Ratio |
| --- | --- | ---: | ---: | ---: |
| 2160p 8-bit (`nf-dvbdash-a1-8b-2160p`, 15 frames timed) | `entropy_sum` | 12.89 | 8.96 | 0.70 |
| | `entropy_wall` | 12.90 | 9.14 | 0.71 |
| | `setup` | 263.6 | 268.1 | 1.02 |
| | `record` | 0.053 | 0.052 | 0.99 |
| | `frame` | 276.8 | 277.7 | 1.00 |
| | decode call | 379.8 | 374.3 | 0.99 |
| 1080p 10-bit (`nf-chimera-10b-1080p`, 25 frames) | `entropy_sum` | 9.52 | 7.39 | 0.78 |
| | `entropy_wall` | 9.53 | 7.95 | 0.83 |
| | `frame` | 593.5 | 591.4 | 1.00 |
| 1080p 10-bit (`nf-sparks-10b-1080p`, 36 frames) | `entropy_sum` | 5.76 | 4.32 | 0.75 |
| | `entropy_wall` | 5.77 | 4.71 | 0.82 |
| | `frame` | 391.8 | 392.1 | 1.00 |
| 1080p 10-bit, 8 tiles, 4 threads (`syn-tiles-10b-1080p`, 32 frames) | `entropy_sum` | 9.07 | 5.20 | 0.57 |
| | `entropy_wall` | 5.69 | 4.61 | 0.81 |
| | `frame` | 120.6 | 119.6 | 0.99 |

- With rav1d `entropy_sum` has the sink inside (on this runner about 1.9 ms of a 4K frame, step 2), and
  `entropy_wall` also rav1d's set-up and wrap-up of a frame's parse (0.2 ms at 4K, 0.4 to 0.6 ms at
  1080p 10-bit, where it is larger than the C parser's).
- The 2160p stream is the light one of the design's measurements (`a1_8b4k_300`, ratio 0.70 there, the
  same here). The heavy 4K clips, where the design measured 0.42 to 0.44, are not in the conformance
  set: the console decides, with `-parser c` and `-parser rav1d` on the same clip in one launch.
- With four threads on eight tiles the work is 0.57 of the C parser's and the wall time 0.81: rav1d
  parses a tile row as superblock rows that take turns, and the sink's block lists come at the end of
  each tile.

**Open for step 4.** (All of it is done in [Step 4](#step-4-frames-in-parallel), except the two items
that are step 6's and the warp validity mark.)

- Frames as values: the host of the sink and the sink itself keep "the frame in parse" (the slot in
  `curr_frame_data`, the header structs, the tiles' state); `frame_begin` has to hand out a frame, and
  recording and submission have to leave the parse thread, in decode order.
- The reference slots are the host's own already; with frames in parallel a frame's slots have to be
  marked at `frame_begin` and a failed frame has to fail the frames that took it (the rule of "A damaged
  stream"), which rav1d does not do by itself with more than one frame in parse.
- A panic on one of rav1d's worker threads is not caught.
- The operating point is fixed when the parser is made (the first decode call); a change after that is
  not passed on.
- The header structs of the entropy decoder that the new host fills (1.2 MB each, one in the sink and
  one in the host) and the C parser's own state, which a decoder with rav1d still allocates, go in
  step 6.
- The sink's cost (1.9 ms of a 4K frame on the CI runner) is mostly the grid and the records; clearing
  each record before it is filled is part of it and could go where every field is written.
- The warp validity mark is still not exercised by any stream we have.
- The player's packages of this run for the console timing: `uwp_dx12_player_0.2.136.0_x64.msix`
  (default, `rav1g.dll` with the C of clang) and `uwp_dx12_player_0.2.136.2_x64.msix` (C of MSVC), with
  `-parser rav1d` on a task line.

**Runs.** Commits `72c9212` (the host on the sink, the settings, the checks, the notices, the lifecycle
lines) and `a2fb4be` (the comparison of the two parsers' dumps, the superres denominator). CI run
43440279847 on `72c9212`: everything green except the comparison of the two parsers' stage dumps, for
the two reasons above. CI run 43447155433 on `a2fb4be`: all 17 jobs green.

**Licence notices.** `third_party/rust-crates/NOTICES.txt` has the MIT and Apache-2.0 notices of the 32
crates of crates.io that are linked into the library and `rav1g-dec` (rav1d's dependencies and the
Windows bindings), written by `collect.py` there from `Cargo.lock`; CI holds the file against the lock
file and copies it into the `licenses` directory of every package.

**The test player** logs its lifecycle events, one `LIFECYCLE ...` line each
([test-player.md](test-player.md#inputs-and-logs-in-localstate)).

### Where the time goes

2026-11-13. The console timed step 3, the ratio was not the one the design measured, and this section
is the search for the reason: what the console said, what was looked at, what was found, and the
switches and timers that are in the tree so that the console can say which of it counts. What the
console then said, and what became of the switches (`nolfmask` and `tilethread` are the default,
`stage` is gone), is in [the next section](#console-after-step-3-rav1d-is-the-default); this one is
left as it was written.

**The console on step 3.** Package 0.2.136.0, `-t 6 -queue_size 4 -nopresent -gputime`, two runs
each, milliseconds a frame, means. The md5 set is 15 of 15 with `-parser rav1d`; the GPU is as busy
with either parser.

| Clip | Timer | `-parser c` | `-parser rav1d` | Ratio |
| --- | --- | ---: | ---: | ---: |
| `j4k40` (4K 10-bit, 1 tile) | tile decode, wall | 40.99 | 30.53 | 0.74 |
| | tile decode, thread sum | 40.95 | 29.19 | 0.71 |
| | decode thread | 48.27 | 39.53 | 0.82 |
| | wall between frames | 50.47 (19.8 fps) | 41.12 (24.3 fps) | |
| `t40x1ld` (4K 10-bit, 1 tile) | tile decode, wall | 33.88 | 23.77 | 0.70 |
| | decode thread | 42.35 | 32.64 | 0.77 |
| | frames per second | 22.6 | 29.3 | |
| `fg4k_300` (8 tiles) | tile decode, wall | 6.50 | 6.38 | 0.98 |
| | tile decode, thread sum | 28.70 | 27.78 | 0.97 |
| `a1_8b4k_300` (4K 8-bit, light) | tile decode, wall | 10.09 | 13.70 | 1.36 |
| | tile decode, thread sum | 10.06 | 12.71 | 1.26 |
| | decode thread | 16.81 | 20.87 | 1.24 |

So 0.71 to 0.74 on the heavy clips, where the design measured 0.42 to 0.44 for the parse pass alone,
and slower than the C parser on the light clip. What the decode thread does besides the parse stayed
at 7 to 9 ms. The eight-tile clip is bound by the GPU and says nothing here.

**The first suspicion: scattered writes into write-combined memory.** Not confirmed by the code. What
the parse writes into mapped buffers of the D3D12 host, with either parser:

| Buffer | Kind of the buffer (`gpu/d3d12.rs`) | Memory for the CPU | Written by | How |
| --- | --- | --- | --- | --- |
| `idct_coefs`, the coefficients | `UploadUAV`: custom heap, pool L0, `WRITE_COMBINE`, unordered access | write-combined | rav1d's `decode_coefs` (C: `av1_read_coeffs_txb`) | the coefficients that are not zero, 32 bits each, in rising scan order within a transform block, the blocks in decode order; never read |
| `idct_blocks_unordered`, the transform block records | `DeviceUpload`: `D3D12_HEAP_TYPE_UPLOAD` | write-combined | the sink's `txb` (C: the same function) | 16 bytes a record, one after the other, every field once; never read |
| `mode_info_pool`, the mode info records | `HostRW`: custom heap, pool L0, `WRITE_BACK` | cached | the sink's `block`, 224 bytes a record, cleared and filled (the C parser fills without clearing) | read again for the CDEF index of a superblock and for the block lists |
| `mode_info_grid` | `HostRW` | cached | the sink's `block`: a pointer at every 4x4 unit of the block | read by the block lists |
| `gen_mi_block_indexes`, `gen_block_map`, `gen_intra_inter_grid` | `HostRW` | cached | `av1_mi_push_block` at the end of a tile, the host's function, for both parsers | counted up |
| `palette_buffer` | `DeviceUpload` | write-combined | the host's palette writer, for both parsers; screen content only | each sample once; never read |

- rav1d's second loop over a transform block walks the coefficients that are not zero from the lowest
  scan index up (the token loop links them that way), and the patch of step 2 stores each at its scan
  index: the addresses rise, with gaps where a coefficient is zero. That is what the C parser writes,
  in the same order. Nothing is written twice, nothing is read back, there is no `|=` on mapped memory
  and no clear of a record in write-combined memory.
- The block lists are counted at the end of a tile from the records by both parsers (`decode_tile2`
  of libaom does the same loop), so that pass over cold records is not new either.
- What differs in the write-combined buffers is only what runs between two stores. Whether that
  matters on the console cannot be seen on a machine whose upload memory is ordinary memory (WARP,
  lavapipe), so there is a switch for it (`stage`, below).

**What was found instead**, on the development machine and on CI:

1. *rav1d hands a tile from thread to thread.* With more than one worker thread the scheduler of
   upstream puts a tile back into its task queue after every superblock row, wakes a waiting thread,
   and the next row is parsed by whichever thread takes the task first. (Upstream has a path that goes
   on with the next row at once. It is never taken: `check_tile` is asked before the progress of the
   row that has just ended is stored, and says "not yet".) For upstream this interleaves the parse with
   the filters of the rows; here the filter tasks do nothing. With `-t 6` on a stream with one tile that
   is 34 hand-overs a 4K frame between six threads of which five have nothing else to do. Parse and
   sink of `j4k40` on the idle development machine: 15.1 ms a frame with one thread, 19.6 ms with six.
   The console was timed with `-t 6`.
2. *rav1d fills the masks of its own loop filter.* The parse pass of upstream computes, block by
   block, the edge masks and the filter levels of every 4x4 unit for its loop filter
   (`rav1d_create_lf_mask_intra`, `_inter`). The loop filter here is a GPU stage with its own lists;
   nothing reads the masks. Their cost goes with the area of the frame and not with its bits, so it is
   what a light 4K frame mostly consists of: 27 % of the parse of `a1_8b4k_300` without the sink (4.09
   to 2.99 ms a frame), and under wine the median frame of that clip takes rav1d 4.0 ms where the C
   parser takes 2.1 ms (below).
3. *The sink is not it.* It costs what step 2 measured: on `j4k40` under wine 1.9 ms a frame for the
   block lists and 1.4 ms for all other calls of the sink, of 20.5.

**The switches.** Three ways of doing the same parse, each a switch of the decoder so that one package
can time them against each other, all off unless asked for:

| `-parseopt` word | `ParserOptions` field, `RAV1G_PARSER_OPTION_*` | What it does |
| --- | --- | --- |
| `stage` | `stage`, `_STAGE` | The sink collects the coefficients and the transform block records of a tile in memory of its own (32 KiB and 8 KiB a tile, so they stay in the first-level cache) and copies them to their buffers in runs: a run ends when the stage is full, when the buffer does not go on where the run ends (the tile's second share), and at the end of the tile. The parser then writes write-combined memory only through those copies: every word of a run, in order. A coefficient that is zero is then written as zero; without the switch it is left as the zero the buffer has. The bytes of the buffers are the same. |
| `nolfmask` | `no_lf_masks`, `_NO_LF_MASKS` | rav1d leaves out the two calls of point 2 (`ParseSettings::lf_masks` off). |
| `tilethread` | `tile_keeps_thread`, `_TILE_KEEPS_THREAD` | The progress of a superblock row is stored before `check_tile` is asked, so a tile whose next row waits for nothing goes on with it on its thread (`ParseSettings::tile_keeps_thread`). With one frame in parse no thread is woken for the row; the filter tasks, which do nothing, run when the tile is through. With more than one frame in parse (step 4) the signal stays upstream's, because other frames wait for rows. (Since 2026-12-23 a tile stays on its thread with any number of frames: [The queue of the one pass](#the-queue-of-the-one-pass-2026-12-23).) |
| `all` | | The three. |
| `time` | `time_calls`, `_TIME_CALLS` | The calls of the sink are timed, see below. |

`Settings::parser_options` (Rust), `Rav1gSettings::parser_options` (`rav1g.h`), `rav1g-dec -parseopt`
and the test player's `-parseopt` ([test-player.md](test-player.md#switches-of-the-parser--parseopt));
`rav1g-parse-check -parseopt` for the oracle and for `-time`. The two switches inside rav1d are in
`PATCHES.md`: the parse is upstream's with both off.

**The timers.** A timing run (`-gputime`) with `-parser rav1d` has three more CPU timers, all parts of
`entropy_sum` and summed over the tile threads:

| Timer | What |
| --- | --- |
| `sink_lists` | the block lists at the end of a tile. Always on in a timing run: two clock readings a tile. |
| `sink_staged` | with `stage`: the copies of the staged runs into the buffers. Two clock readings a run. |
| `sink_calls` | with `time`: the time inside the calls of the sink for a block, a transform block, a palette and a superblock, from the processor's time stamp counter (two readings a call; the counter's length is taken from the clock over the tile). `sink_staged` is inside. |

`entropy_sum - sink_lists - sink_calls` is then rav1d by itself, and without `stage` it still has the
coefficient stores into the mapped buffer in it; with `stage` those stores go to ordinary memory and
the write into the buffer is `sink_staged`. So `stage` against no `stage`, both with `time`, says what
the direct stores cost. The summary prints the three and that difference. The C parser has no such
timers: it does the same work inside its tile decode.

**Measured.**

Parse and sink alone, no GPU (`rav1g-parse-check -time -parseopt ...`, the development machine, idle,
300 frames, the best of three, milliseconds a frame):

| Clip | Threads | No switch | `nolfmask` | `tilethread` | `stage` | `all` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `a1_8b4k_300` | 1 | 4.76 | 3.49 | 4.88 | 4.97 | 3.70 |
| | 6 | 5.39 | 4.00 | 5.16 | 5.60 | 3.96 |
| `j4k40` | 1 | 15.07 | 15.47 | 15.39 | 15.75 | 15.81 |
| | 6 | 19.58 | 19.86 | 14.89 | 20.42 | 15.18 |
| `t40x1ld` | 1 | 12.48 | 11.78 | 12.42 | 12.43 | 12.04 |
| | 6 | 14.23 | 16.69 | 12.12 | 17.02 | 11.92 |

- Six threads without `tilethread` cost 4.5 ms a frame on `j4k40` and vary from run to run (14.2 to
  17.0 on `t40x1ld`); with `tilethread` six threads are as fast as one, or faster (the parse then has a
  thread of its own next to the one that sends the data).
- `nolfmask` takes a quarter off the light clip and nothing off `j4k40`, whose time is coefficients.
- `stage` costs 0.2 to 0.7 ms here, where the buffers are ordinary memory: it is a second pass over
  the coefficients.

The decoder under wine on the same machine (`rav1g-dec -hw -gputime -t 6`, the first 80 frames, two
runs, `entropy_sum` in milliseconds a frame; lavapipe renders on the same cores):

| Clip | `-parser c` | `-parser rav1d` | `-t 1` | `nolfmask` | `tilethread` | `stage` | `all` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `a1_8b4k_300`, mean | 5.7, 7.2 | 6.3, 6.8 | 6.4, 6.6 | 4.7, 4.6 | 6.8, 7.2 | 6.9, 7.0 | 4.6, 4.8 |
| `a1_8b4k_300`, median | 2.1, 2.4 | 4.0, 4.2 | 3.4, 5.0 | 2.3, 2.2 | 5.2, 5.3 | 4.4, 4.4 | 2.6, 2.7 |
| `j4k40`, mean | 35.6, 34.5 | 20.6, 20.5 | 19.3, 19.8 | 20.1, 20.7 | 21.2, 21.5 | 20.5, 20.1 | 21.7, 22.2 |

- The light clip reproduces the console: without the switches the median frame takes rav1d twice the
  C parser's time, and `nolfmask` brings it to the C parser's.
- `tilethread` gains nothing here and `entropy_sum` rises by 0.7 ms on `j4k40`, while the time around
  the tile rows falls by as much (`entropy_wall - entropy_sum`: 0.85 ms without, 0.23 ms with). The
  machine is oversubscribed in this run (the rasteriser's threads), and a tile that hops between
  threads that have just slept is placed on an idle core each time. This is not the console's
  situation, where the GPU is not on the CPU; the table above is the idle case.

CI, run 43468494277 on a throwaway branch (WARP, the runner's four processors shared with WARP;
`parser_timing.py`, three rounds, `entropy_sum` in milliseconds a frame and its ratio to `-parser c`):

| Stream | Threads | `-parser c` | `-parser rav1d` | `nolfmask` | `tilethread` | `stage` | `all` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2160p 8-bit (`nf-dvbdash-a1-8b-2160p`) | 1 | 9.20 | 8.16, 0.89 | | | | 5.40, 0.59 |
| | 4 | 9.62 | 7.32, 0.76 | 4.74, 0.49 | 7.74, 0.80 | 7.28, 0.76 | 5.06, 0.53 |
| 1080p 10-bit (`nf-chimera-10b-1080p`) | 1 | 7.14 | 5.40, 0.76 | | | | 4.34, 0.61 |
| 1080p 10-bit (`nf-sparks-10b-1080p`) | 1 | 4.15 | 3.29, 0.79 | | | | 2.62, 0.63 |
| 1080p 10-bit, 8 tiles (`syn-tiles-10b-1080p`) | 4 | 6.70 | 4.02, 0.60 | | | | 3.86, 0.58 |

- With four threads on the eight tiles the wall time of the parse goes from 3.49 to 2.83 ms with the
  switches (0.83 to 0.68 of the C parser's 4.18).
- With `time`, the calls of the sink are 0.83 ms of the 2160p frame, the block lists 0.22 ms, the
  staged copies 0.02 ms.
- With more than one thread `entropy_wall` is 2.5 to 4.8 ms above `entropy_sum` on the 2160p stream on
  this runner, with and without the switches: a frame's parse starts on a worker thread, and a thread
  that wakes on a runner whose processors WARP keeps busy waits for one. The console measured 1.0 to
  1.3 ms there with `-t 6` and 0.04 ms with the C parser.

**Gates** (run 43468494277 on a throwaway branch, all 17 jobs green; the same on `main` with the
decode error check added): the parse check against the entropy decoder of libaom
with `-parseopt all`, one thread and four: 252 of 252 streams equal (with `stage` a zero inside a
transform block where libaom writes nothing is the one accepted difference); `rav1g-dec -parser rav1d
-parseopt all,time` on WARP: 252 of 252 md5, MSVC build and cross build; md5 of every frame and the
stage dumps of the seven dump streams against `-parser c`; the part of the set with `-poisonbuf`, 137
of 137; the player's decoder code with `-parser rav1d -parseopt all,time`, 4 of 4; the decode error check
(cut streams) with `-parseopt all`. Everything that existed is unchanged, with both parsers and no
switch. Locally the 244 AOM vectors under wine with `all,time` and with `stage`, and four cut streams,
whose errors and frames are the same with and without the switches.

**For the console.** The switches are off by default and the C parser stays the default: the console
decides. One launch, the same clip, two runs each:

```text
-parser c
-parser rav1d
-parser rav1d -t 1
-parser rav1d -parseopt tilethread
-parser rav1d -parseopt nolfmask
-parser rav1d -parseopt stage,time
-parser rav1d -parseopt time
-parser rav1d -parseopt all
-parser rav1d -parseopt all,time
```

- `-t 1` parses on the thread that sends the data, without rav1d's scheduler: on a clip with one tile
  it is what `tilethread` should reach with `-t 6`.
- `stage,time` against `time`: `entropy_sum - sink_lists - sink_calls` is rav1d with and without the
  stores into write-combined memory, and `sink_staged` is what the copies cost.
- `sink_lists` and `sink_calls` say what the sink is on the console.

**What follows from which answer.**

- `tilethread` and `nolfmask` are meant to become the way the parser works, and `nolfmask` then a
  removal in the copy of rav1d instead of a switch.
- If `stage` wins on the console, it stays and becomes the default; if not, it goes.
- If `entropy_wall - entropy_sum` stays near 1 ms with `tilethread`: a frame with one tile can be
  parsed on the thread that sends the data, also when there are worker threads (rav1d does that only
  when it has one thread). Not done.
- If `sink_lists` is large on the console: the lists of a superblock can be counted when the superblock
  ends, while its records are in the cache, in the same order. Not done; the C parser has the same
  pass.
- If the ratio is still far from the design's after that: `-parseopt time` gives rav1d by itself on the
  console, and the comparison to make is that number against the C parser's tile decode.

**Seen on the way.** A panic on a worker thread of rav1d ends nothing: the decode call waits for the
frame for ever (it happened here with an index one past an array of timers; step 4 has the item).
rav1d clears and makes anew its loop filter masks for every frame (700 KB at 4K) also with `nolfmask`,
because the CDEF indexes of a superblock live in them; that is frame set-up, outside `entropy_sum`.

### Console after step 3: rav1d is the default

2026-11-13. The console timed the switches of [Where the time goes](#where-the-time-goes), and the
answer decided the default.

**The console.** Package 0.2.138.0, `-t 6 -frate -1 -limit 300 -queue_size 4 -nopresent -gputime`,
frames per second, the mean of two runs:

| Variant | `j4k40` (heavy 4K 10-bit, 40 Mbps) | `t40x1ld` (SVT 4K 10-bit, 40 Mbps) | `a1_8b4k` (light 4K 8-bit) |
| --- | ---: | ---: | ---: |
| `-parser c` | 19.5 | 22.7 | 53.4 |
| `-parser rav1d` | 24.5 | 29.0 | 45.8 |
| + `tilethread` | 25.2 | 29.8 | 47.7 |
| + `nolfmask` | 24.6 | 30.3 | 58.6 |
| + `all` (`tilethread`, `nolfmask`, `stage`) | 25.2 | 31.2 | 59.4 |
| `-parser rav1d -t 1` | 25.1 | 29.6 | 49.0 |

- `nolfmask` is what the light clip needed (45.8 to 58.6 frames per second: faster than the C parser
  instead of slower), `tilethread` gives 0.7 to 1.9 frames per second on each clip, and the two
  together are the best row of every clip.
- `stage` gave nothing that could be measured: the direct stores into write-combined memory are not
  what the parse waits for on the console.
- The md5 set (15 clips) with `-parser rav1d -parseopt tilethread,nolfmask`: 15 of 15, no error.
- `j4k40` with `all`: 39.7 ms a frame, 29.0 ms of it the parse (`cpu parse`): rav1d by itself about
  20 ms, the calls of the sink about 3.4 ms, **the block lists 4.7 ms** (the largest part of the sink),
  and about 9 ms of other work on the decode thread (set-up, memsets, recording). The parse of
  `t40x1ld` with `all` is 21.6 ms a frame, that of `a1_8b4k` 8.3 ms.
- So heavy 4K is at 25 frames per second, not yet at 30: the block lists and the calls of the sink
  are the next thing to cut (below), then frames in parallel (step 4) and the other work of the
  decode thread.

**What changed.**

| Where | The parser of a decoder | Its switches |
| --- | --- | --- |
| Rust | `Settings::parser`: `Parser::Rav1d` (default) or `Parser::Libaom` | `Settings::parser_options`: `ParserOptions::default()` has `no_lf_masks` and `tile_keeps_thread` on; `ParserOptions::NONE` has neither |
| C (`rav1g.h`) | `Rav1gSettings::parser`: `RAV1G_PARSER_RAV1D` (what `rav1g_settings_default` writes, and what every value but `RAV1G_PARSER_LIBAOM` selects) or `RAV1G_PARSER_LIBAOM` | `Rav1gSettings::parser_options`: `RAV1G_PARSER_OPTIONS_DEFAULT` (what `rav1g_settings_default` writes: `_NO_LF_MASKS` and `_TILE_KEEPS_THREAD`, `_GPU_CDEF_LISTS` and `_GPU_GRID`: 2566); 0 for none |
| `rav1g-dec`, test player | no flag or `-parser rav1d`; `-parser c` for the entropy decoder of libaom | no flag: `nolfmask,tilethread`; `-parseopt` says otherwise, per task ([test-player.md](test-player.md#switches-of-the-parser--parseopt)) |
| `rav1g-parse-check` (the oracle) | both, always (until 2026-11-14; rav1d only since) | no flag: `nolfmask,tilethread`; `-parseopt` |

How a default switch is turned off, for an A/B on the device: a `-parseopt` list that names
`nolfmask`, `tilethread`, `none` or `default` replaces the default of those two, so the parse is done
in the ways the list names and in no other; `time` only adds the timing.

| `-parseopt` | `nolfmask` | `tilethread` | Sink calls timed |
| --- | --- | --- | --- |
| no flag, `default` | on | on | |
| `time` | on | on | yes |
| `none` | | | |
| `none,time` | | | yes |
| `tilethread` | | on | |
| `nolfmask` | on | | |

These are the rows of the table above: `-parseopt none` is its `-parser rav1d`, `-parseopt
tilethread` and `-parseopt nolfmask` its two single rows, and no flag is what the md5 set was run
with.

- The two stay switches of the copy of rav1d (`ParseSettings::lf_masks`, `::tile_keeps_thread`,
  upstream's behaviour unless set; `PATCHES.md`) and are set by `ParserOptions`. `nolfmask` was meant
  to become a removal in the copy; it stays a switch until the console no longer needs the A/B.
- **`stage` is gone**: the switch, its 32 KiB and 8 KiB of staging per tile in the sink, the timer
  `sink_staged`, the bit 1 of the options (it means nothing now; the other bits kept their values) and
  the one difference the oracle accepted for it (an explicit zero inside a transform block). The word
  `all` went with it: it would now name the default.
- `-parser c` stays, and with it everything of the C parser, until step 6.
- The parse digest (`rav1g-dec -parsedigest`, `rav1g-parse-check -digest`) parses with the default
  switches; the numbers are those of before, as they have to be.

**CI**, job by job: a check that names no parser is now a check of rav1d with its default switches.

| Job, check | Before | Now |
| --- | --- | --- |
| `rust`, `rust-cross-run`: the whole set, `-capi`, cut streams, order check, memory check, `-poisonmi`, `-poisonbuf`, `-interfast`, player smoke, timing smoke, stage dumps, MEMORY lines | the C parser | rav1d, `nolfmask,tilethread`; the conformance run has to say so in its `PARSER` line |
| the same checks "once more" | with `-parser rav1d` | with `-parser c` (the run has to say "the entropy decoder of libaom") |
| the two parsers against each other (md5 of every frame, stage dumps, MEMORY lines) | default against `-parser rav1d` | `-parser c` against the default |
| the switches | `-parser rav1d -parseopt all,time` | `-parser rav1d -parseopt none,time`: rav1d as upstream schedules it, which no other run has any more |
| `rust-equal` (the C++ decoder of branch `cpp`) | against the default run, its dumps and MEMORY lines | against the run, the dumps and the MEMORY lines of `-parser c`: the same parser on both sides, records byte for byte |
| cut streams (`cut_tile_check.py`) | `--parser rav1d` asked for rav1d's words | `--parser` defaults to rav1d; `--parser c` for libaom's words; the tasks always carry `-parser`, and the log has to name that parser |
| player smoke (`player_smoke.py`) | `Parser:` line checked with `-parser rav1d` | checked always: rav1d and `nolfmask tilethread` without a flag, libaom with `-parser c`, `none` with `-parseopt none` |
| `parse-check` | no switch; `-parseopt all` | the default switches; `-parseopt none`; one thread and four each |
| `parse-digest` | | unchanged: the same lines from three builds |
| paired timing (`parser_timing.py`) | `-parser c`, `-parser rav1d`, `all` | `-parser c`, `-parser rav1d` (default switches), `none`, `time`, and each switch alone on the 2160p stream |
| the packages of the test player | `-parser rav1d` on a task line | rav1d without a flag; import tables unchanged (rav1d was already linked) |

**The slow state of the console: the state every timing has to be taken in.** About 10 to 15 seconds
after the last controller input the console drops into a slower state, and stays there: the CPU is
about 25 % slower, the memory bandwidth of the CPU is 4 to 6 times lower, the GPU is not affected. No
interface lets an application hold the fast state, so playback runs in the slow one from its first
quarter of a minute to its end. A timing run that starts right after its launch is partly in the fast
state and says more than the device gives; a run for a number that counts has a warm-up task in
front of it, so that all of it is in the slow state. In that state memory traffic of the CPU is what
is expensive: bytes the CPU does not write or fetch count for more than instructions it does not
run. (The tables above were taken without this rule; their ratios stand, the numbers of single runs
may be high.)

**The clears of a slot leave the decode thread.** A second measurement on the console, the same
package and flags with rav1d and `-parseopt all`, all runs in the slow state, on `d2`: a 300-frame
cut, from 15 s, of the open stream `AV1/DVB-DASH/D_2.mp4` of the Netflix Open Content set (3840x2160,
10-bit HDR, 50 frames per second, about 46 Mbps, one tile a frame; 90 to 123 KB a frame, where
`j4k40` has 77 KB). Two runs each:

| | Clears on the decode thread | `-asyncclear` |
| --- | ---: | ---: |
| Frames per second out | 29.24, 29.29 | 33.54, 33.91 |
| Parse, mean | 24.5 ms a frame | 27.3 to 27.6 ms |
| Memsets on the decode thread | 7.5 to 7.6 ms a frame | none |
| `async_clear` on the completion thread | | 4.2 to 4.3 ms |

- 15 % more frames per second, and the md5 matched. The C parser on the same clip: 21.0 frames per
  second. (A first pair of runs had 38.5 frames per second for `-asyncclear`: that run was partly in
  the fast state.)
- The parse is about 3 ms slower with it: the clears now run next to the parse, on another thread,
  and take memory bandwidth from it. 7.5 MB cleared in 7.5 ms is 1 GB a second: the clears are bound
  by memory, not by the processor. What is not cleared at all costs neither thread anything
  ([below](#block-lists-and-clears-less-memory-traffic)).
- The GPU is busy about 30 % of the time on this clip, so a slot is back, cleared, long before the
  decode thread asks for one. When `-asyncclear` was first timed (2026-11-11, two slots, the GPU as
  the limit) the decode thread waited for the slot as long as it had cleared before, and the flag
  gave nothing ([test-player.md](test-player.md#pipeline-slots-and-clears--slots--gpuclear--cpuclear--syncclear)).
- **So the clears on the completion thread are the default** of the library
  (`rav1g::switches::set_async_clear`, `rav1g_set_async_clear`: on unless turned off), of `rav1g-dec`
  and of the test player. `-syncclear` puts them back on the decode thread, for the A/B and as the
  path of before; `-asyncclear` is still accepted and names the default. (Since package 0.2.146.0
  the default clears nothing, and the clears on the completion thread are `-cpuclear`:
  [No clears by the CPU](#no-clears-by-the-cpu).) In CI every run that does
  not say `-syncclear` now has the clears on the completion thread (the whole set with both parsers,
  the cut streams, the order check, the memory check, the stage dumps, which `rust-equal` holds
  against the C++ decoder, whose clears are on the decode thread); the other side has the whole set
  once more in both Windows-decoder jobs, the memory check once more, and a task of the player
  smoke.
- What `d2` says about what is left: at 50 frames per second it needs 20 ms a frame. Its mean parse
  is 24.5 ms, and every 24th frame is a large hidden frame whose parse takes up to about 195 ms, on
  one tile, which no tile thread can split. Frames in parallel (step 4) are the lever for it.

**The memory check** (`memory_check.py`). Its expected numbers do not change. What it holds is the
video memory after every release (0 bytes with both parsers), the growth of the private bytes of
the process from iteration to iteration, and the decisions of the budget guard; the device buffers of
a decoder do not depend on its parser (the MEMORY lines of the two are equal: 470.7 MiB for the
2160p 8-bit decoder, 166.9 MiB for 1080p 10-bit with `-lowmem`, 58.9 MiB for 720p 8-bit, as before).
What differs is host memory while a decoder exists: rav1d's parse state next to the C parser's, which
a decoder still allocates. Run 43475533217, the program of the cross build, eight iterations, private
bytes of the process in MiB (lowest to highest of the eight, and the mean):

| Task, when | `-parser c` | `-parser rav1d` |
| --- | ---: | ---: |
| 2160p 8-bit, decoded | 651 to 834, 798 | 659 to 848, 806 |
| 2160p 8-bit, released | 373 to 511, 461 | 371 to 520, 485 |
| decoder of the 4K 10-bit size, decoded | 835 to 1026, 949 | 842 to 1025, 940 |
| decoder of the 4K 10-bit size, released | 192 to 298, 279 | 195 to 306, 284 |
| 1080p 10-bit, three slots, decoded | 444 to 499, 486 | 452 to 504, 491 |
| 1080p 10-bit `-lowmem`, decoded | 448 to 505, 486 | 454 to 512, 492 |
| 720p 8-bit, decoded | 461 to 502, 485 | 476 to 509, 491 |

So 5 to 8 MiB more while a 1080p or 2160p decoder is in use, inside the run-to-run spread of WARP
(tolerances: 40 MiB of growth, 96 MiB after a release), and the lowest level after a release, which
is the number that repeats, is the same (192 against 195 MiB). The check now runs with rav1d by
default and once more with `-parser c`; the tolerances are as they were.

### Block lists and clears: less memory traffic

2026-11-13, behind the console's numbers above: of the 29.0 ms a frame of `j4k40` takes to parse, 4.7
ms were the block lists and 3.4 ms the other calls of the sink.

**What the block lists are.** For every block the host counts the prediction blocks it needs into
the lists the prediction stages run over (`av1_mi_push_block`, `crates/rav1g/src/host/blocks.rs`):
inter blocks by type and size, intra transform blocks by their wavefront iteration (one more than
the highest iteration of the neighbours they read, kept in a grid with an entry per 4x4 unit) and
size. The entropy decoder of libaom calls it for every record of a tile when the tile is parsed, and
the sink did the same: one pass over the records at the end of each tile.

**What made them 4.7 ms.** `j4k40` has 13,000 blocks a frame: 360 ns a block on the console, 105 ns
on the development machine (1.4 ms a frame). That is 3.4 times as long, like the other calls of the
sink (3.5 times), where rav1d by itself takes 1.6 times as long there: what the two have in common
is that they move memory, which is what the console is slow at
([the slow state](#console-after-step-3-rav1d-is-the-default)). Three things were found:

1. *The pass read a frame's records cold.* By the end of a tile the records (2.9 MB a frame of
   `j4k40`), their units of the grid and the neighbours the lists look at have left the cache. The
   pass fetched them again and wrote each record once more (its index into the list of block
   indexes), so every record went to memory twice.
2. *The lists of the wavefront iterations were cleared 5.2 MB at a time.* The setup of a tile clears
   the lists of its first 272 iterations. When a block reached iteration 257 the function cleared
   all the lists the tile can ever have: 5.2 MB for a 4K frame with one tile, of which the frame then
   uses a few thousand counters. That happens in 97 of 300 frames of `j4k40` (8 of `t40x1ld`, 3 of
   `a1_8b4k`, the key frame of the `d2` cut): 1.7 MB a frame on average, inside the timer of the block
   lists, and all of it in the frames that are heavy anyway.
3. *Inside the function the intra part is the larger one*: with it left out (an experiment, not a
   mode) the lists of `j4k40` take 0.67 instead of 1.48 ms on the development machine, those of
   `t40x1ld` 0.21 instead of 0.57. It reads and writes the wavefront grid along rows and columns for
   every transform block. Not changed here; see what is open.

**What changed.**

- **The lists are counted superblock by superblock**, when the superblock is parsed and its records
  and its part of the grid are in the cache (`Sink::count_lists`, from the sink's `superblock`). The
  function is called for the same records in the same order with the same block context, and it
  reads only what is parsed by then (the block's record, records above it and to its left through
  the grid, wavefront entries of blocks before it), so the lists are the same. `-parseopt latelists`
  (`ParserOptions::late_lists`, `RAV1G_PARSER_OPTION_LATE_LISTS`) counts them at the end of the
  tile as before, for the A/B.
- **The lists of the wavefront iterations are cleared as the wavefront gets there**: those of 1,024
  more iterations (40 KiB) when a block reaches an iteration whose lists are not cleared yet
  (`clear_iteration_lists` of `blocks.rs`). Everything that reads the lists reads those of the
  iterations a tile has reached and one counter more. With both parsers: the function is the host's.
- **The mode info grid of a slot is no longer cleared for a frame of the size of the frames before
  it on the slot** (`rav1g_setup_frame_begin`; a decoder with rav1d's parse). The parse writes the
  unit of every 4x4 of the frame, so what the frame before left inside the frame is overwritten
  before anything reads it: the sink reads a unit behind its block, the block lists read units of
  blocks that are parsed, the stages run when the parse is through, and a frame whose parse fails is
  not submitted. Outside the frame the grid has to be null, and is: it was cleared when the slot first
  had a frame of this width, height and row length, and only such frames were parsed into it since
  (the slot remembers them; a frame of another size clears as before). That is 4.2 MB of the 7.5 MB
  a 4K frame cleared, on whichever thread does the clears. `-parseopt cleargrid`
  (`ParserOptions::clear_grid`, `RAV1G_PARSER_OPTION_CLEAR_GRID`) clears for every frame as before.
- **The timer of the block lists** (`sink_lists`, "cpu parse: block lists") is taken with the
  processor's time stamp counter around the lists of a superblock, two readings a superblock, in
  every timing run with rav1d's parse; it means the same with `latelists`.
- **The other calls of the sink were looked at and left.** Their profile on the development machine
  (`j4k40`): 28 % of the call for a block is the stores of its pointer into the grid, 12 % the clear
  of its record, the rest the fields of the record. Both are the first writes into memory the stages
  read: the record's four cache lines and the grid's units have to be written once, and a record
  filled without the clear would touch the same lines. No bytes to save there in this layout.

Memory the CPU no longer moves, for a 4K frame:

| What | Before | Now |
| --- | --- | --- |
| Clears of a slot: the mode info grid and the wavefront grid | 7.5 MB | 3.5 MB (the wavefront grid) |
| Clear of the iteration lists, in a frame whose wavefront passes 256 iterations | 5.2 MB (`j4k40`: 1.7 MB a frame on average) | 40 KiB for every 1,024 iterations |
| Records fetched again for the lists, and written back a second time | all of the frame's (`j4k40`: 2.9 MB) | none |

**What is the same, and the one thing that is not.** Every buffer a stage reads holds the bytes it
held: the oracle (`rav1g-parse-check`: both parsers, every buffer over its whole size) is equal on
the conformance set and on the local 4K clips with the lists counted either way, one thread and
four; the stage dumps of the default, of `-parseopt latelists` and of `-parseopt none,latelists,time`
are equal byte for byte, mode info records included (CI holds the last against the default), and
equal to those of `-parser c` in what the two parsers have equal; the frames are those of the
references, and of the build before on the local 4K clips (`j4k40`, `fg4k_300`, `t12x1`,
`a1_8b4k_300`, 40 frames each). Not the same: the block map behind the lists of the iterations a
frame has reached now holds what an earlier frame counted there instead of zero. Nothing reads it,
and no stage dump has it.

**Measured on the development machine**, whose memory is fast, so that it shows the instructions and
little of the traffic (`rav1g-parse-check -time`, one thread, the block lists in ms a frame, two runs
each):

| Clip | Before | The list clears in steps, lists at the end of a tile (`latelists`) | Lists by superblock (default) |
| --- | ---: | ---: | ---: |
| `j4k40` | 1.377, 1.390 | 1.316, 1.317 | 1.250, 1.221 |
| `t40x1ld` | 0.512, 0.509 | 0.497, 0.497 | 0.482, 0.471 |
| `d2` (the cut of CI, 30 temporal units) | 0.947, 0.949 | 0.919, 0.917 | 0.849, 0.844 |

With another process streaming through memory next to the parse, the lists by superblock were 19 %
faster than at the end of a tile on `j4k40` (1.71 against 2.11 ms) where they are 5 to 7 % faster
without: the less cache and bandwidth the parse has, the more the order counts. Under wine the
clears of the `d2` cut are 3.5 MB a frame instead of 7.5 MB, on the decode thread (`-syncclear`) and
on the completion thread alike, and 7.5 MB again with `cleargrid`.

**Measured on CI** (run 43517057205 on `4d02423`, all 17 jobs green; before: run 43504802601 on
`ef044fa`). Two kinds of machine, and they do not say the same.

The Linux runner, parse and sink without a GPU (`rav1g-parse-check -time`, one thread, the best of
three; the block lists and, with `time`, the other calls of the sink, in ms a frame). Its caches hold
a frame and nothing competes for its memory:

| Stream | Lists before | Lists at the end of a tile (`latelists`) | Lists by superblock (default) | Other calls of the sink |
| --- | ---: | ---: | ---: | ---: |
| `nf-dvbdash-d2-10b-2160p` (new) | | 0.574, 0.541 | 0.583, 0.583 | 1.07, 1.06 |
| `nf-dvbdash-a1-8b-2160p` | 0.325 | 0.252, 0.260 | 0.304, 0.301 | 0.57, 0.55 |
| `nf-chimera-10b-1080p` | 0.225 | 0.224, 0.224 | 0.233, 0.232 | 0.28, 0.28 |

- The clear of the iteration lists in steps is the 0.325 to 0.256 ms of the 8-bit 4K stream (its key
  frame cleared 5.2 MB; 23 frames).
- Counting by superblock costs about 0.05 ms a 4K frame here, whatever the stream: the list code is
  entered 2,040 times a frame instead of once, cold each time, and with a frame's records still in
  the cache at the end of the tile it has nothing to win.

The Windows runner, the whole decoder on WARP, which rasterises on the same processors and competes
for cache and memory (`parser_timing.py`: the variants in turns on one runner, three rounds, one
parser thread; ms a frame, the mean and the range of the rounds' means):

| Stream | `sink_lists`, at the end of a tile (`latelists`) | `sink_lists`, by superblock (default) | `entropy_sum`, default | `entropy_sum`, `-parser c` |
| --- | ---: | ---: | ---: | ---: |
| `nf-dvbdash-d2-10b-2160p` | 1.183 (0.735 to 1.919) | 0.727 (0.709 to 0.755) | 20.19 | 36.85 |
| `nf-dvbdash-a1-8b-2160p` | 0.270 (0.257 to 0.281) | 0.250 (0.233 to 0.262) | 5.86 | 10.10 |
| `nf-chimera-10b-1080p` | 0.478 (0.404 to 0.515) | 0.316 (0.304 to 0.340) | 4.76 | 7.34 |
| `nf-sparks-10b-1080p` | 0.185 (0.155 to 0.223) | 0.151 (0.149 to 0.155) | 2.84 | 4.45 |
| `nf-dvbdash-d2-10b-2160p`, four threads, two rounds | 0.730 | 0.698 | 19.89 | 37.86 |
| `syn-tiles-10b-1080p` (8 tiles), four threads | 0.226 | 0.236 | 4.41 | 7.09 |

- Where the parse shares cache and memory with something else, the lists by superblock take 7 to 39 %
  less than the pass at the end of the tile, and vary less from round to round (the pass ranges from
  0.74 to 1.92 ms on the 10-bit 4K stream, the lists by superblock from 0.71 to 0.76). That is the
  console's situation more than the Linux runner's is, and its slow state more still.
- Against the run before (another runner, on which the calls of the sink, which did not change, are 5
  to 12 % slower): `sink_lists` 0.369 to 0.316 ms on `nf-chimera-10b-1080p`, 0.172 to 0.151 on
  `nf-sparks-10b-1080p`, 0.234 to 0.250 on the 8-bit 4K stream.
- With `time` the other calls of the sink are 1.56 ms a frame of the 10-bit 4K stream on this runner,
  1.14 ms of the 8-bit one.
- The 10-bit 4K stream: rav1d's parse takes 0.55 of the C parser's time (20.2 against 36.8 ms a
  frame), the widest gap of the set.
- What the stream costs CI: a decode of its 30 temporal units takes 11 s on WARP. The `rust` job
  went from 43.6 to 50.5 minutes (with it in seven runs of the whole set and 20 timed decodes),
  `parse-check` from 2.6 to 3.7 minutes. (The `rust` job was split and the timed decodes taken off
  the push on 2026-11-13: [warp-decoder.md](warp-decoder.md#the-jobs-of-a-push).)
- The memory check is as before with all of it: the video memory after every release is 0, the device
  buffers are those of before (497.1 MiB in use for the 2160p 8-bit decoder, 657.9 for the decoder of
  the 4K 10-bit size), the lowest private bytes after a release 195 MiB (193 before); with
  `-syncclear` and with `-parser c` the same.

**For the console**, all in the slow state, `-gputime`, the same clip in one launch:

```text
-parseopt latelists,cleargrid
-parseopt latelists
-parseopt cleargrid
(no -parseopt)
```

The first line is the package before this change in everything but the clear of the iteration lists.
To read: `cpu parse: block lists` (the lists; with `latelists` the pass at the end of the tile),
`cpu entropy/tile decode, thread sum` (the parse with everything in it), `cpu clears, completion
thread` and its MB a frame (7.5 with `cleargrid`, 3.5 without), and the frames per second.

**Console.** Package 0.2.141.0, the four lines above on `d2` and `j4k40`: slow state (the warm-up
task first), `-gputime`, 300 frames, two rounds. A cell has the value of round 1 and of round 2.

| | `latelists,cleargrid` (old) | `latelists` | `cleargrid` | default |
| --- | --- | --- | --- | --- |
| `d2`, frames per second | 33.33 / 33.46 | 33.74 / 34.07 | 34.64 / 34.70 | 34.95 / 34.63 |
| `j4k40`, frames per second | 28.16 / 28.18 | 28.53 / 28.63 | 28.86 / 28.83 | 28.93 / 28.96 |
| block lists, ms a frame, `j4k40` | 4.09 | 4.08 / 4.02 | 3.21 / 3.19 | 3.24 / 3.24 |
| block lists, ms a frame, `d2` | 1.67 | 1.61 / 1.62 | 1.18 / 1.17 | 1.18 / 1.20 |

- The clears on the completion thread: 7.5 MB a frame in about 4.2 ms with `cleargrid`, 3.5 MB in
  about 2.2 ms without.
- The decode thread: 33.3 ms a frame of `j4k40`, 27.0 ms of `d2`.
- The md5 set: 15 of 15 with the defaults.
- The defaults are the best of the four on the console. The lists by superblock win there (3.2
  against 4.1 ms a frame of `j4k40`, 1.2 against 1.6 of `d2`), which they do not on the Linux runner
  (0.05 ms a 4K frame more than the pass at the end of the tile). Both defaults stay.

**The 10-bit 4K stream of CI.** `nf-dvbdash-d2-10b-2160p.ivf`: 30 temporal units from the key frame
at 15 s of the open stream `d2` is a cut of (`testing/conformance/streams.txt`): the key frame (1.6
MB), two frames of 1.0 and 1.3 MB that are decoded and shown later, inter frames of 3 to 150 KB, and
every other temporal unit a `show_existing_frame`. It is in the conformance set (253 streams), in
the oracle, and it leads the paired timing of the parsers and the timing of the sink, in front of the
8-bit `a1` stream.

**Open after this.**

- *The wavefront grid* is what is left of the clears (3.5 MB a 4K frame, set to "no iteration") and
  of the list time (the intra part). `gen_pred_blocks.hlsl` reads one entry of it per intra
  transform block, the one at the block's bottom right; all the others are the host's own notes. A
  host that kept the iterations along the row above and the column to the left in two small arrays
  would write that one entry and clear nothing. What it has to get right: the corner above and to the
  left, which neither array holds; the luma under a chroma-from-luma block, which is read as an
  area; blocks that are not intra, whose place has to read as "no iteration". Clearing the grid only
  around the intra blocks of a frame is the smaller step, but its regions are shared by the threads
  of two tiles. Not done here; done in [No clears by the CPU](#no-clears-by-the-cpu).
- *The lists on a thread of their own*, behind the parse by a superblock row, would take them off
  the parse thread of a frame with one tile. Step 4 gives the parse of two frames two threads, lists
  included, so it comes first.
- *Frames as values (step 4)*: counting by superblock keeps its state in the tile (how many of its
  records are counted), as before; `av1_mi_push_block` still finds the frame through "the current
  frame" of the decoder (`curr_frame_data`: the wavefront grids, the warp flags of the references),
  and the kept grid is a property of the slot. Both have to become the frame's when frames are values.
- *The calls of the sink*: 3.4 ms a frame of `j4k40` on the console, first writes into the mode info
  pool and the grid (above). Fewer bytes there would mean another layout for the stages.

### No clears by the CPU

2026-11-13, behind the console's numbers of [Block lists and clears](#block-lists-and-clears-less-memory-traffic):
with the defaults of package 0.2.141.0 the completion thread still cleared 3.5 MB for every 4K frame,
in about 2.2 ms, all of it the wavefront grid; and when the clears first went to that thread the
parse of `d2` got 3 ms a frame slower (24.5 to 27.4 ms), because the clears and the parse share the
memory bandwidth the [slow state](#console-after-step-3-rav1d-is-the-default) leaves the processor.
The parse is what a frame waits for (33.3 ms of the decode thread for `j4k40`, 27.0 for `d2`), the
GPU is busy about 30 % of the time. So: no thread of the CPU clears anything of a slot for a frame.
(Since 0.9.0-alpha.7 the wavefront grid itself is gone:
[memory.md](memory.md#a-slot-without-the-wavefront-grid). What follows is the record of 2026-11-13, when
the host still wrote the entries the shader read of it.)

**What was cleared.** Two grids of a pipeline slot, for every frame (`rav1g_setup_frame_begin`,
`crates/rav1g/src/host/frame.rs`): the mode info grid, a pointer per 4x4 unit, which has been kept
from frame to frame since the section above, and the wavefront grid of intra prediction
(`gen_intra_inter_grid`): an iteration number per 4x4 unit of luma and of chroma, set to "no
iteration" (-1). 3,673,300 bytes for a 3840x2160 frame.

**What the wavefront grid is for.** Intra prediction runs on the GPU as a wavefront: a transform block
is predicted in the iteration behind the highest one of the neighbours it reads, and the host
decides the iterations while it counts the block lists (`av1_mi_push_block`,
`crates/rav1g/src/host/blocks.rs`). It wrote the iteration of a transform block along the block's
right and bottom edge in the grid, and a later block read the units along the row above it and the
column to its left from there. The clear is what made every other unit read as "no iteration": the
units of inter and palette blocks, and units that are not decoded yet. The GPU reads the grid too,
but one entry per transform block (`gen_pred_blocks.hlsl`: the block's own iteration, to find its
list), an entry the host has just written.

**Removed: the wavefront at the edges of the tiles.** What a block reads of the grid is never far
from the border of what its tile has decoded: units in the row right above the block and in the
column right to its left. So a tile now keeps that border and nothing else (`WaveEdges`, a struct per
tile and plane):

| Kept | Entries | Holds |
| --- | --- | --- |
| `above`, `above_end` | one per column of the plane | the iteration at the lowest decoded unit of the column; the row below the last transform block of the wavefront there |
| `rows`: left | 32, one per row of a superblock row | the iteration at the rightmost decoded unit of the row |
| `rows`: corner | 32 | the iteration at the unit above that one: above and to the left of the block that comes next in the row |
| `left_end` | 32 | the column right of the last transform block of the wavefront in the row |

- Every block is entered there when its lists are counted: a transform block of an intra block with
  its iteration (`WavePlane::commit`), an inter or palette block with "no iteration"
  (`WavePlane::pass`). The blocks of a tile come in an order in which a block is behind every block
  above it and every block to its left, so the entry of a column is the unit right above the next
  block of that column, and the entry of a row the unit right to the left of the next block of that
  row.
- A transform block reads the corner, the row above over its width and the column to its left over
  its height, which are decoded whenever it may read them, and takes them from the three arrays
  (`wavefront_iteration_edges`). A block predicted from luma (CFL) also waits for the luma under it:
  that of the block itself, which was just counted, and for a block under 8x8 that of the blocks to
  its left and above it, which is at the edges before the block's own luma is entered.
- **Units further to the right and further down.** A block may also read above and to the right of
  it, and below and to the left, where `has_top_right` and `has_bottom_left` of libaom say that
  these units are decoded. For an inter-intra block the host asks them with the size of the block's
  residual transform and predicts the block whole, so they can name units that are not decoded yet;
  the cleared grid answered "no iteration" there. The edges answer the same: a transform block
  leaves a mark of where it ends in its columns and rows, and such a unit counts only if the mark
  says that the last transform block there ends right at the block that asks. The mark has the
  number of the frame in it (the frames of a slot are counted), so one an earlier frame left never
  passes for one of this frame, and one of an earlier superblock row or of a block further up names
  another row or column. A block without an iteration writes no mark: where a mark is asked about
  its units, the mark does not fit or the entry holds the block's "no iteration" by now.
  **So the edges are not cleared either**: an entry that is read was written by the frame that
  reads it.
- One more thing of the old function that the new one has to repeat to give the same lists: a
  chroma transform block outside the frame (the chroma loop has no clip at the frame's edge) has
  counts below zero and reads nothing, not even the corner. (Until 0.9.0-alpha.9: the chroma loops
  of the host and of `gen_pred_blocks.hlsl` end at the frame's edge now, as `transform_block` of AV1
  5.11.35 does, and no count is below zero.)
- **Idle.** Most blocks of most frames are inter blocks with no intra block near them, and entering
  their "no iteration" is all the edges would cost them. So a tile keeps its edges only while it
  has transform blocks of the wavefront near (`WaveEdges::idle`): it starts idle, and it goes idle
  again at the start of a superblock row when the row before had none. A block reads units of its
  own superblock row and of the one above, so while the tile is idle every unit a block can read is
  "no iteration", and nothing is entered. The first intra block behind that wakes the tile: the
  edges are set to what they would hold by then, "no iteration" in every column of the tile and in
  every row (6 KB for a 4K frame with one tile, once per stretch of the frame that has intra
  blocks), and are kept from there on.
- Of the grid the host now writes the one entry per transform block that the shader reads. The
  grid is not cleared: what the shader reads of it, the frame has written.
- Memory: the rows above are 12 bytes a column (4 KB of iterations and 8 KB of marks for the luma
  of a 4K frame, half of that for chroma, per row of tiles: 17,856 bytes), the rest 1,072 bytes a
  tile. They belong to the slot, grow to what its largest frame needs and are allocated from the
  heap of the process (`WaveStore`), not from the host pool: the buffers of a decoder and the MEMORY
  lines are those of before. A frame for which the process has no memory for them keeps the
  wavefront in the grid.

**Moved: the clear by the GPU (`-gpuclear`).** The other way to take a clear off the CPU, built as a
switch: the wavefront stays in the grid, and the last commands of the frame's command list clear the
grids of its slot (`record_slot_clears`): `fill_buffer.hlsl`, the shader that clears the residuals,
over the bytes the frame's setup cleared, behind the output copy, which is the last thing of a frame
that reads anything of the slot. (The output pass itself is untouched: copy and film grain are one
pass as before.) The command list is through before the frame's fence signals, the slot goes back to
its pool on that fence, so the next frame of the slot finds the grids as its own clear would leave
them. The rule about sizes of the clears on the completion thread holds unchanged: what is cleared
behind a frame is what the frame cleared, and a frame of another size clears for itself.

- *The heap.* The grids are `HostRW` buffers: a custom heap in the memory pool L0 with the page
  property write-back, in the state `GENERIC_READ`. D3D12 fixes the state of a buffer only in an
  upload or a readback heap; a buffer of a custom heap can be in any state, if it was created with
  the flag for it. The coefficient buffer has been such a buffer from the start (a custom heap,
  write-combined, written by the CPU and zeroed by the IDCT shaders). For `-gpuclear` the two grids
  are created with `ALLOW_UNORDERED_ACCESS`, and the clear moves them to `UNORDERED_ACCESS` and
  back. Only a decoder that is created while the mode is set has such grids, so **a decoder without
  the flag creates nothing a package before did not create**; in a decoder created without it the
  mode is the clears on the completion thread.
- *Does the CPU see what the GPU wrote?* The host reads and writes the grids through the mapping
  it has had since the creation, made with an empty read range. On an adapter with one memory for
  both and coherent caches (`CacheCoherentUMA`: WARP, and what the console reports) that is the
  same memory and the caches agree, so it does; Bale measured the other direction there (the GPU
  reading what the CPU wrote through a cached mapping). On an adapter without it the mapping would
  have to be made again with the range to read. **Not checked on the console**: a run with
  `-gpuclear -md5_frame_check` says it, since a grid the CPU sees stale gives wrong iterations.
- With `-gpuclear` the mode info grid is cleared by the GPU as well where it is cleared at all
  (`-parser c`, `-parseopt cleargrid`).

**The switch.** One setting with four values; the three that are not the default keep the wavefront
in the grid, which is the path of every package so far:

| | Rust (`rav1g::switches::set_clears`) | C (`rav1g_set_clears`) | `rav1g-dec`, test player |
| --- | --- | --- | --- |
| The wavefront at the edges of the tiles, nothing cleared (default) | `Clears::NotNeeded` | `RAV1G_CLEARS_NOT_NEEDED` | no flag |
| The grid, cleared by the frame's command list | `Clears::Gpu` | `RAV1G_CLEARS_GPU` | `-gpuclear` |
| The grid, cleared by the completion thread (default of 0.2.140 to 0.2.144) | `Clears::CompletionThread` | `RAV1G_CLEARS_COMPLETION_THREAD` | `-cpuclear` (`-asyncclear`) |
| The grid, cleared by the decode thread (default up to 0.2.139) | `Clears::DecodeThread` | `RAV1G_CLEARS_DECODE_THREAD` | `-syncclear` |

It is a switch of the process like the one before it (`av1_set_clears` of `dx/av1_perf.h`), read by
every frame at its setup and set while no frame is in flight; `RAV1G_CLEARS_GPU` has to be set
before the decoder is created. `set_async_clear` / `rav1g_set_async_clear` stay as its older form
(true: the default; false: the decode thread). The test player creates a decoder of its own for a
task with `-gpuclear`.

**What each cleared buffer does now**, for a 3840x2160 frame with one tile:

| Buffer | Up to 0.2.144, default | Now, default | `-gpuclear` | `-cpuclear` | `-syncclear` |
| --- | --- | --- | --- | --- | --- |
| Wavefront grid, 3,673,300 bytes | cleared by the completion thread | **not cleared, not needed** | cleared by the GPU | completion thread | decode thread |
| Mode info grid, 4,177,920 bytes, rav1d's parse | kept, not cleared | kept, not cleared | kept | kept | kept |
| Mode info grid with `-parser c` or `-parseopt cleargrid` | completion thread | completion thread | cleared by the GPU | completion thread | decode thread |
| The edges of the wavefront (new) | | not cleared | | | |
| Counters of a tile's block lists and the tile's descriptor, 12,368 bytes a tile | tile thread | tile thread | tile thread | tile thread | tile thread |
| Lists of the wavefront iterations past the first 272, 40 KiB per 1,024 iterations | tile thread | tile thread | tile thread | tile thread | tile thread |
| Coefficients | zeroed by the IDCT shaders as they are read | the same | | | |

So without a flag the CPU clears 12,368 bytes a tile and frame (272 of the tile's descriptor and
12,096 of counters, which its tile thread counts the block lists in right after), and for a frame
whose wavefront is long 40 KiB more per 1,024 iterations: 0.3 % of the 3.5 MB. These counters are
the tile thread's own working memory, read and written by it as soon as they are cleared, so a
clear by the GPU would only make the thread fetch them; they are left where they are. They do not
shrink with the tile: a 1080p frame with eight tiles has 98,944 bytes of them.

**What is the same.** The iteration of every transform block, and with it every list.

- The oracle (`rav1g-parse-check`) has both ways (`-wave edges`, the default; `-wave grid`) and a
  mode that holds one against the other: `-wave check` keeps the wavefront in the grid for the
  entropy decoder of libaom and at the edges for rav1d. The block lists and the block maps are then
  equal only if every transform block of the frame gets the same iteration either way, and every
  entry of the grid the edges' side wrote has to be the grid's. The edges start as a pattern that no
  iteration has, so an entry that is read without having been written in its frame shows as a
  block in the tile's last iteration. Equal on the conformance set, with one thread and with four,
  with the lists counted at the end of a tile, on the local synthetic streams (lossless,
  monochrome, screen content, 128x128 superblocks with tiles, reference scaling, superres) and on
  300 frames each of `j4k40` (4.29 million transform blocks) and `t40x1ld` (1.63 million). That is
  where the special cases above were found: the inter-intra blocks in the first inter frame of the
  first vector, the chroma blocks outside the frame in a lossless stream.
- Under wine (the decoder on lavapipe, the 244 vectors of AOM): the frames are those of the
  references with the default, with `-gpuclear`, `-cpuclear` and `-syncclear`; with `-parser c` and
  `-parser c -gpuclear`; with `-poisonbuf` and `-poisonbuf -gpuclear -parseopt cleargrid`; with four
  threads, and with four threads, three slots and `-gpuclear`; through `rav1g.h` with and without
  `-gpuclear`. CI has the same on WARP, on the whole set.
- The stage dumps of `-cpuclear` (the grid) are equal to those of the default (the edges) byte for
  byte, the lists of the prediction blocks among them; CI holds them against each other
  (`rust-parsers-equal`).

**`-poisonbuf` and `-poisonmi`.** The grids start as 0xA5 bytes with `-poisonbuf`, as before. With
the default nothing clears the wavefront grid behind that, so an entry the shader reads without the
host having written it is a number no list has, not a "no iteration" a clear left there: the flag
now tests more of this grid than it did. The edges are filled with the byte again for every frame
(like the constants of the stages, whose memory is also used again from frame to frame): an entry
that is read unwritten is then "no iteration" where the block there has one, which is a block
predicted too early, and a mark that names no decoded unit. With `-gpuclear` the fill of the
creation is what the first frame of a slot clears on the decode thread, as with the other two
flags; from then on the grid holds what the GPU's clear left, and a clear that did not reach a byte
the next frame reads would show as that frame's iterations. The mode info pool of `-poisonmi` is
not touched by any of this.

**Measured on the development machine** (`rav1g-parse-check -time`, one thread, the block lists in ms a
frame, two runs each; the machine's memory is fast, so this is instructions, not traffic):

| Clip | The wavefront in the grid (`-wave grid`) | At the edges (default) |
| --- | ---: | ---: |
| `j4k40` | 1.424, 1.423, 1.446 | 1.466, 1.505, 1.472 |
| `t40x1ld` | 0.554, 0.547, 0.537 | 0.486, 0.505, 0.499 |
| `d2` (the cut of CI, 30 temporal units) | 0.908, 0.921, 0.903 | 1.017, 1.021, 1.021 |

- A transform block costs less at the edges than in the grid (`t40x1ld`). What costs is that a
  block without an iteration enters its border while its tile is not idle, where with the grid it
  did nothing: about 12 ns a block here, and `d2` has 13,000 blocks a frame, nearly all of them
  inter blocks, with an intra block somewhere in most superblock rows (without the idle state its
  lists are 1.07 to 1.10 ms). So where memory is fast the lists are 0.04 to 0.11 ms a frame slower
  on two of the three clips and 0.05 faster on the third, and the clear they replace is small too
  (0.17 ms for the 3.5 MB under wine on this machine).
- The console is the other way round: the clear is 2.2 ms a frame there and takes bandwidth from
  the parse, and the lists by the grid read and write memory that is not in the cache, which the
  edges do not. Its `cpu parse: block lists` line and its frames per second decide; `-gpuclear`
  is the way without the border writes, if they should cost more there than the grid does.
- A variant in which a block without an iteration writes only its corners, and every read is held
  against a mark instead, is as exact and slower where a frame has many intra blocks (`j4k40` 1.66
  to 1.71 ms, `t40x1ld` 0.58 to 0.60): not taken.

**Measured under wine** (the decoder on lavapipe; bytes cleared for a frame of the 30 temporal unit
cut of `d2`, from the frame lines of the timing run, `testing/conformance/clears_check.py`):

| Way | CPU, decode and tile threads | CPU, completion thread | GPU |
| --- | ---: | ---: | ---: |
| no flag | 12,368 | 0 | 0 |
| `-gpuclear` | 12,368 | 0 | 3,673,300 |
| `-cpuclear` (the default of 0.2.144) | 12,368 | 3,673,300 | 0 |
| `-syncclear` | 3,685,668 | 0 | 0 |
| `-parseopt cleargrid` | 12,368 | 4,177,920 | 0 |
| `-gpuclear -parseopt cleargrid` | 12,368 | 0 | 7,851,220 |
| `-parser c` | 12,368 | 4,177,920 | 0 |
| `-gpuclear -parser c` | 12,368 | 0 | 7,851,220 |

These are the frames from the third on. The first frame of each of the two slots clears on the
decode thread, whatever the way (first use: 4.2 MB of the mode info grid without a flag, 7.9 MB
of both grids with one of the three). The clear of 3.5 MB is a stage of 0.92 ms on lavapipe, a
software rasteriser (1.0 % of what the stages of a frame take there); what it is on a GPU is the
console's `gpu slot_clear` line.

**CI.** A job of its own, `rust-clears`, next to `rust-switches` (which keeps the `-syncclear` run of
the whole set):
`clears_check.py` on the 2160p stream and on the stream with eight tiles (the table above as a
check: without a flag no byte on the completion thread or the GPU and less than 64 KiB a tile on
the tile threads; with `-gpuclear` every frame's command list clears, with the stage in it;
`-cpuclear` clears the same bytes on the completion thread; `-syncclear` on the decode thread;
both grids with `-parser c` and `-parseopt cleargrid`); the whole set and the memory check with
`-gpuclear`; the whole set and the stage dumps with `-cpuclear`; a
part of the set with `-gpuclear -parser c` and with `-gpuclear -poisonbuf -parseopt cleargrid -slots
3 -t 4`. `rust-cross-run` decodes the whole set with `-gpuclear` with the program of the Linux
build, the player smoke test has a task with each flag, and `parse-check` runs `-wave check` with
one thread and with four and `-wave grid` once.

Run 43558835990 on `310b510`, all jobs green, 16.4 minutes for the push (`rust-clears` 7.9 minutes;
run 43556652825 on `6ecd347` before it, the same without the idle state, 16.4 minutes):

- **Who clears what**, the 2160p stream on WARP: the bytes of the table above, frame by frame
  (12,368 on the tile threads without a flag and nothing else; 3,673,300 on the GPU with
  `-gpuclear`, in every frame's command list; the same on the completion thread with `-cpuclear`;
  7,851,220 on the GPU with `-gpuclear -parseopt cleargrid` and with `-gpuclear -parser c`). The
  stream with eight tiles: 98,944 bytes on the tile threads without a flag, 1,226,100 on the GPU
  with `-gpuclear`.
- **What the clear takes** on that runner, whose memory is fast: the stage `slot_clear` 0.40 ms a
  frame for the 3.5 MB (0.2 % of the stages of a frame on WARP, which rasterises on the CPU) and
  1.08 ms for 7.9 MB; the completion thread 0.09 ms for the 3.5 MB, the decode thread 0.09 ms.
- **The lists either way**: `rav1g-parse-check -wave check` equal on 254 of 254 streams with one
  thread and with four (2.0 million transform blocks), `-wave grid` equal; the stage dumps of
  `-cpuclear` equal to those of the default byte for byte; the dumps, the frames and the MEMORY
  lines of `-parser c` equal to those of the C++ decoder as before (`rust-equal`).
- **The lists' time on the Linux runner** (`rav1g-parse-check -time`, one thread, the best of three,
  two runs; ms a frame), the grid and then the edges: `nf-dvbdash-d2-10b-2160p` 0.861, 0.844 and
  0.961, 0.956; `nf-dvbdash-a1-8b-2160p` 0.448, 0.445 and 0.517, 0.503; `nf-chimera-10b-1080p`
  0.320, 0.316 and 0.409, 0.409. As on the development machine: where memory is fast and nothing
  competes for it, the edges cost 0.06 to 0.11 ms a frame of instructions more than the grid. On
  WARP, with four threads and the rasteriser next to the parse, `cpu parse: block lists` of the
  2160p stream is 0.66 ms without a flag, 0.58 with `-gpuclear`, 0.67 with `-cpuclear` and 0.60
  with `-syncclear`: single runs, which do not tell the ways apart.
- **The memory check with `-gpuclear`**: 40 decoders, every frame as its reference; the video memory
  after a release 0 bytes above the start; the floor of the private bytes at most 13.3 MiB above
  that of the fourth iteration (tolerance 40); the device buffers those of before (470.7 MiB for
  the 2160p 8-bit decoder, 166.9 MiB for 1080p 10-bit with `-lowmem`, 58.9 MiB for 720p 8-bit).

**The packages.** 0.2.148.0 (and `.2`, MSVC) of run 43558835990 is the one this section describes.
0.2.146.0 and 0.2.147.0 (runs 43554948108 and 43556652825) have the same without the idle state;
in the first of the two runs a check of CI still asked the log for the old default and failed,
with every decode passing.

**For the console**, all in the slow state (the warm-up task first), `-gputime`, the same clip in
one launch:

```text
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -cpuclear
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -gpuclear
-i /streams/<clip>.ivf -t 6 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -syncclear
```

The first line is package 0.2.144.0. To read: `cleared per frame, bytes` (3.5 MB on the completion
thread in the first line, on the GPU in the third, on the decode thread in the fourth; a few KB on
the tile threads in the second), `cpu clears, completion thread`, `gpu clears, end of the command
list` and the stage `gpu slot_clear` (what the clear costs the GPU), `cpu parse: block lists` (the
lists, where the edges are), `cpu entropy/tile decode, thread sum` (the parse with everything in
it, which the clears of the first line take bandwidth from), `cpu decode thread, setup to submit`,
and the frames per second. The md5 of every frame with each, in launches of their own
([test-player.md](test-player.md#same-output-md5-of-every-frame-3)): the line without a flag and
the line with `-gpuclear` are the two the console has not run, and `-gpuclear` is the one that
says whether its processor sees what its GPU wrote into the grids.

**For step 4** (frames in parallel, frames as values, slots per frame; done:
[Step 4](#step-4-frames-in-parallel)).

- The edges are the frame's: memory of its slot, a stamp per frame of the slot, pointers a tile
  gets at its setup. Two frames in parse on two slots share nothing of it. When a frame becomes a
  value, `WaveStore` and the stamp go with the slot it holds, as the kept mode info grid does.
- The default has no state between two frames of a slot for the wavefront any more: no "clean"
  mark, no size to match. The marks stay for the three flags and for the mode info grid of
  `-parser c`, until step 6 removes that parser.
- The clear by the GPU is ordered by the frame's own fence and touches only the frame's slot, so
  it holds with frames in parallel as it is. It is the path to take if step 4 or 5 brings a buffer
  that does need a clear per frame: `record_slot_clears` is a list of (buffer, bytes, value).
- The switch is read from a static of the process at the setup of a frame
  (`frame::clears_mode`), like the shader switches; `av1_mi_push_block` still finds the frame
  through "the current frame" of the decoder, as noted above.

**Open.**

- The console: the four lines above, and the md5 set with the default and with `-gpuclear`.
- The counters of a tile's block lists (12,368 bytes a tile and frame) and the lists of long
  wavefronts are what the CPU still clears. Both are counters the tile thread uses at once.
- The intra part of the block lists now works in the cache; what it costs on the console is
  the `cpu parse: block lists` line of the run above.

### Colour description and HDR metadata

2026-11-13. Not a step of the plan: the interface reported the size and the bit depth of a stream
and nothing about its colour, and an application that shows the frames needs it
([color.md](color.md)). Both parsers now pass on the colour description of the sequence header and
the two HDR metadata OBUs, and the output is the bytes it was.

- **rav1d** had all of it: `parse_seq_hdr` reads `color_config`, and the metadata OBUs of the
  types `HDR_CLL` and `HDR_MDCV` are kept in the context and attached to every picture, which the
  cut of step 1 left alone. What the sink was not given is now given
  (`third_party/rav1d/PATCHES.md`): the three code points of a sequence header as numbers
  (`ParseColorCodes`; the header has them as enums in which a reserved value is "unspecified"), and
  with a frame and with a shown slot the HDR metadata upstream gives the picture
  (`ParseHdrMetadata`). 27 lines more in the diff against upstream; nothing of the reading changes.
- **The host** (`rav1d_host.rs`) writes the description into the sequence parameters of its
  `AV1_COMMON` and the metadata into a new member of it, where the C parser has them too; the
  output image of a frame takes both from there (`copy_output`), and the completion thread hands
  them to the application with the frame. No stage reads any of it.
- **The C parser** read the two OBUs and dropped the values; it keeps them now, with
  `color_description_present_flag`, and forgets them at a sequence header that differs from the one
  before, which is rav1d's rule.
- **Which frames an OBU goes with** is rav1d's rule (`color.md`, "Which frames the HDR metadata goes
  with"): from the OBU on, until another of its kind or a new sequence; a `show_existing_frame` has
  what holds when it is shown.
- **For step 4** (frames in parallel): the description and the metadata of a frame are read from
  the `AV1_COMMON` of "the frame in parse" when its output image is taken, like everything else of
  the frame header. They become the frame's with the rest. (They have: the output image of a frame
  takes them from the frame's copy of the header.)

CI: job `colour` holds what `rav1g-dec` prints for every stream against FFmpeg's `trace_headers`
and `ffprobe` with libdav1d, with both parsers and through both interfaces; the set has an HDR10
stream for it (`syn-hdr10-10b-1080p.ivf`, the 254th).

### Step 4: frames in parallel

2026-11-14. Done: a decoder can have more than one frame in parse. Its frames are values, they are
recorded and submitted in decode order by a thread of the decoder, and the host counts their
references. The decoder of one frame in parse is the code it was, and still what a decoder is unless
it is asked or sized for more.

**Why.** The console on package 0.2.148.0, in its slow state: `j4k40` 33.0 ms a frame on the decode
thread, 27.3 of it the parse, the GPU busy 18.8 ms: 29.3 frames per second. `d2` 27.0 ms, 25.1 of it
the parse, the GPU busy 9.5 ms: 34.9 frames per second for a stream of 50, with single frames that
take up to 195 ms to parse. The GPU has room; one thread of parse is the limit. With two frames in
parse the parse of the frames behind a large one overlaps it, and setup and recording are no longer on
a thread that parses.

**The settings.**

| Where | Threads that parse | Frames in parse | Slots |
| --- | --- | --- | --- |
| Rust | `Settings::threads` | `Settings::frames_in_parse` | `Settings::frame_slots` |
| C (`rav1g.h`) | `Rav1gSettings::threads` | `Rav1gSettings::frames_in_parse` (at most `RAV1G_FRAMES_IN_PARSE_MAX`, 4) | `Rav1gSettings::frame_slots` |
| `rav1g-dec`, test player | `-t <n>` (1 without the flag) | `-parseframes <n>` (1 without the flag) | `-slots <n>` (2 without the flag; with `-parseframes` and no `-slots`: the library's) |
| What was created | `Decoder::configuration()`, `rav1g_decoder_configuration`; the `CONFIGURATION` line of `rav1g-dec`, `MEMORY decoder created` and `Frames in parse:` of the player |

0 is the default of each, and what `Settings::default()` and `rav1g_settings_default` have, by the
frame size the decoder is created for ([How many threads](#how-many-threads)):

| Decoder created for | Threads | Frames in parse | Slots |
| --- | ---: | ---: | ---: |
| up to 2560x1440 | 1 | 1 | 2 |
| above (4K) | 2 | 2, when the slots fit | 4, or 2 with one frame in parse |

(Since [step 5](#step-5-the-pools) a decoder has one slot more than frames in parse: 3 at 4K, 646.5
MiB, which fits 1 GiB. The rest of this section is step 4 as it was.)

- Frames in parse are never more than the threads (rav1d's rule); the default is 1 where the
  application has fixed the threads at 1 or the slots at 2.
- A frame in parse holds a pipeline slot, so a decoder with `F` frames in parse has `F + 2` slots by
  default, at most 4: `F` for the parse and two for the frames on the GPU.
- **The budget guard decides.** Four slots of a 4K 10-bit decoder are 916.6 MiB of device buffers,
  which an application with 1 GiB does not have. So at the creation the decoder asks the application's
  callback (`memory_available`) for the decoder with the slots of its frames in parse first; if that
  does not fit with the margin, it is created with one frame in parse and the slots of that, and says
  so: `MEMORY frames in parse: 2 by default for 3840x2160, with 2 threads and 4 pipeline slots: the
  device buffers of that decoder, 916.6 MiB, and the margin of 48.0 MiB do not fit the 775.5 MiB the
  application has left for the decoder (asked for 300 ms). The decoder is created with 1 frame in
  parse and 2 slots instead`. Asking for frames in parse never fails a creation that works without.
  Without a callback nothing is checked, as before.
- The memory query (`Settings::memory_requirements`, `rav1g_memory_requirements`) answers for the
  decoder that is asked for; `configuration()` has the device buffers of the one that was created.

**The design.**

*Frames as values* (`crates/rav1g/src/host/rav1d_frames.rs`, and the functions that end in `_value`
in `rav1d_host.rs`). When the parse of a frame begins (`frame_begin`, on the thread of the decode
call, frames in decode order) the frame gets an entry: its pipeline slot, a copy of its header as the
stages read it, memory for what its tiles write besides the buffers of the slot (the loop restoration
units), its timers, and a reference on its own frame description and on those of its seven
references. The reference slots it refreshes hold it from there on, so the frame behind it finds it.
The tiles of the frame are parsed by rav1d's threads with that entry. Nothing of a frame is in "the
current frame" of the decoder any more:

| Was "the frame of the decoder" | Now |
| --- | --- |
| `Av1Core::curr_frame_data` in the setup of a frame, in the tiles' setup, the second share, the palette | the functions of `frame.rs` take the slot (`setup_frame_begin`, `setup_frame_coefs`, `setup_frame_end`, `setup_tile`, `second_mode_info`, `second_coefs`, `write_palette`, `release_frame`); the entry points of the entropy decoder call them with `curr_frame_data`, which a decoder with one frame in parse still has |
| `av1_mi_push_block` found the slot through the decoder | through the tile: `av1_tile_data::frame_data` (the wavefront edges and the warp flags of the references are the slot's) |
| the sink kept one frame's state and one `AV1Decoder` (1.2 MB) for the block lists | a place for every frame that may be in parse (`Sink::with_frames`), each with an `AV1_COMMON` (72 KB); every call of the host carries the frame's number |
| the header structs the host fills (`fill_header`) | still one, which goes from frame to frame in decode order, so that a field a frame does not write holds what the frame before left, as with one frame in parse; a frame takes its copy (88 KB) when it is set up, and the tiles and the recording read the copy |
| the loop restoration units in host memory of the decoder | memory of the frame's entry |
| the timers of "the" frame (`Av1Core::perf_cur`) | the entry's; a thread that works for a frame names the frame's timers (`perf::frame_timers`) |
| the counters of the inter breakdown | the slot's |
| the kept mode info grid, the wavefront edges and their stamp | were the slot's already, and go with the frame's slot |
| the shared back buffers were described at the setup | at the recording (`bind_frame_for_record`), when the frame's command list is the one that uses them |
| the clears mode | read at the setup of each frame as before; the frame keeps it in its slot |

*The ordered queue.* The entries are a queue in the order the frames began. The parse of a frame ends
on whichever thread parsed its last part, in any order; `frame_end` only marks the entry (rav1d calls
it with the lock of its queue). A thread of the decoder, the submission thread, takes the entry
at the head of the queue when it is marked, loads the frame's header, records the stages, submits the
command list and hands the frame to the completion thread: the functions the decode thread calls with
one frame in parse (`decode_frame_record`, `rav1g_decode_frame_submit`). A `show_existing_frame` is an
entry in the same queue. So the GPU gets the frames in decode order with their references complete,
and the output is in the order of the stream. Which frame of a temporal unit is output is asked when
the frame begins, while the data of the call is there.

*References counted by the host.* A frame description has a count under a lock; an entry holds its
frame and its seven references until the frame is submitted, the reference map holds its eight, and
the frame buffer goes back to the pool when the last one lets go and the frame's GPU work is done, as
before. rav1d's pictures are still not looked at.

*Slots.* A frame takes a second slot when a share is full. Frames wait for each other (a frame's
parse for the rows of its references, every frame for its turn at the submission), so a frame that
needs a slot that later frames hold would wait for ever. The rule (`Frames::gate`): a frame behind
the oldest frame in parse takes a slot only if one stays within reach of that oldest frame; the
oldest takes what it asks for. With two frames in parse and four slots this holds a frame up only
behind a frame that takes very long (the third frame behind it waits). With fewer slots than a second
frame in parse needs, the second waits for the first: any number of frames in parse works with any
number of slots.

*Errors.* With one frame in parse nothing changed ([A damaged stream](#step-3-2026-11-13)). With
more (since 2026-12-22 as with one, ["Lost frames"](#lost-frames-2026-12-22); only where the error of a
failed parse comes back is still another):

- A frame whose parse fails returns its slot and is not submitted, and its frame description gets a
  mark. **A frame that references a failed frame fails**: an entry is recorded only if its own parse
  was good and none of its references has the mark, which is known by then, because the frames before
  it in the queue are through. rav1d goes on parsing such a frame; the host does not give it to the
  GPU.
- The slots a failed frame refreshed hold a failed frame, which counts as an empty slot. A frame that
  names such a slot when it begins fails at once and leaves its own slots empty too; that is what
  becomes of them when the reference fails only later, so what a stream decodes to does not depend on
  which happened first. (With one frame in parse a frame that is refused left its slots as they were
  until 2026-12-22.) A `show_existing_frame` of a failed frame is not shown.
- The frames of a temporal unit behind a frame whose parse fails are parsed too (the failure is not
  known when they begin); with one frame in parse the rest of the unit was dropped until 2026-12-22.
- **Where the error comes back.** A decode call returns its own error (a header that cannot be read,
  a frame whose references failed, a sequence that needs another decoder), or else the oldest
  error of a frame of an earlier call, one a call; the drain returns what is left, one a call
  (`Decoder::drain` returns a result now, `rav1g_decoder_drain` a status). Frames behind the damaged
  one that do not depend on it may be out before the error is told.
- Decoding is right again from the first frame whose references are whole, as before.

*Panics.* A panic is a bug of the decoder, not a damaged stream. The decode call, or the next one, the
flush or the drain, returns `Error` ("... stopped with a panic"), and the decoder decodes nothing more. Three
places catch one: `rav1d_worker_task` (a worker thread of rav1d: the parse, the block lists and, with
one frame in parse, the recording of the frame), `rav1g_rav1d_decode` (the thread of the call: the
headers and the setup of a frame) and `Frames::run` (the submission thread). The frame the thread
worked on never ends, so no thread may go on waiting for it or for what it holds. The context of the
parser is marked broken (`rav1d_context_broken`): the thread that waits for a frame is woken and gets
an error, the other workers take no more tasks, and the sink is told (`ParseSink::broken`). The host
closes everything a thread waits in for a frame in parse (`Frames::abandon`): the queue, the pipeline
slots, the frame buffers for the setup of a frame, and the pools. The drain then ends the submission
thread before the completion thread is joined: nothing may go to the GPU behind a completion thread
that has ended.

Two limits. A panic that would pass a function with the C ABI ends the process, so a function between
the place and the catch is a Rust function or `extern "C-unwind"`. And a panic of the completion thread
is not caught: it waits for the GPU and gives back what a frame held, and little of that can fail.

The tests (`frames_check.py`): `-parseopt testpanic` (`RAV1G_PARSER_OPTION_TEST_PANIC`) makes the sink
panic in the third frame; `rav1g-dec -panictest` makes the setup, the parse or the recording of one
frame panic, the recording while the frames behind it hold every pipeline slot or while a flush waits for
the frame (the flush itself returns the error then). Up to `v0.9.0-alpha.4`
a panic of the recording or of the setup left the decode call or the release waiting for ever with more
than one frame in parse, and ended the process with one.

*The operating point.* A change (`set_operating_point`) goes to the parser with the next decode call
(`Parser::set_operating_point`) and holds from the next sequence header on, which is where libaom and
rav1d read it. With one frame in parse too.

*An application* sees three things of more than one frame in parse: a decode call returns when the
parse of its frames has begun; an error may be that of an earlier frame, or come from the drain; and
the callback for the output image (`Output::get_image`, `Rav1gOutput::get_image`) is called on a
thread of the decoder.

**rav1d.** Five changes, each in `third_party/rav1d/PATCHES.md`: the lock of the scheduler is not held
while the sink sets a frame up (upstream holds it to the end of `rav1d_submit_frame`; the setup waits
for a slot that a frame in parse gives back, whose thread needs that lock); a `show_existing_frame`
takes no frame context (upstream queues its picture behind the frame that had the context, so a
stream like `d2`, which shows a hidden frame in every other temporal unit, would never have two
frames in parse); `Parser::send` parses the data to its end without taking pictures; the panic of a
thread; the operating point. `tilethread` with more than one frame in parse keeps upstream's signal,
as the switch was written (until 2026-12-23: [The queue of the one pass](#the-queue-of-the-one-pass-2026-12-23)).

**Memory.** Device buffers of a decoder, MiB (`CONFIGURATION` lines; computed from the allocation
code as before):

| Decoder | 2 slots (1 frame in parse) | 3 slots | 4 slots (2 to 4 frames in parse) |
| --- | ---: | ---: | ---: |
| 3840x2160 10-bit | 615.7 | 766.1 | 916.6 |
| 1920x1080 10-bit | 166.9 | 207.9 | 248.8 |

Host memory of a decoder with frames in parse: eight entries with a header copy each (0.7 MiB), the
header the submission thread records from (1.2 MiB), an `AV1_COMMON` per frame in parse in the sink
(72 KB; the sink's `AV1Decoder` of 1.2 MiB is gone for every decoder), and rav1d's frame contexts.
The console (packages 0.2.150.0 and `.3`): with the default package the application has 1024 MiB and
the four-slot 4K decoder is refused (775.5 MiB left); with `hevcPlayback` the limit is 3328 MiB in
one heap that the device buffers and the output textures count against, the decoder is accepted and
the application is at 1198 MiB at the first frame. So the callback of `Windows::System::MemoryManager`
is the right input in both, and the default gives one frame in parse in 1 GiB and two under
`hevcPlayback`.

**Gates.**

- *The oracle with frames in parse* (`rav1g-parse-check -frames`, Linux): rav1d with 2, 3 and 4 frames
  in parse on 2 to 8 threads, runs of temporal units side by side, every buffer of every frame
  against the entropy decoder of libaom: 254 of 254 streams equal in all twelve runs of CI, in both
  runs, and locally on the synthetic streams and 300 frames each of the 4K clips.
- *The decoder on WARP* (run 43572104446): the whole set, 254 streams, as `expected.txt` says with
  `-parseframes 2 -t 2`, `-parseframes 3 -t 4`, `-parseframes 4 -t 8` and `-parseframes 2 -t 3 -slots
  3`; the stage dumps of the seven dump streams with two frames in parse equal to those of one, byte
  for byte; the cut streams with 2 and 3 frames in parse and through `rav1g.h`; the memory check with
  two frames in parse; what is created, the guard and the panic (`frames_check.py`: a budget of 814
  MiB gives the 2160p 10-bit stream a decoder with one frame in parse and two slots where two frames
  and four slots were asked for, and it decodes); the player's decoder code with a task of two frames
  in parse. Everything that existed is as it was, with both parsers.
- *The matrix* (`frames-matrix`, run 43573509781, started by hand on `17b5dea`): the whole set with
  every combination of 1 to 4 frames in parse and as many to 8 threads, twice each: 52 runs of 254
  streams, all as `expected.txt` says (four jobs of 26 to 34 minutes side by side). The jobs of a push
  were green in that run as well, a second time.
- *The decoder* under wine on lavapipe, the 244 vectors of AOM: the frames are those of the
  references with 2, 3 and 4 frames in parse on 2, 3, 4, 6 and 8 threads, with 2 and 3 slots (where a
  frame waits for the slot of the one before it), through `rav1g.h`, and with `-poisonbuf`: 14 runs,
  244 of 244 each. The stage dumps with 2 and with 3 frames in parse are those of one, byte for byte.
- *Cut streams* (`cut_tile_check.py --frames-in-parse`): with 2, 3 and 4 frames in parse the frames
  before the damage and from the next key frame on are right, a frame that depends on a failed one
  fails, nothing hangs, no device is lost; the same counts in every round (12 errors and 11 frames
  out on the one-tile stream followed by itself whole, 4 errors and 37 of 40 frames on the stream
  with eight tiles).
- *CI* (per push): `rust-frames` (what is created, the budget guard and the panic:
  `frames_check.py`; the whole set with `-parseframes 2 -t 2`; cut streams with 2 and 3 frames in
  parse, also through `rav1g.h`; the stage dumps with two frames in parse, which `rust-parsers-equal`
  holds against those of one byte for byte; the memory check with two frames in parse) and
  `rust-frames-threads` (the whole set with 3 frames on 4 threads, 4 on 8, and 2 on 3 with three
  slots); the player's decoder code has a task with `-parseframes 2`; `parse-check` has the oracle
  with frames in parse and the panic. Once a week and by hand (`frames_matrix`): `frames-matrix`,
  every combination of 1 to 4 frames in parse and up to 8 threads, twice.

**Timing.** The parse alone, wall time a frame of the stream (`rav1g-parse-check -time -frames`: a
sink that keeps nothing, no GPU, the best of three; ms). Two threads in every column but the first,
so that the last two columns are what frames in parse add:

| Stream | Machine | 1 thread | 2 threads, 1 frame in parse | 2 threads, 2 frames | 3 threads, 3 frames |
| --- | --- | ---: | ---: | ---: | ---: |
| `nf-dvbdash-d2-10b-2160p` | CI Linux runner, run 43567310004 | 13.81 | 14.15 | 10.81 | 10.73 |
| | CI Linux runner, run 43572104446 | 11.76 | 11.85 | 9.25 | 9.05 |
| `nf-dvbdash-a1-8b-2160p` | run 43567310004 | 4.47 | 4.72 | 4.08 | 4.07 |
| | run 43572104446 | 3.65 | 3.73 | 3.36 | 3.45 |
| `nf-chimera-10b-1080p` | run 43567310004 | 3.03 | 1.80 | 1.67 | 1.40 |
| | run 43572104446 | 2.52 | 1.46 | 1.43 | 1.20 |
| `d2` (the same cut) | development machine | 16.58 | 16.68 | 13.62 | 13.63 |
| `j4k40`, 300 frames | development machine | 12.42 | 12.50 | 8.28 | 8.99 |

- The CDF chain bounds it, as the design measured: 1.2 to 1.3 times on the `d2` cut (30 temporal
  units with three large frames at their start, and a `show_existing_frame` in every other one),
  1.5 times on `j4k40`. A third frame in parse gains nothing on the 4K streams. The 1080p stream has
  its gain from its tiles, with one frame in parse.
- The same program with the sink that writes the buffers is not a measure with more than one frame in
  parse: its host makes a frame's buffers ready (200 MB at 4K) on the thread that sends the data, which
  the decoder does not do.
- On WARP the stages run on the processors the parse runs on, so the time of a frame is the
  rasteriser's. `frames_check.py` in `rust-frames`, the 2160p 10-bit stream, ms a frame, the mean of
  two runs in turns (run 43572104446):

  | | Wall between decoded frames | Parse of a frame, wall | Parse, thread sum | Decode call |
  | --- | ---: | ---: | ---: | ---: |
  | 1 frame in parse, 2 threads | 407.3 | 31.3 | 27.5 | 392.7 |
  | 2 frames in parse, 2 threads | 409.6 | 35.8 | 29.4 | 393.8 |
  | 2 frames in parse, 3 threads | 406.8 | 33.8 | 29.7 | 390.9 |
  | 3 frames in parse, 3 threads | 410.9 | 36.3 | 30.2 | 395.9 |

  The same within what two runs differ by: the decoder waits for the rasteriser, and the parse costs
  2 ms a frame more next to another parse on a runner whose four processors are busy.
- **The console decides** ([test-player.md](test-player.md#frames-in-parse--parseframes) has the task
  lines): the md5 set with two frames in parse, the timing of one against two with one to three
  threads on `j4k40` and `d2`, and the guard's choice in 1 GiB. With two frames in parse the timer
  `cpu decode thread, setup to submit` is the time from the begin of a frame's setup to its
  submission, in which it also waits for its turn; the frames per second and `cpu entropy/tile
  decode` are the lines to read.

**Runs.** Commits `0408ba3` (rav1d and the sink with frames as values, the oracle with `-frames`) and
`3634007` (the host, the settings, the tools, CI, this section). CI run 43567310004 on `0408ba3`
(number 151) and run 43572104446 on `3634007` (number 153): all jobs green, 17.6 and 17.0 minutes for
the push; `rust-frames` 12.2 minutes, `rust-frames-threads` 7.2, `parse-check` 9 (the oracle with
frames in parse: twelve runs, 254 of 254 each). The packages of run 153: `uwp_dx12_player_0.2.153.0_x64.msix`
(default), `0.2.153.2` (MSVC) and `0.2.153.3` (`hevcPlayback`, the one for the timing with two frames
in parse: artifact `rav1g-testplayer-hevcplayback-x64-43572104446`). Run 43573509781 (number 154, by hand
with `frames_matrix`, on the docs commit behind them: the same code) has the matrix above and the same
packages as 0.2.154.x.

**Left for step 5** (the pool in place of the shares).

- The slots are what two frames in parse cost: 916.6 MiB of device buffers at 4K 10-bit, of which a
  frame uses 4 to 17 MB of its two largest shares. With the pool a frame in parse takes pieces as its
  parse proceeds, a second frame in parse costs no slot, and the default can be two frames in parse
  at 4K in 1 GiB as well. The entry of a frame is where its pieces belong.
- The gate of the slots goes with the second share: with a pool a parse that finds it empty waits
  for the GPU, which is the same kind of wait with the same rule (the oldest frame in parse first).
- The frame buffer is still bound when the parse begins; binding it at the recording (the design's
  point 3) saves a buffer per frame in parse and belongs to the pool's accounting.
- The grids of a slot (mode info grid, wavefront grid, block maps and indexes) stay per frame in
  parse; whether they can be smaller is a question of step 5 as well.
- The header structs of the entropy decoder (one that goes from frame to frame, one to record from,
  a copy per entry) go in step 6 with the C parser.

### Step 5: the pools

2026-11-14. Done: a decoder whose parser is rav1d's has no shares. The mode info records, the
coefficients and the transform block records of all frames in flight come from one buffer each, in
pieces, as the parse proceeds (`crates/rav1g/src/host/pool.rs`). A second frame in parse costs a
slot of 24.7 MiB and a frame buffer, not two slots of 150 MiB, and two frames in parse are the
default at 4K in 1 GiB. The decoder of `-parser c` is what it was, with a share for each slot, until
step 6: its `MEMORY` lines are still those of the C++ decoder.

**Memory.** Device buffers, MiB (`CONFIGURATION` lines):

| Decoder | 1 frame in parse, 2 slots | 2 frames, 3 slots | 2 to 4 frames, 4 slots |
| --- | ---: | ---: | ---: |
| 3840x2160 10-bit, step 4 | 615.7 | 766.1 (3 slots) | 916.6 |
| 3840x2160 10-bit, now | 597.6 | 646.5 | 695.3 |
| 1920x1080 10-bit, step 4 | 166.9 | 207.9 | 248.8 |
| 1920x1080 10-bit, now | 162.1 | 176.2 | 190.3 |

What the 646.5 MiB of the 4K default are: 13 frame buffers 314.2 (11 in the pool and two back
buffers), the three pools 185.2 (mode info 111.6, coefficients 61.6, transform block records 12.0),
the buffers of the stages 73.3 (residuals, sorted transform blocks, prediction and loop filter
blocks, tables), three slots 74.1. The target was the 615.7 MiB of the decoder that ran in 1 GiB so
far; the default is 30.8 MiB above it and fits with 107 MiB to spare where the guard had 801.8 MiB
left. What would close the gap is under "Left" below.

**The design.**

- *Chunks.* A pool is divided into chunks of what a 64x64 area ("cell") needs at worst: 256 mode
  info records (57 KiB), 7680 coefficients (30 KiB: a 4x4 transform block with all 16 coefficients
  takes 20 values, its count rounded up to the next multiple of four above it; four of luma and two
  of chroma an 8x8 area), 384 transform block records (6 KiB). A pool has a chunk for every cell of
  the size the decoder is created for, 2040 at 4K, so it holds the worst case of one frame, and a
  tile of `c` cells never needs more than `c` chunks. The coefficient pool has a thirty-second more
  (63 chunks at 4K): the coefficients of a transform block are not split, so the end of a piece can
  stay empty.
- *Pieces.* A tile takes a piece when it needs room: up to 16 chunks of mode info (0.9 MiB) or
  coefficients (0.5 MiB), 64 of transform block records (0.4 MiB), fewer when no such run is free,
  an eighth of a pool that is smaller than eight pieces, and never more than the cells of the tile
  that are not parsed. The sink asks for it (`SinkHost::more_mode_info`, `more_coefs`,
  `more_transform_blocks`); a tile starts with nothing. When the tile ends, the chunks of its last
  pieces that it did not write go back at once. The frame's pieces go back when its GPU work is
  done (the completion thread), or when the frame fails; a failed frame's coefficient pieces are
  cleared first, as its share was.
- *The stages.* The shaders address the three buffers by offset, as they did. The two that go
  through a tile's records have a dispatch for each run of pieces that follow each other instead of
  one for a tile: `gen_pred_blocks` over the mode info, `idct_sort_blocks` over the transform block
  records. The output pass is untouched and still one pass.
- *The wait rule.* A tile that finds no chunk free waits for the GPU to finish an older frame. With
  more than one frame in parse, the frames behind the oldest frame in parse cannot give anything
  back before that frame is submitted, so they leave it what it can still need: for every frame in
  parse the pools know a bound, `held + cells not parsed`, which starts as all its cells and only
  falls. A frame takes chunks only while, for every frame in parse in front of it, that frame's
  bound and what the frames behind that frame hold fit the pool; the oldest frame in parse takes
  whatever is free. This is the rule of step 4's slot gate (`Frames::gate`, which is gone with the
  second slot), moved to the pools. A second frame in parse therefore needs no memory of its own:
  it gets what the first one has shown it cannot need, which after a few superblocks is nearly all
  of the pool, and it waits for the first one only where that really is a worst case.
  In a pool below the worst case of a frame (the low memory parts) the frame in front is left the
  share of the pool of its cells that are not parsed, not a chunk a cell: held against a chunk a
  cell, the second frame waited until the first was half parsed ([memory.md](memory.md#the-wait-of-the-second-frame-in-parse-in-a-pool-at-half-candidate-2)).
  Since then the mode info pool at half is the default for a decoder above 1920x1088: 1020 chunks and
  537.6 MiB of device buffers at 4K (the numbers of this section are those of the pool of the worst
  case, `-lowmemparts 1`). Since 0.9.0-alpha.8 such a decoder begins with smaller pools still, and a frame
  waits only for the frames of its own set ([memory.md](memory.md#small-pools-first)).
- *A frame that does not fit* (only with a pool made smaller, `AV1_LOW_MEMORY_MODE_INFO` and
  `_COEFS`) was a decode error of that frame when it is the oldest, nothing in front of it holds a
  chunk and none is free. Now the pool grows then ([memory.md](memory.md#small-pools-first)), and the frame is an
  error only without the memory for that.
- *Slots and grids.* A slot keeps what is laid out by the position of a tile in the frame and is
  read by address: the mode info grid (4.0 MiB at 4K), the wavefront grid (4.2), the block maps
  (7.2), the block index list (6.0), CDEF and loop restoration lists (2.3), the constants (1.0):
  24.7 MiB. Nothing of that moved. No frame takes a second slot, so a decoder has one slot more
  than frames in parse by default (the two slots of one frame in parse; three for two), at most 4.
- *The frame buffer* of a frame is still taken when its parse begins. Binding it at the recording
  would let the pool of frame buffers stay at 10 for two frames in parse on three slots (the count
  that never waits is 8 for the references, one for each frame on the GPU beyond the first that
  still holds a reference the map has dropped, and one for the frame being recorded): 24.2 MiB at
  4K. Not done in this step: the references of a frame in parse would have to be resolved at the
  recording too, through every error path of step 4.

**The defaults.** A decoder for frames up to 2560x1440: one thread, one frame in parse, two slots.
Above: two threads, two frames in parse, three slots, and with a budget callback that says they do
not fit, one frame in parse and two slots (`MEMORY frames in parse` line; the guard never refuses
for it). `rav1g-dec` and the test player now ask for these defaults when a task has no `-t`,
`-parseframes` or `-slots` (they asked for 1, 1 and 2).

**The order of errors.** With three slots the begin of a frame can wait for a slot until a frame
in front has failed and given its slot back; the frame then fails when it begins ("A reference of
the frame has no frame buffer") before the error of that reference has been told. So a decode call
of a decoder with more than one frame in parse now returns the oldest error there is, one a call:
that of an earlier frame before its own, which a later call or the drain returns. Only a sequence
that needs another decoder is told at once. (Step 4 told a call's own error first; the cut streams
showed the difference on WARP: `cut_tile_check.py --frames-in-parse 2`.)

**A stream that exhausts a pool.** Three things in CI:

- The lossless stream of the set (`av1-1-b8-00-quantizer-00`) comes close to the worst case of its
  size: two of its frames do not fit the transform block pool together (100 % in use), so the parse
  of a frame waits for the frame on the GPU, and the frames are right. `frames_check.py --dense`
  runs it and reports the waits.
- `-parseopt poolwait` (`AV1_PARSER_OPTION_TEST_POOL_WAIT`, test only) makes every stream such a
  test: behind its first piece of a pool, a frame finds the pool empty for as long as an older
  frame holds anything of it. Tiles then wait in the middle of their parse, with pieces in hand,
  for the GPU and for the frames in parse in front. `frames_check.py` runs the 2160p and the
  1080p stream so with one, two and four frames in parse and requires waits and the reference's
  frames; `rust-frames-threads` runs the whole set so, with the library's frames in parse and with
  two.
- The unit tests of `pool.rs`: runs of chunks, the wait for the GPU, the rule, the chunks above
  the rule, the switch.

**Gates**, locally (wine on lavapipe, the 244 vectors of AOM; the oracle on Linux):

- The frames are those of the references with 1, 2, 3 and 4 frames in parse (on up to 8 threads),
  with `-parseopt poolwait` and 1, 2 and 4 frames, through `rav1g.h`, with `-poisonbuf` and two
  frames, and with `-parser c`: 244 of 244 each. The 4K cuts with one and two frames in parse.
- The stage dumps of five streams with two frames in parse, and with `poolwait`, equal those of one
  frame in parse; those of `-parser c` equal them as before (`--two-parsers`).
- The oracle (`rav1g-parse-check`, also `-frames 2` and `-threads 4`): 244 of 244.
- The `MEMORY` lines of `-parser c` are byte for byte those of the build before.
- `frames_check.py`: what is created, the guard (a budget of 670 MiB gives the 4K 10-bit stream one
  frame in parse and two slots where two and three were asked for, 710 MiB gives two and three),
  the waits, the panics.

In CI: everything above on WARP with the whole set; `memory_lines.py pools` holds the `MEMORY`
lines of the decoder with pools against those of `-parser c` (same decoder size and frame buffers,
a chunk for every cell, and with the same slots no more device memory), in place of their equality;
the memory check runs as it was (its budgets still separate the decoders: the 2160p 8-bit decoder
is refused with 300 MiB, the 720p one accepted).

**What the pools held** (wine, `MEMORY pools` lines; chunks of 2040 at 4K):

| Stream | Frames in parse | Mode info | Coefficients | Transform block records |
| --- | ---: | ---: | ---: | ---: |
| `j4k40`, 60 temporal units | 1 | 6 % | 7 % | 7 % |
| | 2 | 9 % | 10 % | 10 % |
| `d2` cut (three large frames at its start) | 1 | 19 % | 58 % | 39 % |
| | 2 | 22 % | 62 % | 42 % |

No tile waited in any of the four. The `d2` cut shows why the pools hold a worst case: its first
frames take 38 MiB of coefficients.

**On WARP** (run 43591295650). Everything of CI as it was, with the main set now on the new
defaults (the 2160p streams with two frames in parse), the whole set with two frames in parse, with
three on four threads, four on eight, two on four slots, and with `-parseopt poolwait` (the
library's frames in parse, and two): all as `expected.txt` says. `frames_check.py`: with `poolwait`
the 2160p stream waited 31 times for the GPU with one, two and four frames in parse (2 and 8 times
for a frame in front with two and four), the 1080p stream 78, 78 and 260 times; the lossless
stream waited once for the GPU by itself, with one and with two frames in parse; every frame as its
reference. The pools next to the shares of `-parser c` (`memory_lines.py pools`), device buffers
in MiB:

| Case | Slots, shares / pools | Shares | Pools | Chunks: mode info, coefficients, records |
| --- | --- | ---: | ---: | --- |
| 2160p 8-bit | 2 / 3 (the default: two frames in parse) | 470.7 | 489.3 | 2040, 2103, 2040 |
| 1080p 10-bit | 2 / 2 | 166.9 | 162.1 | 540, 556, 540 |
| 1080p 10-bit, `-slots 4` | 4 / 4 | 248.8 | 190.3 | 540, 556, 540 |
| 1080p 10-bit, `-slots 3 -lowmem` | 3 / 3 | 177.8 | 158.2 | 270, 448, 540 |
| 1080p 10-bit, `-lowmemparts 0` | 2 / 2 | 173.4 | 168.6 | 540, 556, 540 |
| 720p 8-bit | 2 / 2 | 58.9 | 56.8 | 240, 247, 240 |
| 16x16 | 2 / 2 | 4.2 | 4.2 | 4, 5, 4 |
| 352x288 8-bit | 2 / 2 | 11.9 | 11.6 | 36, 37, 36 |

The memory check is green with the budgets it had: its comments name the sizes of the decoder
with shares; with pools the 1080p 10-bit decoder of the credit sequence is 162.1 MiB (was 166.9),
the 720p one 56.8 (58.9), and the 2160p 8-bit one, which must be refused, 489.3 by default and about
452.5 (computed) with one frame in parse where the guard falls back, against budgets of 250 and 300 MiB.

**Runs.** Commits `e9a7a92` (the pools, the defaults, the tools, CI, this section) and `22f54a0`
(the order of errors). CI run 43589582666 on `e9a7a92` (number 155): all green but `rust-frames`,
whose cut stream check found the order of errors. Run 43591295650 on `22f54a0` (number 156): all
jobs green, 17.6 minutes for the push (`rust-frames` 13.8, `rust-cross-run-parsers` 13.7,
`rust-conformance` 12.8, `rust-frames-threads` 9.3 with its two runs more). The packages of run
156: `uwp_dx12_player_0.2.156.0_x64.msix` (default, the one for the console lines of
[test-player.md](test-player.md#frames-in-parse--parseframes)), `0.2.156.2` (MSVC), `0.2.156.3`
(`hevcPlayback`).

**Console.** Package 0.2.156.0 (the base 1 GiB), slow state (the warm-up task first), the owner's
app not running. The md5 set of 15 streams with the library's defaults (one launch each): 15 of 15
right. The default at 4K is accepted: 646.5 + 48 MiB against 775.0 MiB left; while decoding the app
uses about 897 of 1024 MiB. The timing lines of
[test-player.md](test-player.md#frames-in-parse--parseframes), 300 frames, fps:

| Line | `j4k40` | `d2` | `j4k40`, `hevcPlayback` | `d2`, `hevcPlayback` |
| --- | ---: | ---: | ---: | ---: |
| `-t 2 -parseframes 1` | 29.3 | 34.9 | | |
| default (2 frames in parse, 2 threads, 3 slots) | 45.7 | 48.8 | 45.6 | 49.4 |
| `-slots 4` | **19.5** | **18.8** | 49.6 | 50.9 |
| `-t 6 -parseframes 1` | 29.2 | 34.7 | | |
| `-t 6` | 44.8 | 49.0 | | |

- 4K30 holds with the pools: the default is 1.5 times real time on `j4k40` and the 50 fps `d2`
  runs at about real time, in 1 GiB.
- `-slots 4` in 1 GiB falls off a cliff. The app was at 948 of 1024 MiB while decoding, and the
  passes that read frame buffers got slower (`inter` 1.5 → 19.2 ms a frame, `ext_borders` 8x,
  `cdef` 2.4x); the decode thread waited for the GPU 96 % of the time. The same line in the
  `hevcPlayback` package (3328 MiB) is the fastest line. So the memory, not the code. The guard
  accepted it (695.3 + 48 against 772.8 MiB left): it does not count what the app adds once
  frames come out (about 120 MiB at 4K: the output queue), and its margin is too small to keep away
  from the cliff.
- The third slot against a fourth, where memory allows: 45.6 against 49.6 fps on `j4k40` (−8 %),
  49.4 against 50.9 on `d2` (−3 %); with three slots the decode thread waits for a slot 46 % of the
  time. The default keeps three slots (49 MiB less, and far from the cliff in 1 GiB).
- Six threads give nothing over two on these streams.
- Pool use on the console with two frames in parse: at most 11–13 % (`j4k40`), 51–68 % of the
  coefficient pool (`d2`); no tile waited for the GPU.

**Left** after this step (measured since: [memory.md](memory.md), `-memstats`):

- The guard: keep a margin from the cliff found above, so that it falls back instead of accepting
  a decoder that runs 2.5 times slower. Done: [the guard and the cliff](#the-guard-and-the-cliff).
- The frame buffer at the recording (above): 24.2 MiB at 4K, which brings the default to 622.3 MiB.
- The block index list of a slot (6.0 MiB at 4K, sized for the worst case, a few percent used)
  could be a fourth pool: 12 MiB with three slots, which brings the default under the 615.7 MiB.
  A block's indexes must follow each other, so a piece has to be taken for a whole block.
- The palette buffer of a slot (24.2 MiB at 4K, created on the first frame with screen content
  tools) is still one for each slot.
- Step 6: the C parser leaves, and with it the shares, the second slot and the header structs.
  Done: [Step 6](#step-6-the-c-parser-leaves).

### The guard and the cliff

2026-11-14, in front of step 6. The budget guard now wants a headroom behind the decoder and falls
back to a smaller decoder where there is none; it refuses what it refused before.

**What was wrong.** On the console in 1 GiB ([above](#step-5-the-pools)) the guard accepted the
fourth slot, 695.3 + 48 MiB against 772.8 MiB left, and the decoder ran at 19.5 fps where 49.6 are
possible. The guard's numbers were right: what the player's callback reports is already less the
output pool that does not exist yet (100.9 MiB for four 4K 10-bit images), so `left - device
buffers` is what the app has free while frames come out, 128.5 MiB for the default and 77.5 MiB for
the fourth slot, against 127 and 76 MiB measured (1024 - 897, 1024 - 948). The growth of 100 to 120
MiB between `MEMORY app after the decoder` and `30 frames out` is that pool; it was counted. What
was wrong is the threshold: 48 MiB keeps the device, not the speed. Somewhere between 128 and 77
MiB free the passes that read frame buffers get 2 to 12 times slower.

**The rule.** `AV1_MEMORY_GUARD_HEADROOM`, 100 MiB (128 MiB since [step 6](#step-6-the-c-parser-leaves), which says why), as a setting with that default
(`aom_codec_dec_cfg_t::memory_headroom`, `Settings::memory_headroom`,
`Rav1gSettings::memory_headroom`; a value below the margin is the margin). At a creation with a
budget callback:

1. The plan that is asked for and the smaller ones behind it: one slot less at a time down to two,
   with at most one frame in parse less than slots (`ParsePlan::smaller`): 4 slots, then 2 frames in
   parse on 3 slots, then 1 frame in parse on 2 slots.
2. The first whose device buffers leave the headroom of what the callback returns is the decoder
   (`first_with_headroom`); when none does, the smallest. The headroom never refuses.
3. That decoder is held against the margin of 48 MiB as before (`MEMORY budget`, `MEMORY REFUSED`).

No setting was added for the output memory an application adds later: the callback's contract
already is "what is left, less what the application is going to allocate itself", the player keeps
it, and a second place for the same number would count it twice. The headroom is what stays free
once all of that exists; the header says so.

**In 1 GiB, 3840x2160 10-bit** (775 MiB left for the decoder): the default, 646.5 MiB, leaves 128.5
and is created as asked (it needs 746.5 MiB left); `-slots 4`, 695.3 MiB, would leave 77.5 and is
created with 3 slots and 2 frames in parse (it needs 795.3); `-parseframes 1`, 597.6 MiB, leaves
177.4. The `MEMORY headroom` lines say what was compared
([test-player.md](test-player.md#the-headroom--headroom)).

**Checks.** A unit test with the two console cases (`the_headroom_keeps_the_default_and_drops_the_fourth_slot`:
775.0 MiB left keeps the default, 772.8 drops the fourth slot, and with the margin as the headroom
the fourth slot is accepted, which is what 0.2.156 did). `frames_check.py` (job `rust-frames`) with
fixed budgets on the 2160p 10-bit stream: the default in a budget of its size and the headroom (2
frames, 3 slots), with 2 MiB less (1 frame, 2 slots), `-slots 4` and four frames in parse in the
budget of the default (3 slots, 2 frames), `-slots 4` in its own budget (4 slots), a budget where
nothing leaves the headroom (the smallest decoder, created), and `-headroom 48`; every task has to
decode. The memory check is unchanged: its 2160p decoder is refused for the margin, as before.

**What an application sees.** Nothing, unless it asks for more slots or frames in parse than leave
the headroom: then `rav1g_decoder_configuration` reports fewer. `Rav1gSettings` has a new field behind
`memory_available_context`; an application that fills the settings with `rav1g_settings_default`
is recompiled with the header and changes nothing.

### Step 6: the C parser leaves

2026-11-14. Done: the decoder has no parser but rav1d's parse pass, and compiles no C of `libav1`.
The entropy decoder of libaom is still in the tree, as a reference: for the oracle of step 2, and
(at the pin of branch `cpp`) in the C++ decoder CI holds every frame against.

**What left the decoder.**

- *The parser choice.* `Parser::Libaom` and `Settings::parser`, `RAV1G_PARSER_LIBAOM` and
  `RAV1G_PARSER_RAV1D`, `aom_codec_dec_cfg_t::parser`, `rav1g-dec -parser` and the player's
  `-parser` (a task line with it is an error now, also with `rav1d`).
- *The C.* `rav1g-sys` compiled 71 files of `libav1` and three of its own into the decoder
  (`rav1g_c.lib`, `rav1g_c_speed.lib`). For a Windows target it now compiles one: the shader table.
  `host_entry.c` is deleted, `helpers.c` is built only where the entropy decoder is. The decoder
  links one C library, `rav1g_c.lib`.
- *The interface of the entropy decoder* between the library and its host. `Decoder` held an
  `aom_codec_ctx_t` and went through `aom_codec_dec_init`, `aom_codec_decode`, `aom_codec_control`
  and `aom_codec_destroy` of `av1_dx_iface.c`, which for a decoder with rav1d called back into Rust.
  It now creates, runs and releases the host directly (`decoder.rs`); the texts of the error kinds
  are a table of its own.
- *The shares.* A slot's share of the mode info buffer and of the coefficient buffer, the second
  slot a frame took for a second share (`get_sec_data`, `second_mode_info`, `second_coefs`,
  `av1_setup_sec_data`, `av1_setup_ext_coef_buffer`), the worst-case coefficient layout of a frame
  with very small tiles, a slot's own buffer of transform block records, and the branches of the
  stages for a decoder without pools. Every decoder has the pools of step 5.
- *The entry points of `dx/av1_core.h`* that only the entropy decoder called
  (`av1_setup_frame` and `av1_decode_frame_gpu` of `host_entry.c`, `av1_setup_macroblockd`,
  `av1_intra_palette`, `av1_setup_context_buffers`, `av1_show_frame`, `av1_allocate_pbi`,
  `get_output_frame`). The ones the host of the sink calls too are plain functions of the crate; of
  all of them only `av1_mi_push_block` is still exported, for the sink.
- *The entropy decoder's memory in the host pool*: its decoder struct and buffer pool (1.2 MB), the
  above contexts, the motion vector buffer of a frame and, for every frame buffer, its motion
  vectors and segment map, and the 32 KB of the codec interface. The host pool of a 3840x2160
  10-bit decoder with three slots is 1.8 MiB (it was 21.0 MiB); what is left in it is the tiles'
  cursors of the slots and the loop restoration units.

**The headroom of the guard is 128 MiB** (it was 100 for one run, [above](#the-guard-and-the-cliff)).
The entropy decoder's memory was in what the application had used when the guard asked: the
console measured 775.0 MiB left for the default decoder, and with 19.2 MiB less in the host pool
that is about 794. A fourth slot (695.3 MiB) would then leave about 97 MiB, 3 MiB under a headroom
of 100: a decision that depends on the launch, for a decoder that leaves less than anything that
has been measured at full speed (128.5 MiB ran at 45.7 fps, 77.5 at 19.5; nothing in between is
known). So the headroom is the least that is known to be enough. The default now leaves about 148
MiB and is created with 20 MiB to spare (it needs 774.5 MiB left, and would also have been created
with the 775.0 of 0.2.156); the fourth slot needs 823.3 and is 31 MiB short.

**What the host needed of libaom, in Rust.** The stages were fed by eight functions and a dozen
tables of libaom's common code, which the decoder called as C: the loop filter thresholds and levels
(`av1_loop_filter_init`, `av1_loop_filter_frame_init`), the loop restoration units
(`av1_alloc_restoration_struct`, `av1_loop_restoration_filter_frame_init`), the shears of a warp
model (`get_shear_params`), the wedge masks (`av1_init_wedge_masks`), and whether the top right and
bottom left of a transform block are decoded (`has_top_right`, `has_bottom_left`). Linking those
without the rest does not work: their files reference the pixel code of libaom (the loop filters,
the convolutions, the intra predictors), which is most of `aom_dsp` and `av1/common`, and nothing
of it runs here. So they are Rust now, statement for statement (`host/libaom.rs`, 470 lines), and
the tables (the warp filter, the wedge masters, codebooks and sign flips, the inter-intra weights,
the self-guided filter parameters, the filter intra taps, the scan orders, the edge availability
tables, the divisor table: 12,000 numbers) are read from the C sources where they are defined, as
text, by the build script of the crate (`crates/rav1g/build.rs`): one place for the numbers, the
one the reference parser is compiled from. Two more pieces of the old interface are Rust for the
same reason (`host/obu.rs`): the stream info of a temporal unit (`rav1g_peek_stream_info`: the OBU
headers and the sequence header up to its colour description) and the rule for the frame of a
temporal unit that is output (`av1_frame_is_output`).

One thing the port showed: the transform stage copied a scan of `32 * height` or `width * height`
entries for the sizes with a side of 64, from tables that have 1024 or 512: it read behind them.
The positions behind a scan are never reached (a 64-point transform has coefficients in 32), so
the output never depended on it; the Rust writes 0 there.

**What stays, and why.**

- *The headers of `libav1`.* The stages read the frame header and the block context through
  `AV1_COMMON`, `AV1Decoder` and `MACROBLOCKD`, the mode info record is `MB_MODE_INFO`, and the sink
  and the host of the sink fill such structs (`fill_header`, the 88 KB copy of a frame in parse).
  Bindgen reads them from the headers; no C is compiled for it. Structs of the host's own in their
  place (the "block context of the host's own" of step 3, and a frame header of the fields the
  stages read) are not part of this step: every stage module would change, and nothing of the
  output or of the memory depends on it but 88 KB a frame in parse.
- *`tools/rav1g-parse-check`, with libaom's parser as its reference.* It is cheap to keep and it is
  the only check that holds the parser itself, value by value, against another implementation:
  every mode info record, the grid, the block lists, the transform block records and the
  coefficients of every frame of the set. It was already a program of its own with a host of its
  own (`chost.rs`), on Linux; `rav1g-sys` builds the entropy decoder for it there as before (all of
  `c_sources.txt`), and it lost nothing but two stubs. Its block lists are counted with libaom's
  own `has_top_right` and `has_bottom_left` (it links them), the decoder's with the Rust.
- *The C++ decoder of branch `cpp` at its pin* (`cpp-reference`, `rust-equal`): the second place
  where the entropy decoder still decodes. `rust-equal` held `-parser c` against it byte for byte,
  and `rust-parsers-equal` held the default against `-parser c`; now `rust-equal` holds the default
  against the C++ decoder directly: the md5 of every frame, and the stage dumps with the mode info
  records listed, as between the two parsers before.
- *`testing/common`*: the stream readers of the test programs no longer take two functions from
  `libav1` (`obudec.c` has them), and what `tools_common.c` had of libaom's tools is cut down to
  the three functions the readers call.

**For an application** (`rav1g.h`, package 0.2.159; run 158 has no package, see Runs below):

- `Rav1gSettings::parser` is `reserved_parser`: not used, in the same place, so every field behind
  it is where it was. An application that set `parser` deletes the assignment (it chose rav1d
  already unless it wrote `RAV1G_PARSER_LIBAOM`, which no longer exists); one that filled the
  settings with `rav1g_settings_default` and left the field alone changes nothing.
- `RAV1G_PARSER_LIBAOM` and `RAV1G_PARSER_RAV1D` are gone.
- `Rav1gMemoryRequirements::host_size` is smaller.
- An application that links the static library links `rav1g.lib` and `rav1g_c.lib`;
  `rav1g_c_speed.lib` no longer exists. (Since 2026-11-19 `rav1g.lib` alone: the shader table is Rust,
  docs/rust-port.md, "No C in the library".)
- The Rust interface: `Settings::parser` and `Parser` are gone; `set_operating_point` and
  `set_output_all_layers` take effect with the next `decode`, as they did.

**Memory**, 3840x2160 10-bit (wine on lavapipe, `MEMORY decoder created` lines):

| | Before (0.2.157) | Now |
| --- | ---: | ---: |
| Device buffers, 2 frames in parse and 3 slots (the default) | 646.5 MiB | 646.5 MiB |
| Device buffers, 1 frame in parse and 2 slots | 597.6 MiB | 597.6 MiB |
| Device buffers, 4 slots | 695.3 MiB | 695.3 MiB |
| Host pool, the default (host memory, in the app's usage) | 21.0 MiB | 1.8 MiB |

The device buffers are the same: the shares went in step 5 for this decoder, and this step removed
the code of the other one. The application has 19.2 MiB more: the host pool is allocated before
the budget is asked, so it is in what the guard is told. The two items of step 5's list that would lower them are not done,
below.

**CI.** Gone: `rust-parser-c`, `parser-timing` (with its input and `parser_timing.py`), the
`-parser c` halves of `rust-clears` and of the Linux-built program's second job, the third run of
`colour`. `rust-parsers-equal` is `rust-dumps-equal` (the dumps of the other switches, of
`-cpuclear` and of two frames in parse against the default, byte for byte), `rust-cross-run-parsers`
is `rust-cross-run-switches`. Kept as they were: the md5 references of the whole set in every run,
`expected.txt`, the conformance jobs with frames, threads, clears and switches, the oracle
(`parse-check`), the parse digests of the three builds, the memory check, the cut streams, the
host checks of the shaders. `rust-equal` now needs `rust-conformance` and holds the default
against the C++ decoder (above); of the MEMORY lines it holds the pools next to the C++ decoder's
shares (`memory_lines.py pools`) in place of their equality with `-parser c`.

**Gates**, locally (wine on lavapipe, the 244 vectors of AOM; the oracle on Linux):

- The frames are those of the references: the defaults, `-parseframes 2 -t 2`, `-parseframes 4 -t
  8`, `-parseopt poolwait -parseframes 2 -t 2`, through `rav1g.h` (`-capi`), and `-poisonbuf
  -parseframes 2 -t 2`: 244 of 244 each. The 4K 10-bit cut with the defaults, with one frame in
  parse and with `-slots 4`; the 1080p stream with eight tiles; the lossless stream.
- The oracle, built with the entropy decoder as before: 244 of 244 streams equal, also with
  `-frames 2 -threads 4`.
- The unit tests: 51 (43 before): the ports of `libaom.rs` (the tables against known entries of
  the sources, a wedge mask and its complement, the shears of a model, the filter levels with
  deltas and segments, the restoration units) and of `obu.rs` (an OBU header and its errors, the
  output rule with layers and operating points, the stream info of a written sequence header).
- A build without link time optimisation links: no symbol of `libav1` is referenced.

**Left** after this step (each is a memory or a tidiness item; none changes a frame):

- The frame buffer bound at the recording (24.2 MiB at 4K; step 5's list). It did not fall out of
  this step: the references of a frame in parse would have to be resolved at the recording, through
  every error path of step 4, and the removal of the shares does not touch that.
- The block index list of a slot as a fourth pool (12 MiB at 4K with three slots). Not touched
  either: it is laid out by the position of a tile, and a block's indexes must follow each other.
- The palette buffer of a slot (24.2 MiB at 4K, on first use) is still one for each slot.
- The structs of libaom's headers that the stages read (`AV1_COMMON`, `MACROBLOCKD`), and with them
  the 88 KB header copy of a frame in parse and the bindgen of `rav1g-sys`: a frame header and a
  block context of the host's own.
- The second package of a run (`.2`, the static library linked by MSVC) differed from the default
  in what compiled the entropy decoder. There is none to compile; what is left of the difference
  is the linker. It is still built.
- P010 output (the plan's last item): [done](#p010-output).

**Console**, package 0.2.159.0 (the base 1 GiB), slow state, the owner's app not running. The md5
set on the defaults, one launch a clip, and the timing block for `j4k40` and `d2`, each block in one
launch behind a warm-up task ([test-player.md](test-player.md#console-the-task-lines)):

```text
-i /streams/<clip>.ivf -frate -1 -queue_size 4 -progress -nopresent -md5_frame_check

-i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -slots 4 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
-i /streams/<clip>.ivf -parseframes 1 -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime
```

What the guard should decide in 1 GiB for a 3840x2160 10-bit clip (the headroom is 128 MiB; about
794 MiB should be left for the decoder, the 775 of 0.2.156 and the 19 MiB the host pool no longer
takes; the `MEMORY headroom` lines and `Frame slots:` say what it did and with what numbers):

| Line | Asked for | Device buffers | Leaves, about | Created | To expect |
| --- | --- | ---: | ---: | --- | --- |
| md5, no flag | 2 frames in parse, 3 slots | 646.5 | 148 | as asked | 15 of 15 as before |
| timing, no flag | 2 frames in parse, 3 slots | 646.5 | 148 | as asked | 45 to 49 fps, as 0.2.156 |
| `-slots 4` | 2 frames in parse, 4 slots | 695.3 | 97 | **2 frames in parse, 3 slots** (646.5) | the fps of the line above, not 19.5 |
| `-parseframes 1` | 1 frame in parse, 2 slots | 597.6 | 197 | as asked | about 29 (`j4k40`) and 35 (`d2`) |

`-parseframes 1` without `-t` has the library's two threads at 4K, which is what the `-t 2
-parseframes 1` line of 0.2.156 had. To check first in the log of the default line: `MEMORY app
before the decoder` (about 19 MiB less in use than with 0.2.156) and the numbers of its `MEMORY
headroom` line. If the default should ever be given
less than 774.5 MiB (a larger output queue, another app state), the guard creates one frame in
parse and says so; that is then the `-parseframes 1` line.

**Runs.** Commits `38ef031` (the guard), `707d189` (this step) and the fix behind it (the DLL of
the default package still exported nine functions of libav1 for the player's stream readers, which
no longer exist: the `player` job of run 158 failed at that link, every other job was green). CI run
43595221480 on `38ef031` (number 157): all jobs green. Run 43599688240 on `707d189` (number 158):
all jobs green but `player`, so no package. Run 43601416014 on `39b0ca3` (number 159): all jobs
green, 18.2 minutes for the push (`rust-frames` and `rust-cross-run` 15.3, `rust-frames-threads`
12.4, `rust-switches` and `parse-check` 10.9, `rust-conformance` 10.6). On WARP: the whole set on
the defaults and in every other run as `expected.txt` says; `rust-equal`: the md5 of every frame
and the stage dumps of the decoder against the C++ decoder of the pin; `parse-check`: every stream
equal to the entropy decoder of libaom; the guard with fixed budgets on the 2160p 10-bit stream
(`frames_check.py`): the default in 775 MiB leaves 128.5 and is created, in 773 it is one frame in
parse; `-slots 4` and four frames in parse in 775 are created with three slots and two frames, in
824 with four slots; in 724 the smallest decoder is created; `-headroom 48` is the guard of before.
The packages of run 159: `uwp_dx12_player_0.2.159.0_x64.msix` (default, the one for the console
lines above; artifact `rav1g-testplayer-x64-43601416014`), `0.2.159.2` (the static library, linked
by MSVC), `0.2.159.3` (`hevcPlayback`).

**Console results** (0.2.159.0, the lines above, the owner's app stopped). The md5 set: 15 of 15.
`MEMORY app before the decoder` at the first task: 125.0 MiB (`j4k40`) and 126.8 (`d2`); the
application had 796.3 and 794.5 MiB left for the decoder, as estimated. The guard decided as the
table says:

| Line | `MEMORY headroom` | `j4k40` fps | `d2` fps | Least free while decoding, `d2` |
| --- | --- | ---: | ---: | ---: |
| no flag | 2 frames, 3 slots, leaves 149.7 / 148.0 MiB: created | 45.7 (0.2.156: 45.7) | 49.3 (48.8) | 139 MiB |
| `-slots 4` | 4 slots would leave 100.4 / 98.6 MiB: **created with 3 slots** | 45.4 (0.2.156: 19.5) | 48.8 (18.8) | 136 MiB |
| `-parseframes 1` | 1 frame, 2 slots, leaves 199.2 / 197.3 MiB: created | 29.3 (29.3) | 35.0 (34.9) | 184 MiB |

The removal of the C parser costs no speed, the cliff is gone, and the app uses about 19 MiB less.

### P010 output

The last item of the plan, 2026-11-14. [output.md](output.md) is its description for an application;
this is what was done and measured.

**What.** A second kind of output image, `Rav1gSettings::output_kind = RAV1G_OUTPUT_SEMI_PLANAR`: one
`DXGI_FORMAT_NV12` texture for an 8-bit frame, one `DXGI_FORMAT_P010` texture for a 10-bit frame (the
sample times 64), of the frame size rounded up to even, in the common state before and after. The
output pass stays one pass and writes it by one of two paths: **direct**, the film grain shader or the
copy shader storing into the two plane slices of the application's texture (`R8_UINT`/`R8G8_UINT`,
`R16_UINT`/`R16G16_UINT` views; no back buffer, no copy), for a texture with
`ALLOW_UNORDERED_ACCESS` on a device that has typed unordered access on these formats; **staged**,
the same shaders writing the layout of the texture into the back buffer and two `CopyTextureRegion`,
for every other texture and for a buffer. The staged shaders are `copy_plane_sp` and
`film_grain_filter_sp`, and the direct shaders are `copy_plane_sp_tex_v2` and `film_grain_filter_sp_tex_v2`.
Direct output uses a descriptor heap and table for the texture views. A decoder has one **output fence**,
signalled behind every command list in front of the slot's own fence; `Rav1gFrame::d3d12_fence` is
that fence now, in every kind, and `Rav1gSettings::shared_fence` creates it shareable.

**The planes kind is unchanged**: the same shaders with the same bytecode, the same commands. The
conformance set and every other job run as before.

**Padding, monochrome, other subsamplings**: [output.md](output.md#the-image) and
[what cannot be had](output.md#what-cannot-be-had).

**Checks.** `rav1g-dec -output p010 | p010-copy | p010-buffer` reads the image back and hashes the
samples as the planes are hashed, so the references are the same; job `rust-output` of CI runs the
whole set in each, the player's decoder code with `-output p010` and with `-interop` (D3D11 textures
opened in D3D12, a D3D11 context waiting on the shared fence), and three streams under GPU-based
validation. Locally (wine on lavapipe, which has neither NV12 nor P010 textures, so the staged path
into a buffer only): 244 of 244 AOM vectors with `-output p010-buffer` through both interfaces, the
two resize streams (frames of odd sizes) and the superres stream; 244 of 244 on the defaults; 52 unit
tests.

**CI.** Commits `43acd01` (the output) and `2b89477` (the copy shader with eight samples a thread;
the equality gate). Run 43622205520 on `43acd01` (number 160): every job green but `rust-equal`,
which holds the shaders of a commit to those of the C++ decoder and found the four new ones in this
commit alone (the 97 others equal, `film_grain_filter` among them); the gate now takes the names of
shaders the compared runs do not use. Run 43627226893 on `2b89477` (number 161): all jobs green,
18 minutes for the push (`rust-output` 11). On WARP, job `rust-output`:

- WARP has both formats and lets shaders write them (`OUTPUT semi-planar: NV12 textures yes, written
  by shaders yes; P010 textures yes, written by shaders yes`). With `-output p010` all 245 decoders of
  the set took the **direct** path and none the staged one: 254 of 254 streams as `expected.txt`
  says, every frame equal to its reference, every image as it has to be (low bits, padding, grey
  chroma).
- `-capi -output p010-copy -sharedfence`: 254 of 254 on the staged path, through `rav1g.h`, with the
  output fence opened through a shared handle in every task and at the value of every frame.
- `-output p010-buffer`: 254 of 254.
- The player's decoder code with `-output p010`: 6 of 6 tasks `MD5 is OK`, every frame read back from
  its texture. With **`-interop`: 6 of 6 `INTEROP is OK` and `MD5 is OK`**: the D3D11 device on WARP
  creates NV12 and P010 textures with `SHARED_NTHANDLE | SHARED` and
  `SHADER_RESOURCE | UNORDERED_ACCESS`, D3D12 opens them with `ALLOW_UNORDERED_ACCESS` (flags 0x24: also
  simultaneous access), the decoder writes them directly, D3D11 opens the fence, waits for every frame
  and reads the frame from its own texture. So the whole path works between the two APIs on one
  adapter in a desktop process; the console has to show it for its driver and for a UWP app.
- GPU-based validation on three streams with `-output p010`: the frames are right, and the debug
  layer has the 23 creation warnings of every run (initial states of buffers) and nothing about the
  texture, its views or its states.
- The cost on WARP: [output.md](output.md#cost). With film grain the pass costs what it did; without,
  the semi-planar copy shader is slower than the copy of the planes kind there (11.0 ms against 4.6
  for a 1080p 10-bit frame, direct), which may be the CPU rasterizer and may not.

The packages of run 161: `uwp_dx12_player_0.2.161.0_x64.msix` (default, the one for the console
lines; artifact `rav1g-testplayer-x64-43627226893`), `0.2.161.2` (the static library, linked by
MSVC), `0.2.161.3` (`hevcPlayback`).

**Left.**

- The console: the md5 set with `-output p010` and `-output p010-copy`, `-interop` on a 10-bit and an
  8-bit 4K clip, and the timing of the default against the semi-planar kinds.
- The semi-planar copy shader has not been tuned beyond eight samples a thread; a word-wise fast path
  for the staged kind is described in [output.md](output.md#cost) and waits for the console's numbers.
- Film grain on frames of odd size: a fault of the planes kind that was found and not touched
  ([output.md](output.md#what-cannot-be-had)); no stream of the sets has it.
- The player does not present the semi-planar kinds (its display reads one texture a plane).

**Console**: the task lines are in
[test-player.md](test-player.md#console-the-task-lines-1). What only the console can say: whether its
D3D11 driver creates NV12 and P010 textures with `D3D11_BIND_UNORDERED_ACCESS` (the direct path for a
D3D11 texture), whether the texture and the fence open across the two APIs in a UWP app, and what the
direct path saves of the output pass at 4K.

### The parse split on the console (2026-11-16)

Package 0.2.192.0, slow state, Bale stopped, `-output p010 -gputime`, 300 frames, three interleaved
rounds of each (ms a frame, means). `a`: the defaults at 4K (2 threads, 2 frames in parse, 3 slots,
low memory 35); `b`: the same with `-parseopt time`; `c`: `-t 4 -parseframes 3` (4 slots).

| Clip | Run | fps | GPU busy | Parse wall | Thread sum | of it: rav1d | sink calls | block lists | Record | Device buffers |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `d2_300` | a | 51.93 | 9.27 | 34.13 | 25.78 | | | 1.31 | 0.49 | 513.5 MiB |
| | b | 51.59 | 9.28 | 34.39 | 25.84 | 21.99 | 2.56 | 1.29 | 0.49 | |
| | c | 54.97 | 9.29 | 43.98 | 26.84 | | | 1.38 | 0.94 | 531.6 MiB |
| `j4k40` | a | 47.77 | 18.33 | 29.51 | 27.74 | | | 3.42 | 3.34 | 513.5 MiB |
| | b | 47.36 | 18.33 | 29.98 | 28.21 | 21.68 | 3.16 | 3.37 | 3.46 | |
| | c | 51.05 | 18.34 | 37.57 | 29.71 | | | 3.58 | 3.73 | 531.6 MiB |

- **rav1d's own parse is 85 % of the parse threads' time on `d2` and 77 % on `j4k40`** (22.0 and 21.7
  ms a frame; its entropy decoder runs the assembly of `msac.asm`). What rav1g adds on those threads:
  the sink's calls (the mode info records, grid and transform block records: 2.6 and 3.2 ms) and the
  block lists (1.3 and 3.4 ms), 3.9 and 6.6 ms a frame. The thread that records adds 0.5 and 3.3 ms
  (`j4k40`: the CDEF lists, read back through the grid). `-parseopt time` costs 0.3 to 0.4 fps.
- `d2` is bound by the parse (the GPU waits 9.5 ms before each frame), `j4k40` by the GPU (intra 11.5
  of 18.3 ms; the decode thread waits 10 ms a frame).
- **Four threads and three frames in parse** give 6 % (`d2`, 51.9 to 55.0 fps) and 7 % (`j4k40`, 47.8
  to 51.1) for 18.1 MiB of device buffers (a fourth slot) and 1.0 to 2.0 ms more thread time a frame.

### Records written once, and the lists of CDEF on the GPU (2026-11-16)

Behind [the split above](#the-parse-split-on-the-console-2026-11-16): the sink's calls are 2.6 and
3.2 ms a 4K frame on the console, and the thread that records spends up to 2.9 ms on the lists of
CDEF. Two changes, each first behind a word of `-parseopt` and off by default: one was slower where
it could be measured and is gone again, the other costs the GPU a pass whose time only the console
could say, and is the default since the console said it (what became of the two is at the end of
this section). The development machine is an Intel Core i7-10610U; its memory is fast, so it shows
instructions and little of the traffic.

**A mode info record written once (`-parseopt recordonce`,** a negative result: the switch was in
commits `96fee02` to `3717e5e` and is removed). The sink clears the 224 bytes of a record where it
lies in the pool and then stores the fields of the block's kind. With the switch it put the record
together by itself, from zeros, and wrote all 224 bytes to the pool once (`Sink::block_call`; the
functions of `record.rs` are inlined and none keeps the record's address, so the compiler held the
fields as values and the copy became one store a field).

- *The same bytes.* Every byte of every record, the padding included: `rav1g-parse-check` holds the
  buffers of `-parseopt none,latelists,recordonce` against the default on the 244 streams of the
  conformance set (587,790 records, one thread and four with two frames in parse) and on five 4K
  clips (6.8 million records); CI held the same while the switch was there, and the stage dumps (the
  mode info pool among them) of the run with the other side of every switch.
- *Slower, not faster.* The other calls of the sink (`rav1g-parse-check -time -parseopt time`, one
  thread, ms a frame, three rounds taken in turn):

  | Clip | Before (`42e0337`) | Now, default (cleared and filled) | `recordonce` |
  | --- | ---: | ---: | ---: |
  | `j4k40`, 200 frames | 1.429, 1.471, 1.467 | 1.462, 1.416, 1.374 | 1.694, 1.711, 1.674 |
  | `d2`, 100 frames | 1.559, 1.594, 1.519 | 1.474, 1.449, 1.442 | 1.747, 1.759, 1.757 |

  17 to 21 % more with the record written once. The default is 2 to 7 % less than before, by the
  way: the transform size tree of an inter block now fills an array of its own and not the record
  through a pointer, and the functions that fill a record are inlined.
- *Why.* A record written once has to store every field, the zeros of the fields the block's kind
  does not have too: about 60 stores, most of them of values that were kept on the stack in between,
  where the clear is 14 stores and a block's kind then writes only its own fields. And no byte of
  memory traffic
  is saved, which is what the clear looked like it cost: the clear is the first write into
  the record's four cache lines, so it is what waits for them, and every later store finds them in
  the first-level cache. Whichever store comes first pays that; the lines go to memory once either way.
  A prefetch of the lines in front of the record changed nothing, and neither did a prefetch of the
  grid lines of the next superblock.
- *Where the calls' time is.* 12,400 block calls and 13,800 transform block calls a frame of `j4k40`:
  a block call takes about 190 ticks of the time stamp counter, 40 % of it the record and 60 % the
  grid and the rest (64 bytes of each of 16 grid rows a 64x64 superblock, the rows nearly a page
  apart); a transform block call 44 ticks, a large part of it the two readings of the counter. Nothing in
  the calls is written twice or read back except the CDEF index of a 64x64 area, which the
  superblock call stores into a record that is still in the cache. What is left to save is bytes,
  not stores: a smaller record ([memory.md](memory.md), candidate 4).

**The lists of CDEF written by the GPU (`-parseopt gpucdef`,** `ParserOptions::gpu_cdef_lists`,
`RAV1G_PARSER_OPTION_GPU_CDEF_LISTS`). CDEF reads two lists besides the frame: the strength index of
every 64x64 block (`cdef_indexes`) and a skip flag for every 8x8 block (`cdef_skips`). The thread
that records the frame wrote both from the mode info, four records through the grid for every 8x8
block: 130,000 flags and half a million records of a 4K frame, read cold. With the switch a pass of
the frame's command list writes them, in front of CDEF: `cdef_lists.hlsl`, one group a 64x64 block
and one thread an 8x8 block, which loads the same grid and the same records as the loop filter's
list shaders and stores the same words at the same places (`record_cdef_lists` of `postfilter.rs`).
(CDEF has read masks of 32 blocks in place of the flags since 0.6.0-alpha.2. The flags are written for a stage
dump only, and since 0.9.0-alpha.7 a slot has the buffer for them only once such a frame was on it.)

- *What it writes.* `nhfb` by `nvfb` indexes and `skip_cols` by `skip_rows` flags in rows of
  `nhfb * 16`, as the loops of `cdef_filter_run` do, and no entry behind them: a thread outside that
  stores nothing. An entry the CPU never wrote holds what it held.
- *The buffers.* The two lists of a slot are upload buffers, which no shader can write. In a decoder
  created with the switch they are buffers in a custom heap that the CPU has a cached mapping of and a
  command list may write (as the grids of `-gpuclear`): the same sizes, counted as `HostRW` in the
  `MEMORY` lines where they were `DeviceUpload` (and are without the switch). They are in the state
  for writing around the pass only, so CDEF and the stage dump read them as before. The switch is
  read when the decoder is created; the test player makes a new decoder for a task with other
  switches.
- *The stage dump `cdef_info`* is a copy the command list makes, recorded behind the pass, so it has
  what the pass wrote; in a decoder without the switch nothing moved. The pinned C++ reference is
  the one it was (its lists are the ones of its recording thread, and `rust-equal` finds the GPU's
  equal to them), and the shader is one the reference does not have (`--candidate-only`, like the
  shaders of the semi-planar output).
- *Compilers.* `cs_5_0` with FXC (70 instructions, no group sync, nothing of Shader Model 6) and
  `cs_6_0` with DXC, default optimisation and `-Od`; the DXC job of CI runs all three bytecodes on
  the whole set.
- *The same output.* Under wine on lavapipe: the 244 streams of the conformance set with
  `-parseopt gpucdef,recordonce` and with `-parseopt gpucdef -poisonbuf`, 244 of 244 each; the md5 of
  40 frames of five 4K clips (`j4k40`, `d2_300`, `a1_8b4k_300`, `fg4k_300`, `t40x8`) equal with and
  without; the stage dumps of eight streams equal by `stage_dump.py compare`, `cdef_info` included.
  On WARP in CI: the whole set, the stage dumps of the two ways against each other and against the
  C++ decoder's, the player's decoder code.
- *Measured* under wine on lavapipe, where the GPU is a rasterizer on the same processor: 30 frames
  of each clip, the median of a frame (the means have frames in which a call of wine waits for
  hundreds of milliseconds).

  | Clip | `cpu rec_cdef_lr`, default | with `gpucdef` | `gpu cdef_lists` (lavapipe) |
  | --- | ---: | ---: | ---: |
  | `j4k40` | 1.252 ms | 0.023 ms | 1.86 ms |
  | `t40x8` | 0.906 ms | 0.023 ms | 2.10 ms |

  The three other clips have no CDEF in those frames and no pass. What the pass takes on a GPU is
  for the console to say: 2,040 groups of 64 threads, each with four loads of the grid, four of the
  records and one store.
- *The timing run* has a stage for it, `gpu cdef_lists` (`AV1_PERF_GPU_CDEF_LISTS`, the last of the
  stages; `av1_perf_frame` is 16 bytes longer). `-memstats` counts no bytes of the CPU for the lists
  of such a decoder.

**The console** (package 0.2.196, slow state, Bale stopped, `-output p010 -gputime`, 300 frames,
three rounds taken in turn; `-parseopt time` against `-parseopt time,gpucdef`, which was how the
switch was turned on while it was off by default; ms a frame, means):

| Clip | Lists by | fps (the three rounds) | Command list record | `cpu rec_cdef_lr` | `gpu cdef_lists` | GPU busy | Decode call | Decode thread blocked |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `j4k40` | the thread that records | 47.69 (47.63, 47.54, 47.88) | 3.44 | 3.00 | | 18.33 | 20.96 | 10.27 |
| | the GPU | 48.73 (48.63, 48.85, 48.71) | 0.51 | 0.026 | 0.244 | 18.57 | 20.49 | 9.23 |
| `d2_300` | the thread that records | 51.63 | | 0.002 | | | | |
| | the GPU | 51.81 | | 0.002 | | | | |

- **3.0 ms a frame leave the thread that records for 0.24 ms of the GPU**, and `j4k40` is 2.2 %
  faster in every round, though it is the clip the GPU bounds. `d2_300` has no CDEF and no pass:
  nothing changes there.
- The md5 set of 15 clips with the lists by the GPU: 15 of 15, no `MEMORY FAILED`.

**What became of the two switches** (the commit behind this result):

- **The lists of CDEF by the GPU are the default.** `gpucdef` is the third of the switches that are
  on by default (`ParserOptions::default()`, `RAV1G_PARSER_OPTIONS_DEFAULT`: 518, where it was 6;
  an application that passes the number 6 by itself keeps the lists on the thread that records). It
  is turned off like the two others, by a list that names the ways it wants:
  `-parseopt nolfmask,tilethread` is the default of before, `-parseopt none` has none of the three.
  CI's run with the other side of every switch (`-parseopt none,latelists,time`) is now the run with
  the lists by the thread that records, and its stage dumps are held against those of the default,
  `cdef_info` among them; `rust-equal` holds the default's against the C++ decoder's.

  ```text
  -i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010
  -i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010 -parseopt nolfmask,tilethread
  ```
- **`recordonce` is gone**, with its code: the sink clears a record in the pool and fills it, as
  before. It was the slower way in every round on the development machine and saves no byte of
  traffic, so there was nothing for the console to decide. What it measured stays above. Its value,
  256, is not given to another switch: like the value 1 it means nothing to the library, and the
  word is an error of the task. What stays of the change is the default's 2 to 7 % (the transform
  size tree in an array of its own, the fill inlined).

### The block lists on the GPU: a design

Not built: a plan for review, first of the block lists alone and then (2026-11-16) of the whole
path: every reader of the mode info on the CPU and what a GPU can take of it, in four steps with a
recommendation at the end. The block lists are 1.3 (`d2`) and 3.4 ms (`j4k40`) a 4K frame on the
parse threads of the console.

**What the lists are.** `av1_mi_push_block` (`blocks.rs`), called by the sink for every mode info
record in the order of the parse, does three things:

1. *It sorts the block's prediction blocks into lists.* A list is a kind and a size: 219 lists of
   inter blocks (by type, 24 sizes, and the 2x2 chroma lists), 24 of warped blocks, 36 of
   reconstruction blocks, with `-interfast` the lists by motion vector class, and 10 lists for every
   wavefront iteration of intra prediction. The counter of each list is in the tile's block map
   (`gen_block_map`).
2. *It numbers them.* A prediction block gets the value its list's counter had (`take`), which is its
   place in the list, and that number goes into the tile's index list (`gen_mi_block_indexes`), behind
   the `index_base` the function stores into the record. So the order inside a list is the order of
   the parse.
3. *It runs the wavefront of intra prediction.* A transform block gets one more than the highest
   iteration of the neighbours it reads (above, left, above right, below left, by its mode), kept at
   the edges of the tile, and written into the index list behind the block's number, where the shader finds
   it (until 0.9.0-alpha.6: into `gen_intra_inter_grid` at the one entry the shader read).
   This is the larger half of the function (0.81 of 1.48 ms on the development machine for `j4k40`),
   and it is a chain: a block's iteration needs those of the blocks before it.

**Who reads them.** The thread that records turns the counters into the starts of the lists, list by
list over the tiles (`prediction_gen_blocks`), and copies the index lists and the block maps of the
tiles into the slot's buffers. `gen_pred_blocks.hlsl`, one thread a record, sorts the block again by itself, and
writes each prediction block record at the start of its list plus its number. The prediction stages
then run a dispatch a list: the inter passes over the lists that are not empty, intra prediction a
dispatch (or two) for every iteration.

**What the CPU needs before it records**, and gets from the lists today:

- the records of `prediction_blocks` and `prediction_blocks_warp` the frame writes, for the two
  buffers that grow with the frames (`stage_buffers::for_frame`, `pred_block_counts`), and the
  entries of the index list;
- the start and the count of every list, for the inline constants and the size of its dispatch
  (`list_range`), and which lists are empty;
- the number of wavefront iterations (`intra_iters`): as many dispatches as that;
- `have_inter` of a tile, and with `-gputimedetail` the counters of the inter breakdown.

**The plan: four steps, A to D.** What follows is the whole path, not one change: what the CPU still
does with the mode info after the parse wrote it, and how far a GPU with 10 to 23 ms of room a frame
in playback can take it over. Nothing of it is built. Every shader it names has to compile as
`cs_5_0` with FXC: no step needs more than raw buffers, the shared memory of a group and
`DispatchIndirect`.

**The ceiling.** On the console the parse threads spend 25.8 (`d2`) and 28.2 ms (`j4k40`) a 4K
frame, 22.0 and 21.7 of it in rav1d's own parse, which no step here touches. What is rav1g's is the
sink's calls (2.6 and 3.2 ms with the timer's own cost in them) and the block lists (1.3 and 3.4 ms):
3.9 and 6.6 ms, 15 and 23 % of the thread time. The thread that records has 0.5 ms a frame left on
both clips since the lists of CDEF are the GPU's. `d2` is the clip the parse bounds.

**Who on the CPU still reads the mode info after the sink wrote it.** rav1d's parse reads none of it:
it has contexts of its own (above and left of the block, in the tile), and the sink only gets
calls.

| Reader | What it reads | Why | Cost |
| --- | --- | --- | --- |
| `Sink::count_lists` (`sink.rs`), a superblock at a time | every record once (position, size), and the grid for the block's place | sets the block context of `av1_mi_push_block` | in the block lists below |
| `av1_mi_push_block`, inter part (`blocks.rs`) | the block's record; through the grid the records one unit above and to the left: of a block under 8x8 for its 2x2 chroma, of a block with overlapped prediction along its two edges | sorts the prediction blocks into lists and numbers them; writes `index_base` back into the record, the counters (`gen_block_map`) and the index list | the smaller half of the block lists: 1.3 (`d2`) and 3.4 ms (`j4k40`) on the console for both halves; 0.67 of 1.48 ms for this half on the development machine (`j4k40`) |
| `av1_mi_push_block`, intra part | the block's record only; the wavefront is in the edges of the tile | the iteration of every transform block; writes the intra lists and the index list, the iteration behind the number | the larger half: 0.81 of 1.48 ms on the development machine |
| `Sink::superblock_call` | one grid entry for each 64x64 area | stores the CDEF index into the record at the area's top left | 2,040 loads and stores a 4K frame, in the cache: nothing |
| `cdef_filter_run` (`postfilter.rs`) | grid and records, four for every 8x8 block | the lists of CDEF | 3.0 ms a frame of `j4k40` on the thread that records, up to package 0.2.196; now only with `-parseopt nolfmask,tilethread` or `none` |
| `prediction_gen_blocks` (`prediction.rs`), the thread that records | the counters and the index lists of the tiles, not the mode info | the starts of the lists; copies the index lists (0.08 MiB a frame of `j4k40`, 0.15 of `d2`, before the steps of the wavefront went into them) and, since 0.9.0-alpha.7, the block maps into the slot's buffers | part of the 0.5 ms a frame that thread has left |
| The clears | | the grid is cleared when a slot first has a frame of a size, and for no frame after it (`keep_mi_grid`) | 12 KB a frame |
| Stage dumps (`mi_grid`, `mi_pool`) | nothing on the CPU: copies in the command list | | |
| Loop filter, loop restoration, palette, film grain | the loop filter's lists are the GPU's (`gen_lf_blocks`); restoration units, palette maps and grain offsets come from the sink's calls, not from the mode info | | |

What the CPU *writes* for a frame into memory the GPU reads (`-memstats`, means of 30 frames, the
default of package 0.2.197, MiB):

| Clip | All | Mode info records | Grid | Coefficients, at most | Transform block records | Block index list | Constants |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `j4k40` | 5.70 | 2.28 | 1.98 | 1.13 | 0.14 | 0.08 | 0.10 |
| `d2_300` | 8.04 | 2.77 | 1.98 | 2.83 | 0.24 | 0.15 | 0.08 |

Not in it: the counters of the lists and the entries of the wavefront grid.

**Step A: the lists of everything but intra prediction, counted and numbered by the GPU.** The parse
keeps the wavefront and the intra lists; it no longer sorts or numbers inter, warped and
reconstruction blocks, and no longer reads a neighbour's record.

- A pass in front of `gen_pred_blocks`, one group of 64 threads for 64 records in the order of the
  pool, as `gen_pred_blocks` is dispatched: each thread sorts its block as that shader does (the code
  is shared, a header of both), the group counts in shared memory how many prediction blocks of each
  list its records have, and each thread takes as its number inside the group the count of the
  records before it in the group with the same list. The group stores its counts as a row of a
  table, a row a group and a column a list, on the device only (280 lists; a frame of `j4k40` has
  12,400 records, 194 groups, 0.2 MiB; the table is sized by the frame's records, which the parse
  knows).
- A second pass adds the rows up, a thread a list down the groups of a tile, then across the tiles
  in the order of `prediction_gen_blocks` (lists outside, tiles inside): the start of every list of
  every tile, and the count. This is what the thread that records computes now.
- `gen_pred_blocks` takes a block's place as the start of its list, plus the sum of the groups
  before its group, plus its number inside the group: the same place as today, because the order of
  the pool is the order of the parse inside a tile. So `prediction_blocks` holds the same bytes, and
  the inter shaders do not change what they compute.
- *The order is a sum, never a race:* no counter that threads add to. A number is the count of the
  records in front, so it does not depend on which thread ran first.
- *The sizes.* The thread that records no longer knows the counts. For the buffers, an upper bound
  the parse can have cheaply: the prediction blocks of an inter block are bounded by its 4x4 units
  (luma, chroma, the neighbours of overlapped prediction along its two edges, 2x2 chroma), which
  the sink adds up in the block call. For the dispatches, `DispatchIndirect`: the second pass
  writes the three group counts of every list into an argument buffer, and the lists' starts and
  counts into a buffer the inter shaders read where they have inline constants now. That is the
  change that is wide: every inter shader (`inter_common.h`) and every dispatch of
  `prediction_run_all`, which then records a dispatch for every list (about 280) and not only for
  those that have blocks.
- *The check.* The stage dumps `pred_blocks` and `pred_blocks_warp` are equal to those of the C++
  reference byte for byte if the numbering is right, which is what `rust-equal` then holds on every
  stream of the set; the dump takes its count from the GPU's table (a copy of the counts in front of
  the records). One field of the records changes: `index_base` counts the entries of the index
  list in front of the block, and the list then has the intra entries alone, so the comparison of
  the mode info with the C++ decoder's (`stage_dump.py`) has to leave that field to the lists.
- *Saves:* the smaller half of the block lists if the console splits them as the development machine
  does: about 0.6 (`d2`) and 1.5 ms (`j4k40`) of the parse threads. Of the bytes, the inter entries of
  the index list (under 0.1 MiB) and the counters. On the thread that records the sums and the copy
  go and 280 dispatches come: about even, to be measured. *Costs the GPU* two passes over the records
  with about the work of `gen_blocks`: 0.3 ms as an estimate.
- *Risks:* the upper bound undoes a part of the memory work (the two buffers are 2 to 20 % of their
  worst case in a frame because the counts are exact); one more load a thread in the inter stage,
  where 4K speed must not fall; `-interfast` has lists of its own to carry through; the empty
  dispatches.

**Step B: the wavefront of intra prediction.** The iteration of a transform block is the longest
path to it through the blocks it reads. It is hard for two separate reasons.

*Finding the iterations.* Any way that finds the true longest path gives the numbers of the CPU's
chain, so the iteration of every block and every list are the same bytes;
what differs is the cost.

| Way | How | Same bytes | Verdict |
| --- | --- | --- | --- |
| Repeat until nothing changes, over the whole frame | a dispatch a round, every block takes one more than the highest of its neighbours | yes, after as many rounds as the frame has iterations (165 on average and 453 at most in `j4k40`), which is not known beforehand | no: hundreds of dispatches, and a bound that has to hold for every stream |
| One thread walks a tile in the order of the parse | the CPU's loop as it is, in a shader (a loop without a group sync is `cs_5_0`) | yes | no: one GPU thread for 50,000 transform blocks is far slower than the CPU, which takes 1 to 2 ms |
| A group a superblock, passes inside the group | the blocks of a superblock in shared memory, a fixed number of passes with a group sync (about 48 for 64x64: a level is at most a block's column plus twice its row in 4x4 units); between superblocks a dispatch for every diagonal (column plus twice the row), 126 for 3840x2160, known from the frame's size | yes | the one that can work: 126 small dispatches with a barrier each, 1 to 3 ms of the GPU by estimate; group syncs in a loop are what `intra_v2` did, and that was slower on the console |
| A formula from the position (a prefix pass) | level from column and row alone | no: the level depends on the modes and sizes of the blocks in between (which neighbours a mode reads, where a block has no above right) | no |

*Using them.* Intra prediction is a dispatch (or two) an iteration, and the lists are by iteration.
The thread that records needs the number of iterations and the count of every list before it can
record the stage, and the GPU would know them only when it has run. Three ways out, none free:

- *Read the counts back*: the frame is recorded in two parts, the lists first, and the thread that
  records waits for them. In playback the GPU is idle most of a frame and the wait is a round trip;
  when the GPU bounds the frames a second (`j4k40` in the benchmark) the small part queues behind
  the frame in front. It is a new wait in the middle of a frame.
- *Indirect dispatches up to a bound*: a dispatch for every iteration the frame could have. The
  bound is in the thousands at 4K, and the commands cost the thread that records more than the
  wavefront costs the parse.
- *An intra stage that schedules itself* (regions and passes inside a group): that is `intra_v2`,
  measured and slower.

- *Saves:* the larger half of the lists, about 0.7 (`d2`) and 1.9 ms (`j4k40`) of the parse threads
  by the same split, and the intra part of the index list (8 bytes a transform block). *Costs* 1 to 3 ms of the GPU and a read back.
- *The check* would be the stage dump `pred_blocks` again (the intra records are sorted by
  iteration), and the frames.

**Step C: the mode info grid built by the GPU.** A record has its position and its size, so a pass
can write the grid: a thread a record, which stores the record's entry at every 4x4 unit of the block
inside the frame (up to 1,024 stores for a 128x128 block), dispatched over the runs of records of the
tiles as `gen_pred_blocks` is, as the first pass of the command list. Every unit of a frame belongs
to one block, so no two threads store to one place and the order does not matter; the grid outside
the frame stays the zeros the slot was created with, as now.

- *What still reads the grid on the CPU*, and how each reader goes:
  1. the sink's CDEF index of a 64x64 area: the tile keeps the record of the block at the area's
     top left when it writes it (four pointers a superblock);
  2. `count_lists`: it has the record already and takes the grid only for the context;
  3. `av1_mi_push_block`, inter part, the neighbours one unit above and to the left. After step A it
     is gone. Without step A the function gets them from the edges of the tile, as the wavefront
     does: the record of the lowest block of every column and of the rightmost block of every row of
     the superblock row, a few KB that stay in the cache.
  So C does not need A or B: with the neighbours at the edges it stands alone.
- rav1d needs nothing of it, and the per-frame clear of the grid is gone already.
- *The check.* The stage dump `mi_grid` is taken behind the pass and compared unit by unit with the
  C++ decoder's by `rust-equal`, and with the CPU's own grid under a switch (`rust-dumps-equal`);
  `rav1g-parse-check` keeps a grid in plain memory for the comparison of the records. Every stage
  that reads the grid (`gen_pred_blocks`, `gen_lf_blocks`, `cdef_lists`) runs behind the pass and
  does not change.
- *Saves:* the stores of the grid in the block call, which are 64 bytes on each of 16 pages for a
  64x64 superblock: 60 % of a block call on the development machine (with what else is not the
  record), so about 45 % of the sink's calls, which would be 1.1 (`d2`) and 1.4 ms (`j4k40`) on the
  console; an estimate until the grid has a timer of its own. Of the bytes, 1.98 MiB a 4K frame
  whatever the frame holds: 25 % (`d2`) and 35 % (`j4k40`) of all the CPU writes for the GPU, and
  the part that is spread widest. *Costs the GPU* 518,400 stores from 12,000 threads: under 0.3 ms
  by the measure of `cdef_lists` (0.24 ms for 130,000 threads with eight loads each).
- *Risks:* small. A thread with 1,024 stores next to threads with one is uneven work, not wrong
  work; a record that crosses the frame's edge is clipped as the sink clips it; the neighbours at
  the edges are new code on the parse threads and have to give the lists of today, which the stage
  dumps hold.

**Step D: what is left after C.**

| What | Can the GPU take it | Why |
| --- | --- | --- |
| The mode info records (2.3 to 2.8 MiB a frame, the largest part then) | no | they are what the parse knows; they can only get smaller (224 bytes each: [memory.md](memory.md), candidate 4), which is bytes and not a GPU step |
| The transform block records (0.14 to 0.24 MiB; 13,800 calls a frame of `j4k40`, about a fifth of the time of the sink's calls on the development machine) | no | position, size, type and where the coefficients are come out of the entropy decoder; the GPU already sorts them |
| Dequantisation of the coefficients | in principle | rav1d multiplies every coefficient that is not zero while it reads it; the transform shaders could. It is a change of rav1d's token loop, of the record (the quantiser, the matrix) and of 20 shaders, with the rounding and the clamps to keep bit for bit: large, and inside the 22 ms that are rav1d's, so not sized here |
| The clears | nothing left | 12 KB a frame |
| The thread that records (0.5 ms) | little | constants and commands |
| Restoration units, grain offsets, palette maps | no | values of the bitstream, small |

**The steps side by side** (console, ms a 4K frame; the splits of the lists and of the sink's calls
are those of the development machine laid over the console's totals, so every saving is an estimate):

| Step | Parse threads, `d2` | Parse threads, `j4k40` | Thread that records | CPU bytes a frame | GPU time added | Shaders and dispatches | Risk |
| --- | ---: | ---: | --- | --- | --- | --- | --- |
| A, lists but intra | -0.6 | -1.5 | about even (sums and copy go, 280 dispatches come) | under 0.1 MiB and the counters | 0.3 ms | two new passes, `gen_pred_blocks`, every inter shader, indirect dispatches | high: wide, buffer bounds, the inter stage's speed |
| B, the wavefront | -0.7 | -1.9 | a wait for the GPU, or thousands of commands | the wavefront entries, the rest of the index list | 1 to 3 ms | a new pass in 126 dispatches, a read back or another intra stage | highest |
| C, the grid | -1.1 | -1.4 | none | 1.98 MiB | under 0.3 ms | one new pass; no shader changes | low |
| D, the rest | | | | | | nothing the GPU can take without rav1d's loop | |
| All of A to C | -2.4 of 25.8 | -4.8 of 28.2 | | | | | |

**Recommendation.**

1. *C first.* The largest saving on `d2`, the clip the parse bounds, the largest part of the bytes
   the CPU writes, one shader of the size of `cdef_lists`, and nothing that an existing shader reads
   changes. It is also the step whose saving is memory traffic, which is what the console is slow
   at, so the estimate is more likely low than high.
2. *A second, and only if a timer says its half is worth it.* Its saving is about that of C for
   several times the change, and its risks are in the stage that is the GPU's largest.
3. *B not now.* It needs either a wait for the GPU inside a frame or an intra stage of another kind,
   and the one that was tried was slower.
4. *After that the parse threads are rav1d's*: 22 of 23 ms.

**The first step**, small and to be timed by the console on its own:

- *Two timers* under `-parseopt time`, no change of what is decoded: the stores of the grid inside
  the sink's calls, and the intra part of the block lists. They turn the two splits this plan
  borrows from the development machine into the console's numbers, and say whether C is 1 ms and
  whether A is worth its width.
- Then *C behind a switch* of `-parseopt` (off by default until the console has timed it, as
  `gpucdef` was): the pass, the neighbours of the block lists at the edges of the tile, the CDEF
  index from a kept record, and the sink's grid stores left out. One package, two task lines, and the
  lines to read are `cpu parse: sink calls`, the new GPU stage and the frames a second of `d2_300`.

### Step A behind `gpublists`

`-parseopt gpublists` keeps the intra lists and their wavefront on the parse threads. The sink
counts an upper bound for the other prediction records as it fills the mode info record. It leaves
out the inter and reconstruction index entries and, with the GPU grid, the tile-edge pointers
used for sub-8x8 chroma and overlapped prediction. The separate wavefront edges still track intra
dependencies.

The first GPU pass counts up to 64 mode info records per group. Eight work items walk disjoint runs
of eight records in parse order and keep a histogram each in group memory. The histogram sums
give each record its number within the group, without atomics. The scan pass walks groups in tile
order and prepares the indirect dispatch arguments. A batch contains the nonempty lists for one
shader, in order. The inter shaders receive their usual root constants. The final lists retain
their order, including the fast inter lists behind the intra records. Intra dispatches also use
indirect arguments to apply the start of the intra records.

The two output buffers grow against the sink's bounds. The group rows, rank entries and dispatch
arguments share one scratch buffer on the queue. The slot keeps its own templates and starts its
CPU index buffer at 64 KiB, since that buffer holds only intra entries. Stage dumps read the
GPU-written lengths and keep the used records. The mode info comparison leaves differences in
`index_base` between the two prediction paths to the prediction list dumps.

`-gputime -parseopt time,gpublists` shows `pred_count` and `pred_scan`. Compare them and the
prediction stages with `-gputime -parseopt time`. The switch is off by default. WARP times are
from a CPU rasterizer.

**On the console it is slower, so it stays off** (2026-11-18, package 0.2.217, the new 4K defaults:
two frames in parse, four slots, `gpugrid`; Bale stopped, GPU healthy, three runs of 300 frames each,
the mean; the md5 set of 15 streams is unchanged with `gpublists`):

| Clip | fps | GPU busy, ms | `pred_count` + `pred_scan`, ms | Block lists on the parse threads, ms | Thread sum, ms | Device buffers, MiB |
| --- | --- | --- | --- | --- | --- | --- |
| `j4k40` | 53.5 → 51.4 | 18.71 → 19.51 | 0.15 + 0.69 | 3.55 → 3.10 | 24.3 → 23.6 | 487.8 → 482.4 |
| `d2_300` | 58.0 → 57.4 | 10.06 → 10.78 | 0.18 + 0.58 | 1.40 → 0.77 | 21.5 → 20.5 | 487.8 → 482.4 |

- `j4k40` is bound by the GPU with four slots (18.7 of 18.7 ms a frame), so the 0.8 ms the two passes
  add are 4 % of its frames. The runs of each setting were within 0.1 fps of each other.
- `d2_300` gives up 0.6 ms of the GPU, which has room there, for 0.6 ms of the block lists and 0.9 ms
  of the thread sum, and is still 1 % slower: with four slots its frames are not bound by the parse
  threads' sum alone (three frames in parse on three threads did not help it either, 2026-11-18).
- Most of the cost is `pred_scan`, a thread a list walking the groups of the frame one after the
  other. A scan in parallel over the groups would take it to a fraction, but the passes would still
  cost the GPU more than `j4k40` can give, for less than a millisecond of the parse. Step B (the
  wavefront) costs the GPU more and needs a read back, so it is not taken further either.

### The split of the sink and the block lists on the console (2026-11-16)

Package 0.2.198.0 (bbce849), slow state, Bale stopped, the defaults at 4K (2 threads, 2 frames in
parse) with `-output p010 -gputime -parseopt time`, 300 frames, three rounds (ms a frame, mean, and the
range of the rounds). The two timers are new: `sink_grid` (of the sink calls, the entries of the grid)
and `sink_intra` (of the block lists, the wavefront and the intra lists).

| Clip | fps | Thread sum | rav1d | Sink calls | of it: grid | Block lists | of it: intra and wavefront | so: inter lists |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `d2_300` | 51.91 | 25.76 | 21.70 | 2.67 | **1.18** (1.16-1.20) | 1.39 | 0.55 (0.55-0.56) | 0.84 |
| `j4k40` | 48.82 | 28.10 | 21.86 | 2.78 | **1.11** (1.08-1.12) | 3.47 | 2.36 (2.32-2.42) | 1.11 |

- **The grid is 40 to 44 % of the sink calls on the console**, 1.1 to 1.2 ms a frame, where the
  development machine has 0.43 ms of 1.83 on `d2`: its stores, 1.98 MiB a frame, cost the console's
  slow memory more. That is the saving of step C of the design above, on the parse threads of both
  clips, the estimate (1.1 and 1.4 ms) borne out.
- Step A (the inter lists) would take at most 0.84 (`d2`) and 1.11 ms (`j4k40`); step B (the wavefront
  and intra lists) 0.55 and 2.36 ms. On `d2`, the clip the parse bounds, C is the largest of the three.

### The grid built by the GPU: the check (2026-11-18)

The first part of step C of [the design above](#the-block-lists-on-the-gpu-a-design): the GPU builds
the mode info grid, and nothing reads what it builds yet. `-parseopt nolfmask,tilethread,gpucdef,gridcheck` of `rav1g-dec`
(`RAV1G_PARSER_OPTION_GPU_GRID_CHECK`, 1024; read when the decoder is created):

- *The pass.* `mi_grid_build.hlsl`, in front of the frame's stages (`grid_check::record`, called first
  in `decode_frame_record`), one thread a mode info record: the record's row, column and block size
  (bytes 160, 164 and 188 of a record) give its units, clipped to the frame as the sink's `block_call`
  clips them, and the thread writes the record's entry (its place in the pool in bytes plus
  `MI_GRID_BASE`) into each. The blocks of a frame do not overlap, so every unit has one writer and the
  grid does not depend on the order of the threads. The frame's records lie in the runs of the pool its
  tiles took (`TilePieces::mode_info`, joined as the stage dump joins them): the thread that records
  writes the runs, each with the records in front of it, into a buffer of the slot (`mi_runs`, at most
  a run a chunk of the mode info pool), and a thread finds its run by a search over those sums. `cs_5_0`
  with FXC (53 instruction slots), and in the SM6 set.
- *The check.* The pass writes a second grid of the slot (`mode_info_grid_gpu`). When the frame's fence
  is done, the completion thread holds it against the grid the sink wrote, unit by unit inside the
  frame, before anything clears the slot (`grid_check::compare`), and the decoder's release logs
  `GRIDCHECK the mode info grid built by the GPU against the parse's: <frames> frames, <units> units,
  <n> differ`, with the first unit that differs (an error line then). Only a decoder with the switch has
  the two buffers; the frames are the same.
- *Checked locally* (wine on lavapipe): the 244 vectors of AOM, 244 of 244, 665 frames and 7.6 million
  units held, none differs; 24 frames each of `j4k40`, `d2_300`, `fg4k_300` (8 tile columns) and
  `a1_8b4k_300`, with two frames in parse, none differs. A shader that leaves out the last column of
  every block above 16x16 is caught (42 of 648 units differ on the 66x66 vector) while its md5 still
  passes, which is what the second grid is for.
- *CI* (job `rust-switches`): the whole set with `-parseopt nolfmask,tilethread,gpucdef,gridcheck`, its references, and in every
  stream's log a `GRIDCHECK` line with no unit that differs.
- *Next* (the second part of step C, [below](#the-grid-built-by-the-gpu-the-switch-2026-11-18)): the grid of the slot built by this pass and not by the sink, which
  takes the sink's stores of the grid off the parse threads (1.18 ms a frame of `d2_300`, 1.11 of
  `j4k40` on the console, [above](#the-split-of-the-sink-and-the-block-lists-on-the-console-2026-11-16));
  before that the readers of the grid on the CPU have to go (the inter part of the block lists reads
  the records above and to the left through it, the sink the CDEF index of a superblock), as the design
  says.

### The grid built by the GPU: the switch (2026-11-18)

The measurements below used the earlier defaults. Use `-parseopt nolfmask,tilethread,gpucdef`
for the sink-written grid today. The default uses the GPU grid.

The second part of step C of [the design above](#the-block-lists-on-the-gpu-a-design), behind a switch
that is off: `-parseopt gpugrid` (`RAV1G_PARSER_OPTION_GPU_GRID`, 2048; read when the decoder is
created). With it the mode info grid of a slot is written by the pass of
[the check](#the-grid-built-by-the-gpu-the-check-2026-11-18) and the parse threads write none.

- *The pass.* `mi_grid_build.hlsl` as it was (the shader's code is that of the check: `cs_5_0` with FXC,
  53 instruction slots), now with the grid of the slot (`mode_info_grid`) as its target. It is the first
  thing in the frame's command list (`grid_check::record` in `decode_frame_record`), in front of
  `gen_pred_blocks`, the loop filter's lists, the lists of CDEF and the stage dump of the mode info,
  which all read the grid behind it and do not change. The grid of every slot of such a decoder is a
  buffer a command list may write (the type `HostRW` it had, as with `-gpuclear`), and every slot has the
  runs of the frame's records (`mi_runs`). The pass has no mark of its own in `-gputime`: its time is in
  the stage `gen_blocks`, which is marked behind it.
- *The sink* (`SinkOptions::gpu_grid`) leaves out the stores of the grid in the block call: 1.98 MiB a
  4K frame that the CPU no longer writes (`-memstats` counts no grid bytes for such a decoder).
- *The readers of the grid on the CPU*, which the design lists, and what each has now:

  | Reader | Read through the grid | With `gpugrid` |
  | --- | --- | --- |
  | `av1_mi_push_block`, inter part (`blocks.rs`): the 2x2 chroma of a block under 8x8, the neighbours of overlapped prediction | the records one unit above and to the left (`xd.mi` and offsets from it) | the edges of the tile, kept by the sink while it counts the lists (`TileState::above`, `TileState::left`): for every 4x4 column of the tile the record of the lowest block counted so far, for every 4x4 row of the superblock row that of the rightmost. The blocks are counted in the order of the parse, so these are the blocks above and to the left of the block that is counted next, as the entropy decoder's own contexts are. The one unit above *and* to the left that is read (by the last 4x4 block of an 8x8) is the first 4x4 block of that 8x8, kept by itself. A block's width and height in pointer stores for every record, where the grid took the product of the two; 8 KB a 4K tile, in the cache. The function is compiled twice, for a block context with the grid and for one with the edges, so that the code with the grid is what it was |
  | `Sink::count_lists` | sets the block's place in the grid (`xd.mi`) | sets the block's record and the two edges (four fields at the end of `MACROBLOCKD`) |
  | `Sink::superblock_call`: the CDEF index of a 64x64 area | the entry at the area's top left unit | the block call keeps the record of the block that has that unit (four pointers a superblock; a block of 128 has more than one area) |
  | the late lists (`latelists`) | as `count_lists`, at the end of a tile | the same edges, filled in one pass over the tile's records |
  | `cdef_filter_run` (`postfilter.rs`) when the lists of CDEF are the CPU's (`-parseopt nolfmask,tilethread`, `none`) | the grid and the records, four for every 8x8 block, on the thread that records, in front of the submit: before the GPU has built anything | not done: a decoder with `gpugrid` has the lists of CDEF by the GPU (`gpucdef`) whatever its list of switches says, `-parseopt none,gpugrid` too |
  | `grid_check::compare` (`gridcheck`) | the grid of the parse against the GPU's | nothing to hold against: `gridcheck` does nothing in a decoder with `gpugrid` |
  | The clears of the grid | | unchanged: the CPU (or the GPU, `-gpuclear`) clears the grid when the slot gets a frame of another size, or for every frame with `cleargrid`; the pass writes the units inside the frame behind that, so what is outside the frame is null as before |

  With the switch off nothing of this is used, and the path of the default is the code of before.
- *The same bytes.* The grid has to be the one the sink wrote, and the block lists counted from the
  edges the ones counted through the grid. What holds it:
  - `rav1g-parse-check -parseopt gpugrid` (Linux, no GPU): the parse without the grid against the
    parse with the default switches, every mode info record (the CDEF index and `index_base` are
    fields of it), the block lists, the index lists, and the grid the records give, built as the pass
    builds it, against the grid the sink wrote. In CI (`parse-check`) the whole set with one thread,
    with four, with `none,latelists,gpugrid` and with two frames in parse.
  - the stage dumps of `-parseopt gpugrid` against those of the default switches, byte for byte
    (`rust-dumps-equal`): `mi_grid` is copied behind the pass, so it is the GPU's grid against the
    sink's; `mi_pool`, `pred_blocks` and `pred_blocks_warp` are the records and the lists. The dumps of
    the default are held against the C++ decoder's by `rust-equal`.
  - the frames: the job `rust-gpugrid` decodes the whole set with `-parseopt gpugrid` and with
    `-parseframes 2 -parseopt none,latelists,gpugrid`, the part of the poisoned runs with the grid
    cleared for every frame (`-gpuclear -poisonbuf -parseopt cleargrid,gpugrid -slots 3 -t 4`,
    `-syncclear -parseopt cleargrid,gpugrid`), the player's decoder code and the decode errors in cut
    streams.
- *Checked locally.* `rav1g-parse-check`: the 244 vectors of AOM (665 frames, 587,790 records) equal
  with `gpugrid` (1 and 4 threads), `gpugrid,latelists` and `none,gpugrid`; `j4k40` (1,797 frames, 23.5
  million records), `d2_300`, `fg4k_300` (8 tile columns), `b8_720_300`, `b8_1080_300`, `t40x8` and
  `sparks` (14,645 frames) equal with four threads and two frames in parse. Under wine on lavapipe:
  the 244 vectors pass with `-parseopt gpugrid`, with `-parseframes 2 -t 4 -parseopt none,latelists,gpugrid`,
  with `cleargrid,gpugrid` alone, with `-gpuclear -poisonbuf` and with `-syncclear`; 60 frames each of
  `j4k40` and `d2_300` and 40 of `fg4k_300`, `a1_8b4k_300` and `b8_1080_300` against their references;
  the stage dumps of 18 frames of eight streams (two of them 4K) are the same files, byte for byte,
  with the switch, without it, and from the tree before the change.
- *Timed locally* (ms a 4K frame; the development machine is not the console, whose memory is
  slower: there the stores of the grid were 1.18 and 1.11 ms):

  | | `d2_300` | `d2_300` with `gpugrid` | `j4k40` | `j4k40` with `gpugrid` |
  | --- | ---: | ---: | ---: | ---: |
  | `rav1g-parse-check -time -threads 1`, 300 frames, six rounds | | | | |
  | sink calls | 1.10 | 0.78 | 1.16 | 0.78 |
  | of them the grid | 0.27 | 0 | 0.31 | 0 |
  | block lists | 1.08 | 1.17 | 2.11 | 2.27 |
  | `rav1g-dec -hw` under wine on lavapipe, `-t 2 -parseframes 2 -gputime`, 60 frames, three rounds | | | | |
  | `sink_calls` | 2.14 | 1.69 | 2.39 | 1.72 |
  | `sink_grid` | 0.47 | 0 | 0.56 | 0 |
  | `sink_lists` | 2.08 | 2.30 | 4.10 | 4.29 |
  | GPU `gen_blocks` (a CPU rasterizer: not the console's GPU) | 1.86 | 3.34 | 2.16 | 3.99 |

  The calls of the sink lose the grid and a little more (0.3 to 0.4 ms natively, 0.45 to 0.7 under
  wine); the block lists gain the stores of the edges, 0.08 (`d2_300`) and 0.16 ms (`j4k40`) natively,
  0.2 under wine. Net 0.25 (`d2_300`) and 0.22 ms (`j4k40`) a frame of the parse threads
  natively, 0.23 and 0.48 under wine. The default did not move: its block lists and sink calls are
  within 0.02 ms a frame of the tree before the change, which is what two builds differ by. (The
  stores of the edges could still be one a block, with a search on the side of the few blocks that
  read a neighbour; not done.)
- *The console has to say whether it is worth being the default.* The estimate is the 1.18 (`d2_300`)
  and 1.11 ms (`j4k40`) the grid cost there, less the edges (in the cache, so closer to the
  development machine's 0.1 to 0.2 ms than to the cost of the grid), for a pass of 12,000 threads on the GPU
  (under 0.3 ms by the measure of `cdef_lists`). Three interleaved rounds of, for `d2_300` and `j4k40`:

  ```text
  -i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010
  -i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010 -parseopt gpugrid
  -i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010 -parseopt time
  -i /streams/<clip>.ivf -frate -1 -limit 300 -queue_size 4 -progress -nopresent -gputime -output p010 -parseopt time,gpugrid
  ```

  The lines to read: the frames a second of the first two; of the last two `cpu parse: sink calls`
  (down by the grid), `cpu parse: of the calls, grid` (0 with the switch), `cpu parse: block lists` (up
  by the edges), the thread sum, and the GPU stage `gen_blocks` (up by the pass). And in a launch of
  its own the frames against their references with the switch (`-md5_frame_check -parseopt gpugrid`)
  on the md5 set.
- *Risks.* A block list counted from a wrong edge gives a wrong frame, not a crash: that is what the
  parse check and the dumps hold on every stream of the set, with the tiles and partitions the set has.
  The pass and the stages behind it are in one command list, so the grid is built before it is read;
  the CPU reads none of it, and a decoder with the switch cannot have a reader on the CPU (the lists of
  CDEF are forced to the GPU). On the console the pass is uneven work (a thread stores up to 1,024
  units, most store a few) in front of the first stage, to be timed there. The clears of the grid by
  the CPU and the stores of the GPU go to one buffer through two mappings, as with `-gpuclear`, which
  the console has run. The switch adds a branch a block call and one a call of the lists to the
  default path, and no store.

## Licence

rav1d is BSD-2-Clause (copyright VideoLAN and the dav1d authors, and the rav1d contributors); the
assembly files carry their own notices. The vendored copy keeps `COPYING` and the file headers, and the
repository's licence text and README name it when step 1 lands. The AOMedia Patent License 1.0 notice
stays: it covers the AV1 implementation, and the shaders and the host remain derived from AOM code after
the C parser is gone. libaom's own files and the libwebm notices follow those files.

Since step 1: `third_party/rav1d/COPYING` and `doc/PATENTS` are in the tree and in the `licenses`
directory of every CI artifact with a program (the test player's packages, `rav1g-dec` of both builds);
the README names rav1d. The crates rav1d depends on that end up in the library (`parking_lot`,
`bitflags`, `libc`, `strum`, `zerocopy`, `atomig`, `raw-cpuid`, `av-data`, `cfg-if`, `paste`,
`static_assertions`, `to_method`, `assert_matches`) are MIT or Apache-2.0, some either. Since step 3
their notices, and those of the Windows bindings, are collected in
`third_party/rust-crates/NOTICES.txt` and are in the `licenses` directory of every package.

## The experiment patch

Not in the repository; five small changes to rav1d at the pinned commit, enough to repeat the numbers:

- a timer around `rav1d_decode_tile_sbrow` in `rav1d_worker_task`, summed per pass and, for pass 1, per
  frame context; a frame's sum is recorded in `rav1d_decode_frame_exit`;
- a switch that makes `rav1d_decode_tile_sbrow` return at once for pass 2 (with `--inloopfilters none`
  and film grain off the frame then costs its parse and the scheduler);
- a line per frame in `rav1d_submit_frame`: type, shown, `primary_ref_frame`, the decode index of the
  frame that supplies the CDFs, `refresh_context`, `disable_cdf_update`, tiles, `use_ref_frame_mvs`;
- counters in the first pass of `decode_b` (blocks, inter, skipped) and in `decode_coefs` (coded and
  empty transform blocks, coefficients up to the last, the size rav1d stores);
- a switch for `check_tile`: the entropy task waits for a reference only for temporal motion vectors or
  the previous segmentation map.

The schedule of [the CDF chain](#what-the-streams-allow-the-cdf-chain) is a script over those lines and
the frame sizes of the IVF file.

### The libaom sources leave `main`

2026-11-14, behind step 6. `main` compiles no C of libaom's decoder any more, in any build.

- **`tools/rav1g-parse-check` has rav1d on both sides.** The reference is rav1d's parse pass and the
  sink with one thread, one frame in parse, the default switches; the run that is checked has the
  `-threads`, `-frames` and `-parseopt` of the command line. The comparison is the same
  code, over every buffer of every frame, and now without exceptions: `num_proj_ref` and the numbers
  of a local warp that is not valid were left out against libaom and are compared. So the tool says
  that the threads, the frames in parse and the switches do not change
  what the parser writes, and shows the first field that differs when they do. Without a flag the
  two runs are the same parse twice. The host of libaom's entropy decoder (`chost.rs`) is deleted;
  the block lists are counted with the decoder's own Rust `has_top_right` and `has_bottom_left`
  (`crates/rav1g/src/host/libaom.rs`, compiled by path, its tables written by the host's build
  script).
- **What no longer holds the parser against libaom on `main`:** nothing does value by value. That
  the parser reads a stream correctly is held by the md5 of every frame of the conformance set, by
  `rust-equal` (the C++ decoder of branch `cpp` at its pin, whose parser is the entropy decoder of
  libaom: every frame and the stage dumps) and by the parse digests of the three builds. The old
  tool is in the history (commit `099dd5e` and before).
- **`rav1g-sys`** builds no C of `libav1` for any target: `c_sources.txt` and `helpers.c` are
  deleted. For Windows it compiles the shader table as before; everywhere it writes the bindings
  from the headers and the layout probe.
- **The tree.** 57 C files of libaom (41,295 lines) are deleted. 17 stay: the ones the shader checks
  compile as their reference (`testing/warp_check`, `inter_check`, `superres_check`,
  `seq_header_check`) and the ones tables are read from as text (`crates/rav1g/build.rs`,
  `testing/intra_check`). The headers stay: bindgen and the checks read them.
- **Checked:** on the 244 public streams the new tool gives the frames, records, transform blocks,
  coefficients, palette planes, loop restoration units and coverage counts the old one gave, equal
  in every configuration CI runs, and the same parse digests.

### The block lists on the CPU (2026-11-21)

What the sink costs the parse threads, and the first change to its largest part. Measured with
`rav1g-parse-check -time` and perf (cycles and instructions per function) on a laptop CPU (4 cores,
up to 4.9 GHz), one worker, one frame in parse; the console runs the same code more slowly, and
its RAM is slower still in the idle state.

**`-parseopt time` costs more than it measures.** It reads the time stamp counter twice for every
block call, transform block call and intra part of a block. On j4k40 the sink is 3.0 ms a frame
without it and 5.7 ms with it: the console's `sink calls` and `of the lists: intra` lines include
that cost, and the real split there is closer to the one below.

**Where the sink's own CPU time goes**, as a share of the cycles of its functions (base `main`,
without `time`):

| Stream | Sink, ms/frame | Intra lists and wavefront (`av1_mi_push_block`) | Per-block bookkeeping (`count_lists`) | Mode info records (`block_call`) | Transform block records (`txb_call`) | Superblock, palette, other |
| --- | --- | --- | --- | --- | --- | --- |
| d2, its three key frames | 21.2 | 72 % | 5 % | 6 % | 9 % | 8 % |
| j4k40 (4K60, 40 Mbps), first 600 frames | 3.0 | 65 % | 9 % | 13 % | 6 % | 7 % |
| jf4k100m (4K60, 100 Mbps), first 600 frames | 4.3 | 64 % | 9 % | 12 % | 8 % | 6 % |

- The rest of the sink's time is the parse itself running slower next to it (caches and memory),
  about 15 % on j4k40. The clears of the lists' iterations (`clear_iteration_lists`) are below 0.1 %.
- A key frame of d2 has 63k blocks, all intra, with 110k transform blocks of luma and 63k of
  chroma. `av1_mi_push_block` took about 1700 instructions a block (IPC 2.5), spread over the whole
  function with no single hot spot. Taking parts out showed where: the reads and writes of the
  wavefront's edges were 59 % of the intra part, `has_top_right`, `has_bottom_left`, the
  availability and the lists the rest.

**The change** (`-intralistslegacy` for the previous code, `av1_set_intra_lists_legacy`):

- `WavePlane` keeps an entry per column (iteration and end of the decoded units, 8 bytes) and per
  row (16 bytes) in place of the four arrays of "No clears by the CPU": a transform block writes
  two runs of entries instead of four. The ends no longer carry the frame's stamp; the tile clears
  them with the iterations when it wakes (`WaveEdges::reset`), before it reads any, so an end of an
  earlier frame is never read. Within a frame the comparisons are the ones of the stamped ends, and
  the lists are the same.
- The loops over the transform blocks of an intra block are a function of their own
  (`intra_block_edges`): in the body of `push_block` every store into a list made the compiler
  read the tile's fields again, and the body has more values than registers. Alone this saved
  little; with the packed edges it is the part that reads them.
- The previous edges (`LegacyWavePlane`) stay for the switch and for the intra step timing, which
  keeps the previous loops: 29.8 KB of both a row of tiles for 4K, in the cache.

Cycles of the intra lists (`av1_mi_push_block` and `intra_block_edges`), with the same binary for
the default and `-intralistslegacy`:

| Stream | Before | After | With `-intralistslegacy` |
| --- | --- | --- | --- |
| d2, key frames | 100 % | 90 % (instructions 87 %) | 102 % |
| j4k40, first 600 frames | 100 % | 93 % (instructions 94 %) | 101 % |
| jf4k100m, first 600 frames | 100 % | 90 % (instructions 93 %) | 111 % |

That is about 1.5 ms of a 4K key frame of d2 and 0.1 to 0.2 ms of an average 4K frame on this
CPU. `rav1g-parse-check`'s reference counts with the previous code, so every check holds the
lists against it: equal on the 244 public streams (one thread; four with two frames in parse) and
on five local 4K and 1080p clips; a mutant that gives chroma one iteration more is reported.

What is left: the intra part is still about 450 instructions a transform block, inherent to
deriving each block's iteration from its neighbours one by one. The larger lever is where it
runs: the lists of a tile need only the records, in order, so they could be counted by another
parse thread a superblock row behind the entropy decoder, off the path of a one-tile frame (and of
the next frame's wait for its CDFs). On one-tile 4K streams with two frames in parse two of the
four workers are free. Not done here.

**Eight units at a time (2026-12-22).** The entries of `WavePlane` are 16 bits now, 0xFFFE less the
iteration, and have no ends. The highest iteration around a transform block is the lowest of its entries,
eight in a register (SSE4.1 `phminposuw`), and entering a block is one store for its width and two for its
height.

- The ends are not needed. A unit to the right of the row above a block, or below the column to its left,
  is only read where `has_top_right` and `has_bottom_left` say that it is decoded, and then it is the lowest
  decoded unit of its column, or the rightmost one of its row. The question that could name others, an
  inter-intra block asked with the size of its residual transform, is asked for modes that read none of
  these units.
- What is the same for all transform blocks of a block is worked out once: the rule of its mode
  (`INTRA_RULES`: 15 modes, 8 angles, 16 bits each) and the two table lookups. A block that is one transform
  block in the plane, the usual case, has a way of its own without the loops.
- An entry holds 65534 iterations. `longest_chain` has the proof that no tile of a 4K frame needs more
  (45675 at 3840x2160). The loops (`LegacyWavePlane`) stay for what does not fit or does not pay: a longer
  tile, a frame with intra block copy, whose blocks wait for everything decoded before them, a processor
  without SSE4.1, the intra step timing, and the reference of `rav1g-parse-check`, which holds every list
  against them.

Measured on a laptop, instructions of the parse with its lists on one thread: 2.8 % fewer on `j4k40`, 1.6 %
and 0.5 % on two films, 0.7 % on `a1_8b4k_300` and 0.5 % on `fg4k_300`. (The cycles of single rounds differ by
more than that.)

### The block lists behind the entropy decoder (2026-11-21)

The lists of a tile need its records, in order, and nothing the entropy decoder reads back. So with
more than one parse thread they are counted some rows behind it, by a thread that has nothing to parse
(`-parselistslegacy`, `av1_set_parse_lists_legacy`, for the previous way: the tile's thread counts them
superblock by superblock). Sized for the console's CPU (no thread more than the four parse threads; on
one-tile 4K with two frames in parse two of them often have nothing to do, and the frame behind a key
frame waits for the key frame's whole parse for its CDFs). Since 2026-12-23 they are handed over 256 luma
rows at a time and not row by row: [The block lists in batches](#the-block-lists-in-batches-2026-12-23).

- **Threads.** No new thread and nothing new in the queue of the parser. A worker of rav1d that finds no
  work there asks the sink for some before it waits (`ParseSink::idle_work_pending`, `idle_work`), and
  takes one tile's published rows at a time, so that it looks into the queue again behind them. The thread
  of a tile that has parsed a row wakes a waiting worker when there is such work, under the lock the
  worker waits with; the worker says first that it waits (`Workers::free`), so no wake-up is lost.
- **Per tile** (`rav1g_parse::sink::TileLists`): a claim (one thread counts a tile's lists at a time), a
  mark that it has rows nobody took up, how far the entropy decoder is (one 64-bit word: the piece of
  records and the records of it), and the list of the pieces of records, under a mutex the entropy
  decoder takes once a piece (256 records). 48 bytes a tile and 16 bytes a piece in each of two lists
  (8 KB a tile for a heavy 4K key frame); the block context and the edges the lists read were the
  tile's already. The index list of a tile moves out of the host's `TilePieces` into a list of its own
  (`av1_frame_thread_data::index_lists`): the thread that counts writes it while the entropy decoder
  takes pieces of the pools.
- **Nothing is shared by reference.** The two threads must not both hold a reference to one struct
  while either writes it, even to different fields. The tile's `av1_tile_data` is written by both (the
  entropy decoder's cursors into the pools; the lists' index list, iterations and schedule), so the
  lists have a copy of their own (`ListState::tile`, 296 bytes a tile), taken when the tile begins,
  before its first row is published, and their fields go back to the host's record
  (`sink::lists_back`) when the lists are through, under the claim, before the host's `tile_end`
  reads them. Without the pipeline (one thread, `-parselistslegacy`) the tile's thread counts on the
  host's record as before, so `rav1g-parse-check`'s reference with one thread holds the copy and its
  way back against independent code (a way back without `gen_intra_iter_uv` is reported). `index_list_room` finds the tile's index list by the tile's index (in the block
  context's `tile.tile_col`), not by the record's address. The intra step timing's per-tile counts are
  reached at a tile's setup through a pointer the frame's setup takes (`step_time::tile_counts`), not
  through a mutable borrow of the slot, which other tiles' lists hold shared. What else the threads
  reach is the slot (read by both; the entropy side writes only heap elements of its own tile, through
  `*const`), the records (the lists read finished rows and write their `index_base`; the entropy
  decoder writes the row in parse), and memory of the tile's own (block map, edges, index list, the
  block context), which only the lists touch.
- **The entropy decoder** publishes its rows at the end of the last superblock of a batch (a store and a
  swap). When the batch before is still unclaimed (no thread took it up all that time), it counts both
  itself, so the lists lag two batches at most and their records are still in the caches.
- **The end of a tile.** `tile_end` only marks it. The thread of the tile's last row saves the frame's
  CDFs (AV1 7.20), wakes a thread for what waited for them (the next frame's tiles), and then, without
  the lock of the queue, finishes the tile (`ParseSink::tile_finish`): it waits for the claim, counts
  what is left and calls the host's `tile_end`. The frame's count of unfinished tiles goes down behind it,
  so `frame_end` and the GPU submission come after every tile's lists. A tile that failed or did not begin
  is finished too (nothing is counted); a frame that fails ends as before.
- **One thread** (no workers): unchanged, the lists are counted on the thread superblock by superblock.

Measured with `rav1g-parse-check -time -frametimes` on a laptop CPU with 4 cores and 8 threads (as the
console), loaded by other work; per-frame numbers are medians of three runs, 4 workers, 2 frames in
parse, `-listslegacy` against the default of the same build:

| | j4k40 (4K60, 40 Mbps) | jf4k100m (4K60, 100 Mbps) | d2 (300 frames) |
| --- | --- | --- | --- |
| Mean wall of a frame | 32.81 → 30.41 ms | 47.11 → 44.07 ms | 28.81 → 28.02 ms |
| Mean tile work | 24.24 → 22.65 ms | 38.76 → 36.65 ms | 21.79 → 21.01 ms |
| Mean CDF wait | 3.48 → 2.60 ms | 3.15 → 2.25 ms | 1.87 → 1.72 ms |
| With the sink, ms a frame | 16.59 → 15.38 | 23.56 → 22.25 | 17.94 → 17.57 |

| d2 frame | Before: wall / tile / CDF wait | After |
| --- | --- | --- |
| 0 (key) | 213.6 / 184.2 / 0 | 199.4 / 165.3 / 0 |
| 1 (loads its CDFs) | 304.9 / 120.2 / 154.7 | 284.9 / 119.0 / 140.9 |
| 100 (key) | 174.9 / 170.3 / 0 | 170.6 / 165.7 / 0 |
| 101 | 269.5 / 105.4 / 162.5 | 265.2 / 104.3 / 157.4 |
| 200 (key) | 185.9 / 181.5 / 0 | 172.8 / 167.1 / 0 |
| 201 | 299.3 / 121.5 / 177.2 | 286.3 / 118.9 / 162.6 |
| 165 (heavy hidden) | 143.3 / 138.6 / 0 | 168.8 / 163.9 / 0 |
| 166 | 58.3 / 53.6 / 0 | 61.9 / 57.3 / 0 |
| 181 (heavy hidden) | 144.3 / 139.0 / 0 | 152.8 / 147.6 / 0 |
| 182 | 48.5 / 42.4 / 0 | 57.3 / 50.5 / 0 |

- The key frames lose most of their lists (5 to 19 ms of tile work), and the frames behind them wait
  that much less for their CDFs.
- The heavy hidden frames of d2 got slower: two heavy frames are in parse at once there, and the
  threads that count their lists run next to the two entropy decoders on the same cores (SMT). Whether
  that holds on the console, where the system places the threads, is for the A/B to say.
- The lists take more CPU time in all (j4k40 2.5 → 2.9 ms a frame of all threads): their records come
  from another core's cache. (Not so on the console, measured on 2026-12-23: they cost as much on the
  tile's own thread or 10 to 20 % more.) With one worker nothing changes (d2: 18.71 and 18.69 ms a frame).
- Checked: `rav1g-parse-check` holds the default (4 threads, 1 and 2 frames in parse) against the
  reference with one thread, whose lists are counted superblock by superblock: equal on the 244 public
  streams and on five local 4K and 1080p clips.

### rav1d's parse against dav1d's, instruction by instruction (2026-11-23)

The one-tile 4K streams of the 40 Mbps bar are bound by the serial entropy decode of a frame (7.20),
so CPU time per frame on that thread is frame rate in the player. Measured on a laptop CPU shared with
other jobs (wall times and cycles moved by 10 to 20 % between identical runs), so the gate here is the
instruction count, which is the same from run to run, and cycles only as the minimum of several runs.
The console has to confirm the time.

**Where rav1d differs from dav1d.** `perf record -e instructions:u` of `rav1g-parse-check -time -runs 1`
and of dav1d 1.5.1 (`--threads 1 --framedelay 1`) on jf4k40m, the samples of each function divided by
those of the msac assembly (the same code in both, so the same instructions for the same stream):
outside the assembly rav1d's parse ran about 1.4 times dav1d's instructions. `decode_coefs` itself is
close (1.07); the excess is in `decode_b` (1.5: context updates), the loops that call `decode_coefs`
(`rav1d_read_coef_blocks`, `read_coef_tree`), `decode_sb` and refmvs (1.14). The msac assembly is
about a third of the parse and is not touched.

**Changes** (none changes what is read; the parse digest is identical before and after on 335 local
IVF and MKV streams, 53,617 frames):

- `CaseSet` (`ctx.rs`) matched the length of a context update again for each of the 13 to 15 arrays
  of a block side; it matches once now and the closures are inlined with the length as a constant,
  as dav1d's `case_set` does. A side is one shared bounds check and one store per array.
- `get_skip_ctx` is inlined into `decode_coefs` (it was a call per transform block); the checks that
  a dequantised coefficient is below `cf_max` are debug asserts as in dav1d (the largest dequantiser
  of each bit depth times 14 is below it); dav1d's bubble sort of the motion vector candidates
  instead of a call of the standard library's sort (both stable, same order).
- In the loop of the 2D tokens the lo context offset and the hi context come from one table entry
  per scan position (`LO_CTX_BY_RC`, 19 KB) instead of two shifts, a mask and a 2D lookup: fewer
  values live across the calls of the assembly in a loop that spills about ten of them. (That loop is
  gone since: "The coefficient loops in registers" below.)
- `rav1g-parse-check -time` clears only what the D3D12 host clears for a frame (the arena's full
  clear was 8 % of a profile of the run, outside the time measured) and takes `-runs <n>`.

**Result**, `rav1g-parse-check -time -runs 1 -threads 1 -frames 1`, the parse alone plus the parse
with the sink, before (the tool's change only) and after:

| Stream | Instructions | Cycles, minimum of the runs (before 5-6, after 3) | Parse alone, best ms/frame | Sink, ms/frame |
| --- | --- | --- | --- | --- |
| jf4k40m | 464.8 G → 453.8 G (-2.4 %) | 227.2 G → 222.4 G (-2.1 %) | 20.0 → 19.8 (with the first commits) | 2.3 to 5.5 in either build |
| jf4k60m | 573.2 G → 560.2 G (-2.3 %) | 282.8 G → 283.3 G | 25.1 → 26.5 | 1.5 to 7.0 in either build |

The sink's code did not change; its time (the run with the sink less the run without) moved by
more than a millisecond between identical runs and is not resolved here. On this machine the cycles
follow the instructions on jf4k40m and show nothing on jf4k60m: the gain is at most about 2 % of the
parse here, and the console (slower memory in the idle state, the same code) has to measure it.

What is left: the token loops spill about ten values across each call of the assembly (callee-saved
registers are six), and the context and record updates of a block are still about twice dav1d's.

### The sink on the entropy decoder's thread, and writes nobody reads (2026-11-23)

What the sink costs the thread that entropy-decodes a tile, and three writes of rav1d's that only
upstream's reconstruction read. Measured on a laptop CPU shared with other jobs (load 7 to 11 on 8
threads), so instructions are the gate and times are a hint; the console has to measure the time.

**What is on that thread.** With more than one parse thread the block lists are counted behind the
entropy decoder ("The block lists behind the entropy decoder"); `rav1g-parse-check -time -threads 1`
counts them on the one thread, so its "sink" is mostly the lists. `perf record -e instructions:u` of
the run with the sink (first 300 frames of jf4k40m, one thread), the sink's functions as a share of
all instructions of the run:

| | Lists (`av1_mi_push_block`, `intra_block_edges`, `count_lists`) | On the entropy decoder's thread (`block_call`, `txb_call`, `parse_block`, superblock, wrappers) |
| --- | --- | --- |
| Before | 11.2 % | 3.8 % (5.1 M instructions a frame) |
| After | 11.6 % | 2.6 % (3.3 M instructions a frame) |

So on the console's path (four parse threads, one-tile 4K) the sink was about 4.5 % of the
instructions of the parse on the entropy thread and is about 2.9 % now. In cycles the calls were bound
by the dependent loads that found the tile's state (`frames[frame].tiles[tile]`, its `Option`, then the
tile's data), which rav1d's own work between two calls had moved out of the L1 cache; the record's
fill is a small part of a block call.

**Changes** (no switch: the buffers are the same bytes, and what rav1d reads is the same):

- `ParseSink::tile_begin` returns the number the tile's block, transform block, palette and superblock
  calls come with in place of the tile's index. The sink returns the address of the tile's state,
  which names the frame's state as well; rav1d keeps it in its tile state (`Rav1dTileState::sink_tile`).
  The digest and timing sinks return the index; `tile_end` and `tile_finish` keep the index.
- `ParseBlock` has no palette colours: `parse_block` copied them for a palette block, and zeroed 48
  bytes for every other block, and no sink read them (they come with `ParsePalette`).
- In the record the interpolation filters come from a table by `Filter2d` (the two matches of
  `Filter2d::hv` were 8 % of a block call's instructions; a unit test holds the table against `hv`);
  a full piece of mode info records is a cold call.
- rav1d's `decode_b` no longer writes the chroma mode of the edges (`BlockContext::uvmode`, gone from
  the struct, so a reader would not compile), the luma mode of an inter block in the mode context
  (read only for `y_mode` of key and intra-only frames, AV1 8.3.2, which have no inter blocks; intra
  block copy keeps its write), and, unless `ParseSettings::lf_masks` is on, the mask of the blocks with
  coefficients for upstream's CDEF (`noskip_mask`).

Not done: moving the record's fill to the thread that counts the lists. It is under a fifth of a block
call (the record is 96 bytes, cleared and filled; the block call's cost is its lookups), about 0.3 % of
the entropy thread, which would not pay for a switch and a second layout of the block. The 16-argument
call of `decode_coefs` is about 30 of the 250 instructions of a call; `codegen-units = 1` with fat LTO
cut 1.5 % of the instructions and nothing measurable in cycles.

**Result**, `rav1g-parse-check -time -threads 1 -frames 1 -runs 5 -timekind parse|sink` under
`perf stat -e instructions:u,cycles:u` (instructions and cycles of one run: the five runs' total over
five; ms/frame the best of five), base `main` at 3551f99 with the tool's `-timekind`:

| Stream | Parse alone, instructions | With the sink, instructions | Parse alone, cycles | With the sink, cycles | Parse alone, best ms/frame | With the sink, best ms/frame |
| --- | --- | --- | --- | --- | --- | --- |
| jf4k40m (1797 frames) | 210.16 G → 207.44 G (-1.3 %) | 243.61 G → 239.62 G (-1.6 %) | 142.2 G → 138.1 G | 163.9 G → 160.3 G | 41.28 → 39.38 | 44.94 → 43.54 |
| jf4k60m (1797 frames) | 261.17 G → 258.07 G (-1.2 %) | 298.97 G → 294.40 G (-1.5 %) | 164.1 G → 156.2 G | 188.4 G → 183.2 G | 44.32 → 42.13 | 52.08 → 49.47 |

The times are of a machine at load 7 to 11 (the previous section measured 19.8 ms/frame for the parse
of jf4k40m on the same machine when it was quieter); only the instructions are comparable across
sections.

**Checks.** `rav1g-parse-check -digest` equal before and after on 299 local IVF and MKV streams
(31,622 frames); `-bufdigest` (new: a fold of every buffer the check compares, so that two builds of
the sink, which the check's reference shares, are held against each other) equal on 297 of them
(25,034 frames; the four largest 4K clips by their first 300 frames) and with 4 threads and 2 frames
in parse and with the grid written by the sink. CI run 45263245812 on the branch: every job but `rav1d` (which failed on `src/env.rs`, changed and not yet listed in `PATCHES.md`; fixed behind it) passed, among them `parse-check`, `parse-digest` and `rust-equal`; the Argon default pass 879 streams, none failed (212 excluded).

What is left on the entropy thread: rav1d's own loops, flat in the profiles (`decode_b` 10 % of the
parse's instructions with no line above 0.3 % of them, `rav1d_read_coef_blocks` 5.5 %, refmvs 6 %),
and the msac assembly, about a third.

### The coefficient loops in registers (2026-12-23)

The tokens of a transform block, their signs and the coefficients (AV1 5.11.39, 8.3.2, 7.12.3) are read by
two loops of rav1g's now (`third_party/rav1d/src/coef_tokens.rs`) and not by upstream's, which follow dav1d.

**Where the time went.** The first 150 frames of a one-tile 4K 10-bit stream of 40 Mbit/s at 60 fps, one
thread with the sink, `perf record -e cycles:u` on a laptop (Intel, AVX2): 118 million instructions and 52
million cycles a frame, of them the msac assembly 30 %, the coefficient code around it 29 %, the sink with
the block lists 11 %, `decode_b` 10 %, refmvs 8 %, `decode_sb` 2 %. The coefficients were half of the parse.

**What is read.** Counted in the parser:

| A frame of | Transform blocks (without coefficients) | AC tokens | 0 / 1 / 2 / 3 or more | In the horizontal and vertical classes |
| --- | --- | --- | --- | --- |
| 4K60, 40 Mbit/s | 20,975 (7,476) | 386,830 | 73.4 / 16.5 / 5.1 / 5.0 % | 57 % |
| a 4K film | | | 81.3 / 16.3 / 1.4 / 1.1 % | nearly none |

**What was slow.** Upstream calls an assembly function for a token. The state of the symbol decoder (`dif`,
`rng`, `cnt`) goes through memory for each call, about ten values of the loop are spilled around it (six
registers are kept across a call), and the context is made from the tokens of five positions before it, for
each position, though three of four tokens are zero.

**The loops now.**

- The state is three values in registers (`MsacWindow`): `dif`, `rng` in the upper 16 bits as `dif` has it,
  and the number of bits left. Only the refill of `dif`, every 48 bits or so, is a call.
- The context is pushed and not pulled: a byte for each position has its kind (which contexts it has at all)
  and the sum of the tokens around it, and a token that is not zero adds itself to the five positions that
  have it as a neighbour. The context is then one table entry. Zeros add nothing.
- Whether a token is zero is a branch, which the processor guesses: the state after a zero follows from one
  product, and the next token starts without waiting for the comparison. Whether it is 3 or more is a branch
  too, because what follows is another loop. The choice between 1 and 2 is not. A CDF moves with one
  subtraction, one shift and one subtraction of four words, whose targets and rate come from a table.
- The tokens that are not zero are a list (place in the scan, value); the second loop goes through it for the
  signs, the remainders and the coefficients.
- Everything the loop of the tokens looks up is behind one address. A tile that keeps its CDFs
  (`disable_cdf_update`) has a second set of the same tables, in which nothing moves.
- Both loops are compiled for every x86-64 processor and for AVX2 with BMI1, BMI2 and LZCNT, which the console
  has: 5 to 10 % fewer cycles.

**Result of the loops alone** (a program with the module, eight recorded frames of the 40 Mbit/s stream and
one of a film, everything of a block counted to its AC tokens):

| | Before: cycles, instructions, branch misses a token | Now |
| --- | --- | --- |
| 4K60, 40 Mbit/s | 59.6, 150, 0.14 | 40.2, 63, 0.33 |
| a 4K film | 47.9, 136, 0.05 | 24.1, 42, 0.13 |

**Result of the whole parse.** The 150 frames of the 40 Mbit/s stream on the laptop, one thread, the two
builds in turns: with the sink 118.0 million instructions a frame before and 85.3 million now (-28 %) in 9 to
11 % fewer cycles; the parser alone -31 % and -12 to -13 %. (Other work ran on the machine: the instructions
are exact, the cycles are not.)

On the console, paced playback in the idle state with 10 output images, two launches of each build. The time
of the tile threads in the parse, ms a frame:

| Stream | `v0.9.0-alpha.10` | With the loops |
| --- | --- | --- |
| 4K60 10-bit, 40 Mbit/s | 20.9, 21.1 | 18.5, 18.9 |
| 4K50 10-bit, 46 Mbit/s | 20.6, 21.3 | 19.0, 18.9 |
| a 4K film, 24 frames a second | 22.1, 22.0 | 20.8, 20.9 |
| another one | 8.9, 9.1 | 8.9, 8.9 |
| 4K25 10-bit | 14.7, 14.9 | 14.3, 14.4 |
| 4K50 8-bit | 4.9, 4.9 | 4.7, 4.7 |

No frame was late with either build, and the checksums of the 17 streams of the console's list are right. A
film has few coefficients for its size: what is left of its parse is blocks and motion vectors.

**Tried and not kept.** A search without a branch for the contexts in which most tokens are not zero: no
gain. The choice between 1, 2 and 3 or more without a branch: more cycles, because the branch for the high
tokens is there anyway. An iterator over the scan instead of the length of what is left: a register more,
8 instructions a token.

**Checks.**

- `coef_tokens/tests.rs`: a decoder written after the text of the specification reads the same random data with
  random CDFs, for all 19 sizes and three classes, blocks of every length, with and without a quantizer
  matrix, to the end of the data and beyond. The tokens, the CDFs, the coefficients and the state of the
  symbol decoder have to be the same after each block, with AVX2 and without. CI runs it (job `parse-check`,
  which runs the other unit tests of the parser and the sink too; no job did before).
- The digests of the 255 streams of the conformance set are those of the parser before, and
  `rav1g-parse-check` finds every record equal.

### The queue of the one pass (2026-12-23)

The worker threads of the parser take their work from a queue of rav1g's now
(`third_party/rav1d/src/parse_tasks.rs`) and not from upstream's scheduler (`thread_task.rs`), which follows
dav1d's.

**What the scheduler cost.** It is made for two passes over a frame and the filters behind them: thirteen kinds
of tasks, and every superblock row goes from one to the next. The parse is the first of these passes, and it
went through all of it. Counted with a probe in the scheduler on the console, paced playback in the idle state,
4 threads and 4 frames in parse, a frame:

| Stream | Stretches of parse | Tasks that do nothing | Threads woken | Sleeps | Sleeping and waking | Looking for a task | All of the scheduler |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 4K60 10-bit, 40 Mbit/s | 34 | 102 | 145 | 91 | 0.95 ms | 0.48 ms | 2.0 ms |
| 4K50 10-bit, 46 Mbit/s | 34 | 102 | 139 | 70 | 0.75 ms | 0.43 ms | 1.7 ms |
| 4K50 8-bit | 34 | 102 | 144 | 84 | 0.79 ms | 0.41 ms | 1.6 ms |
| a 4K film, 24 frames a second, 8 tiles | 136 | 170 | 81 | 26 | 0.31 ms | 0.27 ms | 1.1 ms |
| another one, 1 tile | 33 | 99 | 144 | 93 | 0.88 ms | 0.42 ms | 1.7 ms |
| 4K25 10-bit, 8 tiles | 136 | 170 | 77 | 23 | 0.26 ms | 0.23 ms | 1.0 ms |

Times are of the processor, not of the clock. A sleep with the wake that ends it costs a thread of the console
10 to 13 us, and most of them were for nothing: after each superblock row of a tile a thread was woken, found
no task it could start and went to sleep again.

It is also fragile. Where the threads' walk through the frames stands is kept in several places that have to
agree (`first`, `cur`, `reset_task_cur`, the `cur_prev` and the error mark of each frame), and when they do not,
a frame that is ready is passed over and the parse stops for good. dav1d fixed two such cases, `2a0775ca` and
`575af25`, and this copy took both over; the test below found that the second one was missing. The queue has no
such state: what is ready is looked up when a thread asks.

**The queue.** Three kinds of work are left: a frame is set up; it gets the CDFs it loads, and its tiles are set
up; a tile is parsed. `PATCHES.md` ("The threads") says what is upstream's in it, which is all that decides when
a row may be parsed (AV1 7.9, 7.20, 5.11.21), and the module how it works. Three rules save the time:

- A tile stays on its thread until it is through or has to wait for the rows of a reference. A frame of one tile
  is in the queue three times and not at each of its rows.
- A thread is woken for a piece of work that is ready and that no thread is on its way to, and at no other time.
  The rows of a frame go up without the lock; it is taken behind them only when a tile waits for rows.
- A tile that has to wait waits for two superblock rows more than it needs. Two frames that go down side by side
  would otherwise wait for each other at every row.

With one frame in parse and several threads, the thread of the decode call ends the frame now: the host records
and submits it there and asks for its output image, as `rav1g.h` says of `Rav1gOutput::get_image`. With upstream's
scheduler a worker thread did so, with the lock of the scheduler held.

It is sized for the console's processor: no thread and no buffer more than before, and fewer sleeps, which are
what the idle state makes dear.

**Result.** The first 150 frames of the 40 Mbit/s stream on a laptop, as fast as they go: how often a thread
slept, and the same instructions (12.8 billion) to within 0.1 %.

| Threads / frames in parse | Before | With the queue |
| --- | --- | --- |
| 4 / 4 | 4,143 | 2,078 to 2,383 |
| 4 / 2 | 11,002 | 4,887 to 4,956 |
| 4 / 1 | 11,394 | 5,135 to 5,200 |

On the console, paced playback in the idle state with 10 output images, processor time in ms a decoded frame (the
decoder: every thread of the test player but the one with its window):

| Stream | Worker threads before | now | The decoder before | now |
| --- | --- | --- | --- | --- |
| 4K60 10-bit, 40 Mbit/s | 21.7 | 20.6 | 25.2 | 23.9 |
| 4K50 10-bit, 46 Mbit/s | 22.4 | 20.8 | 25.9 | 24.1 |
| 4K50 8-bit | 7.2 | 5.9 | 9.6 | 8.2 |
| a 4K film, 24 frames a second, 8 tiles | 21.6 | 21.3 | 25.1 | 24.8 |
| another one, 1 tile | 11.5 | 10.5 | 14.3 | 13.2 |
| 4K25 10-bit, 8 tiles | 15.2 | 14.8 | 17.9 | 17.6 |

No frame was late with either, and the checksums of the 17 streams of the console's list are right.

**Checks.**

- `parse_tasks/tests.rs`: the order of the work, what a frame and a tile wait for, how many threads are woken,
  which of them a flush waits for, and the rows of a frame of several tiles.
- `crates/rav1g-parse/tests/threads.rs`: 32 random streams, whose frames load each other's CDFs, project each
  other's motion vectors and read each other's segment ids, in up to several tiles and with frames that the sink
  fails in a tile or at their end, are parsed by one thread and in 14 other ways: 2 to 8 threads, 1 to 4 frames
  in parse, with and without a tile that keeps its thread, some with a flush in the middle, and with threads that
  are held up at random. Every frame has to have the same blocks, coefficients and records, and every call of the
  sink has to come when `ParseSink` says, and on the thread it says. About 8,000 frames, of which some 400 wait for
  the rows of a reference and some 800 for CDFs.
- That test notices what it is for. It fails with a tile that does not wait for the rows of a reference, or only
  for those of one tile of it, with a frame that does not wait for its CDFs, a frame that is sent without waking
  a thread, a flush that does not wait for the threads, and a parser that is closed without the end of its
  threads; and it hung with upstream's scheduler until `575af25` was in it.

### The block lists in batches (2026-12-23)

The lists of a tile, which a thread with nothing to parse counts [behind the entropy
decoder](#the-block-lists-behind-the-entropy-decoder-2026-11-21), are handed over every 256 luma rows
(`LIST_BATCH` of `rav1g_parse::sink`) and not every superblock row.

A hand-over wakes a thread, and that costs 10 to 13 us of processor time on the console, as much as the lists of
a row of 64 themselves in a 4K frame with few bits (0.35 ms a frame of the 4K50 8-bit stream, 34 rows; 1.7 ms of
the one with 40 Mbit/s, 50 us a row). The batches are counted from the end of the tile, whose thread counts the
last one itself, behind the CDFs it saves: the thread that took up the one before has had the time of a whole
batch for it. A batch that nobody took up by the next is counted with it by the tile's thread, so the lists lag
two batches at most. That is what the size is for: the records of two batches of the 40 Mbit/s stream are 270 KB
and fit the second level cache of a core of the console (512 KB).

**Result.** The first 150 frames of the 40 Mbit/s stream on a laptop, as fast as they go: how often a thread slept.

| Threads / frames in parse | Upstream's scheduler | The queue, a hand-over a row | In batches |
| --- | --- | --- | --- |
| 4 / 4 | 4,143 | 2,078 to 2,383 | 822 to 894 |
| 4 / 2 | 11,002 | 4,887 to 4,956 | 1,802 to 1,823 |
| 4 / 1 | 11,394 | 5,135 to 5,200 | 1,591 to 1,660 |

On the console, as in the section before (two launches with the batches), ms a decoded frame:

| Stream | Worker threads: a hand-over a row | in batches | The decoder: a hand-over a row | in batches | with upstream's scheduler |
| --- | --- | --- | --- | --- | --- |
| 4K60 10-bit, 40 Mbit/s | 20.6 | 20.3, 20.5 | 23.9 | 23.7, 24.0 | 25.2 |
| 4K50 10-bit, 46 Mbit/s | 20.8 | 20.4, 20.1 | 24.1 | 23.9, 23.5 | 25.9 |
| 4K50 8-bit | 5.9 | 5.6, 5.6 | 8.2 | 7.9, 7.9 | 9.6 |
| a 4K film, 24 frames a second, 8 tiles | 21.3 | 21.0, 20.9 | 24.8 | 24.5, 24.3 | 25.1 |
| another one, 1 tile | 10.5 | 9.9, 10.0 | 13.2 | 12.6, 12.7 | 14.3 |
| 4K25 10-bit, 8 tiles | 14.8 | 14.4, 14.5 | 17.6 | 16.9, 17.0 | 17.9 |

No frame was late, and the checksums of the 17 streams are right.

**Tried and not kept.** The lists on the tile's own thread, superblock by superblock, which needs no hand-over at
all: 0.2 to 0.5 ms more processor time a frame on the console, not less, and the parse of a frame took 0.3 to
2.2 ms longer, which the frames that load its CDFs wait for.

**Checks.** Two unit tests of the sink: at which rows a tile hands its lists over, for superblocks of 64 and 128
and tiles that are cut, and that a batch nobody takes up is counted with the next. The lists of the 255 streams of
the conformance set are the same.

### What only the second pass read (2026-12-23)

With more than one frame in parse, upstream reads a frame twice: the first pass parses it, the second one
reconstructs it from what the first has kept. This copy never had the second pass, but it still kept some of what
is for it: the context above the tiles and the rows of motion vectors twice, the lowest row that each superblock
row predicts from, the loop restoration units of each 128x128 area, the transform sizes at the edges of the tiles
and the limits of the loop filter, and 250 KB of prediction buffers for each thread. That is gone now, 780 lines,
and with it the state of the pass that `decode_sb` and `decode_b` took along (`PATCHES.md`, `decode.rs`,
`internal.rs`, `lf_mask.rs`, `refmvs.rs`).

It is less code and memory more than time: 0.2 % fewer instructions for the first 150 frames of the 40 Mbit/s
stream (12.86 to 12.83 billion), and 4 MiB less for `rav1g-parse-check` with 4 threads and 4 frames in parse
(229 to 225 MiB). The parse digests of the 255 streams of the conformance set are the same.
