# rav1d in rav1g: what is here and what was changed

This directory is a copy of [rav1d](https://github.com/memorysafety/rav1d), the Rust port of dav1d, at
the commit `UPSTREAM` names (`2e7216c`, version 1.1.1 in its `Cargo.toml`, 212 commits behind the tag
`v1.1.0`). rav1g uses its **parse pass**: the code that reads an AV1 stream down to blocks, motion
vectors and coefficients. The pixels are made by rav1g's compute shaders. The design, and the
measurements that led to it, are in `docs/phase2-rav1d.md` of the repository.

Licence: BSD 2-Clause, `COPYING` (VideoLAN, the dav1d authors and the Internet Security Research
Group); `doc/PATENTS` is the patent licence of the Alliance for Open Media that upstream carries;
`THANKS.md` and `README.md` are upstream's. The packages of rav1g that contain this code carry
`COPYING`.

## The rule

Changes only take away, or route what the parse pass reads to the application, or are upstream's own
fixes and optimisations: those of dav1d's later versions (rav1d follows dav1d 1.5.1) that read every
stream the specification allows exactly as before, each with the dav1d commit it follows (the section
"From dav1d" below). Nothing here changes how a syntax element is read; a fix may refuse a stream the
specification does not allow. One change reads less than upstream and refuses less: a frame that
names a reference slot no frame has been decoded into is skipped instead of failing the data (the
section "Random access" below). Two are written anew: the loops that read the coefficients of a transform
block, which take a third to a half less time than upstream's for the same data (the section "Coefficients"
below), and the worker threads with the queue of what they do, which know the one pass that is left here
(the section "The threads" below). One is about damaged data only: a lost frame empties the reference slots
it was to refresh, and the data behind the damage is parsed on (the section "Lost frames" below). Two changes
are switches of `ParseSettings` that are off unless the application sets them: the loop filter masks left out
(the row of `decode.rs` below), and a tile kept on its thread ("The threads"). rav1g sets both unless it is
told not to (`rav1g_parse::options::ParseOptions`, `-parseopt none` in its tools). An update to a newer
upstream is then: copy the files again, apply the list below again, run the two checks at the end.

**More than one frame in parse** (`ParseSettings::frames`, upstream's frame threads; step 4 of the
design). Which frames are in parse together and what a frame waits for is upstream's with any number of
them: the frame contexts, which are used in turn, the CDFs a frame loads, the rows of its references. The
threads that do the work are rav1g's ("The threads" below). What changed besides is what stands between
upstream and an application that takes the parse and not the pictures, four things, each in the rows below:
no lock of the threads is held while the sink sets a frame up (`decode.rs`); a frame that is shown again
takes no frame context (`obu.rs`); the data that is sent is parsed to its end without a picture being taken
(`parse.rs`); the operating point can change (`internal.rs`).

**The threads** (`src/parse_tasks.rs`; AV1 5.9.15, 7.9, 7.20). Upstream's scheduler (`thread_task.rs`, dav1d's)
has thirteen kinds of tasks for two passes over a frame and the filters behind them, hands every superblock
row on from task to task, and has a list of tasks for each frame through which a thread without work walks.
Three kinds of work are left in the parse: a frame is set up; it gets the CDFs it loads, and its tiles are
set up; a tile is parsed. So this copy has a queue of its own for them.

- What is upstream's: a tile parses a superblock row when the rows of the references are there whose motion
  vectors it projects or whose segment ids it reads, and only of those; a reference that has failed fails the
  frame, named or not; the CDFs of a frame go to the frames that load them when the tile of
  `context_update_tile_id` is through; the oldest frame comes first, and in it the tile that is furthest up.
- A thread stays with a tile until the tile is through or has to wait for a reference
  (`ParseSettings::tile_keeps_thread`; without it the tile goes back into the queue after every superblock row,
  as with upstream, whose own path for a tile that goes on is never taken: it asks whether the next row is
  ready before it says that the last one is). A tile that has to wait does so for two superblock rows more
  than it needs (`ROWS_AHEAD`), or its thread would sleep and be woken at every row of two frames that go
  down side by side.
- A thread is woken for a piece of work that is ready and that no other thread is on its way to, and at no
  other time. The rows of a frame and the CDFs it has saved go up without the lock. It is taken behind the rows
  only when a tile waits, and behind the CDFs once a frame.
- A panic of a worker thread is caught (`run_worker`): upstream lets the thread end, and whoever waits for the
  frame it worked on waits for ever. Here the context is marked broken (`rav1d_context_broken`): the thread that
  sends data stops waiting and gets an error, the other threads take no more work, and the sink is told
  (`ParseSink::broken`), whose own waits may be for that frame; a flush does not wait for the thread, so that
  the context can be closed. The caller of `Parser::send` that catches a panic of the call does the same with
  `Parser::set_broken`. A panic is a bug, of the parser or of the sink; a damaged stream is an error as before.
- Work of the sink for an idle thread (rav1g's block lists behind the entropy decoder): a thread that finds
  nothing in the queue asks the sink for work (`ParseSink::idle_work_pending`, `idle_work`) before it sleeps, and
  a tile's thread wakes one that sleeps when a row has left work at the sink. At the end of a tile, behind the
  CDFs it saves, its thread tells the sink so (`ParseSink::tile_finish`) before the frame can end.
- With one frame in parse the threads only parse its tiles, and the thread that sends the data ends the frame,
  without the lock (`rav1d_decode_frame`). With upstream's scheduler the thread of the last tile does so, with
  the lock held, and the end in `rav1d_decode_frame` comes second and finds nothing left to do.
- Closing the parser waits for the end of the threads (upstream lets them end on their own).

The parse does not depend on any of it: `crates/rav1g-parse/tests/threads.rs` holds random streams, whose frames
load CDFs, project motion vectors and read segment ids across frames, against the parse by one thread. What it
gains: `docs/phase2-rav1d.md`, "The queue of the one pass".

`upstream_diff.sh <checkout of rav1d at the commit>` holds the directory against upstream: every file
is upstream's byte for byte, or one of the eighteen changed files below, or one of the ten files of
rav1g (`PATCHES.md`, `UPSTREAM`, `upstream_diff.sh` and those of "Added" below). It writes the diff of the
changed files (+2263 −6634 lines) for a review. CI runs it (job `rav1d`), and so does `testing/precheck.sh`.

Size: 72 files, 1.5 MB, 40,600 lines here; upstream has 1,364 files (296 under `src`, 329,000 lines
there).

**Random access** (AV1 7.6; rav1g's `docs/integration.md`, "Starting in the middle of a stream"). A
decoder that starts at a random access point in the middle of a stream (a delayed random access point,
the hidden intra-only refresh point of an open GOP) meets frames that name reference slots no frame has
been decoded into. Upstream fails the data for each: in the frame header (`parse_refidx`,
`parse_frame_size`, `parse_skip_mode` take the header of the slot), in `rav1d_submit_frame` (the slot has
no picture), for a `show_existing_frame` of an empty slot, and for every frame header before the first
sequence header. Each error drops the rest of its data, and an application that fails a stream on a
decode error fails it there. Here the context keeps the spec's RefValid (6.8.2, 7.20), a bit a slot
(`Rav1dState::ref_valid`, `internal.rs`): set for the slots a frame refreshes when it is submitted (also
when it is lost, which is corruption and fails the frames that name the slot: "Lost frames" below), for all
of them by a `show_existing_frame` of a key frame (7.21), cleared by a sequence header that differs from
the one before or cannot be read, and by a flush. `parse_frame_hdr` (`obu.rs`) stops at `ref_frame_idx` when one of the
seven slots is not valid (all eight with `frame_refs_short_signaling`, whose references follow from the
order hints of every slot, 7.8), and at `frame_to_show_map_idx` of a slot that is not valid; the rest of
the header depends on the frames of the slots (their sizes, order hints, global motion) and is not read.
The frame is skipped (`skip_unreferenced`): the slots it would have refreshed are emptied and not valid,
so the frames that name them are skipped too, its tile groups and redundant frame headers are dropped
until the next frame header, temporal delimiter or new sequence header, or the end of the data
(`Rav1dState::skipping`), and the sink
is told (`ParseSink::skip`, which an application needs to let go of its own slots). A frame header
before the first sequence header is skipped the same way. The skip is in rav1d and not in rav1g's host
because the host sees a frame only at `frame_begin`, behind the header parse and the reference checks of
`rav1d_submit_frame` that fail first, and because only the parser knows where the skipped frame's OBUs
end. A skipped frame takes no frame context and nothing waits for it. In an undamaged stream decoded from
its start, which is a shown key frame (7.5), every slot is valid from the first frame on and nothing is
skipped: the frames that are decoded, and how, are upstream's.

**Lost frames** (rav1g's `docs/integration.md`, "When a stream is damaged"; the rule, what it does not see
and its tests: `docs/phase2-rav1d.md`, "Lost frames"). Upstream ends the data at the first error and keeps
its state. Only a frame whose parse fails empties the reference slots it was to refresh; one that is lost in
another way leaves them with the frames it was to replace, and the frames behind it are predicted from those.
Here every error of `parse_obus` (`obu.rs`) says what is lost with it (`Loss`): the reason (`ParseLoss` of
`parse.rs`), the slots, and the header of the lost frame when it was read. `lose` empties these slots, all
eight when the header was not read as far as to say which, keeps the header in them for the frames whose
references follow from the order hints of the slots (7.8), drops the rest of the frame, and tells the sink
(`ParseSink::lost`). RefValid is set for the slots the frame was to refresh for certain. Three frames
are lost that upstream decodes or passes over: one that has not got all its tile groups when the next frame
header, temporal delimiter or new sequence header comes, or the end of the data (`lose_unfinished_frame`,
`rav1d_end_data`); one whose header ends early (upstream reads zeros behind the end of the data, and tells it
from the trailing bits or the tile group behind it); one that names a slot whose frame was lost without a
header (`FrameHdr::Lost`; upstream fails the data in `parse_frame_size`). The data behind the error is parsed
on: `rav1d_parse_obus` returns the length of an OBU also when it cannot be used, and `None` when what follows
cannot be found (the size of an OBU) or read (a sequence header: the parser has none from there on, and
the frames up to the next one are skipped). `Parser::send` returns the first error of the data
(`Rav1dState::failed`). In data without an error the only step of this that runs is the check that a frame
header does not end early.

**The flush** (`Parser::flush`, rav1g's `rav1g_decoder_flush` for a seek; AV1 7.5, 7.6). Upstream's
`rav1d_flush` as it is: the frames in parse are dropped where they are (the worker threads stop at
their next superblock and park), every slot is empty and RefValid 0. `Parser::flush` (`parse.rs`, a
file of rav1g) keeps across it what upstream forgets (`dav1d_flush` too): the sequence header and the
HDR metadata that goes with it (content light level, mastering display), so that a stream whose
sequence header is only in the codec data of its container decodes again from the next random access
point; a sequence header that comes again and is the same is no new sequence. Until interface version 4
`Parser::flush` waited for the frames in parse instead, and nothing called it. A frame the flush drops
ends at the sink with `frame_end(.., false)` on the thread of the flush, maybe without the `tile_finish`
of the tiles it had not parsed through (`ParseSink`): rav1g's sink takes those tiles' block lists out of
its queue there (`crates/rav1g-parse/src/sink.rs`), and its host lets a tile that waits for room in its
pools go (`Pools::set_flushing`), so that every worker parks.

**Why a frame failed** (rav1g's `PARSE FAILED` line and error detail, docs/integration.md "When the parse
of a frame fails"). Every check of the parse pass that ends a frame's parse with an error names its reason
(`ParseError` of `parse.rs`: the symbol decoder read past the tile data, a tile size larger than the
data, an intra block copy vector into the superblock in parse, a 4:2:2 partition, no room at the sink, a
reference or the CDFs from a frame that failed, memory, a flush) and the tile and 4x4 position where it
was, in one word of the frame (`Rav1dFrameData::parse_failure`, the first check wins), and the sink gets
it in `ParseSink::frame_failed` right before the frame's `frame_end`. The checks, what they read and
what they decide are upstream's: the word is written behind a check that has failed, reset when a frame
is submitted, and read when the frame ends, so a frame whose parse is good pays one store. A frame comes
with the reference slots as the parser has them (`ParseFrame::slots`: RefValid, the order hint and size
of each slot's frame, for the report). Upstream's own log (`writeln!(c.logger, ..)`: "Error parsing frame
header", ...), which nobody received here, goes to the sink a line at a time (`ParseSink::log`,
`Rav1dLogger::Sink` of `log.rs`).

**Coefficients** (`src/coef_tokens.rs`; AV1 5.11.39, 8.2.6, 8.3.2, 7.12.3). Upstream's `decode_coefs_class`
follows dav1d: an assembly function for each token, and before it the context from the tokens around the
position. Here the tokens, their signs and the coefficients are two loops of rav1g's that keep the state of
the symbol decoder in registers (`MsacWindow` of `msac.rs`) and have the context of a position ready when they
come to it: a token that is not zero, one of four at 40 Mbit/s and one of five in a film, adds itself to the
five positions that have it as a neighbour. They read bit for bit what the assembly reads: the state after a
block, the CDFs and the coefficients are the same, also at the end of the data. The tests of the module hold
them against the text of the specification with random data and CDFs, the digests of the conformance set
against the parser before. The assembly still reads every other symbol, and the last token of a block. How they
were made and what they cost: `docs/phase2-rav1d.md`, "The coefficient loops in registers".

## Not copied

- Everything outside `src` except `Cargo.toml`, `build.rs`, `rustfmt.toml` and the notices: the tests
  and their data, the tools (`dav1d` command line), the examples, the C headers, CI, meson files.
- `src/riscv`, `src/loongarch`, `src/ppc`, `src/arm/32` and all of `src/x86` and `src/arm/64` except
  `msac` and `refmvs` (and their shared headers `src/ext/x86/x86inc.asm`, `src/arm/asm.S`,
  `src/arm/asm-offsets.h`, `src/arm/64/util.S`): the assembly of the pixel code.
  `src/x86/cpuid.asm` is not needed either: the CPU features come from the `raw-cpuid` crate.
- The pixel code: `cdef.rs`, `cdef_apply.rs`, `fg_apply.rs`, `filmgrain.rs`, `ipred.rs`,
  `ipred_prepare.rs`, `itx.rs`, `itx_1d.rs`, `lf_apply.rs`, `loopfilter.rs`, `looprestoration.rs`,
  `lr_apply.rs`, `mc.rs`, `pal.rs`, `wedge.rs`, `pic_or_buf.rs`. Of `filmgrain.rs` the generation of the
  grain templates (`generate_grain_y_rust`, `generate_grain_uv_rust`, 4:2:0) is in the host of rav1g,
  `crates/rav1g/src/host/grain_template.rs`, with this licence in its header: the decoder makes the
  templates on the CPU and applies the grain on the GPU.
- `thread_task.rs`, the scheduler ("The threads" above).
- `rust_api.rs`, the safe wrapper around the C API.

## Changed files

| File | Change |
| --- | --- |
| `Cargo.toml` | The package as a library of this workspace: `rlib` only, not published, no profiles and no workspace of its own; the features are `asm`, `bitdepth_8`, `bitdepth_16`. The dependencies are upstream's. Rust 1.88 for `std::hint::select_unpredictable` (upstream 1.85). |
| `build.rs` | Assembles `msac` and `refmvs` for x86-64 (NASM) and aarch64 (cc) and falls back to pure Rust on other targets. The symbols get the prefix `rav1g_dav1d` instead of `dav1d` (`private_prefix` of `config.asm` / `PRIVATE_PREFIX` of `config.h`), so that an application can link dav1d or rav1d next to this copy. |
| `src/msac.rs`, `src/refmvs.rs` | The names of the assembly functions with that prefix. `msac.rs`: the state of the symbol decoder as three values for a loop that keeps them in registers (`MsacWindow`, `MsacContext::window`, `set_window`, `refill`), and whether the processor has AVX2 ("Coefficients" above). In `refmvs.rs` the candidate list search (`rav1d_refmvs_find`) is replaced by the branchless register-held search in `refmvs_find.rs` (AVX2 and scalar, dispatched via `Rav1dRefmvsDSPContext::find`), and the rows of motion vectors a frame keeps are there once: with more than one frame in parse upstream has them a second time for its second pass (400 KB a frame at 4K). |
| `src/ctx.rs` | `CaseSet` matches the length of a context update once and calls the closure with that length as a constant (dav1d's `case_set` switches once); upstream matched it again for every array. The closures that write the contexts (`decode.rs`, `recon.rs`) are `#[inline(always)]`, so each array is one store of its size. |
| `src/env.rs` | `BlockContext` without `uvmode`, the chroma mode of the edges: upstream's reconstruction read it, the parse does not (`decode.rs` no longer writes it). |
| `src/cpu.rs` | Without `dav1d_set_cpu_flags_mask` (C API) and without the number of processors (see `lib.rs`). `CpuFlags::AVX2` is AVX2 with BMI1 and BMI2, as dav1d's flag, and LZCNT; upstream asks for AVX2 alone. |
| `src/in_range.rs` | `InRange::const_get`, for the tables that are computed from the scans. |
| `src/lf_mask.rs` | Without the limits of the loop filter for its levels (`Av1FilterLUT`, `rav1d_calc_eih`) and the loop restoration units of the 128x128 areas (`Av1Restoration`), which the reconstruction pass reads. |
| `src/log.rs` | `Rav1dLogger::Sink`: the text of each `write!` of the log goes to a function, which `Parser::new` points at the sink (`ParseSink::log`, "Why a frame failed" above). Upstream's three kinds of logger are as they were. |
| `src/tables.rs` | Without the nine `#[no_mangle] dav1d_*` tables of the pixel assembly. `DAV1D_LO_CTX_OFFSETS` is dav1d's three tables of 5x5 (upstream makes three of 32x32 from them): the tables of `coef_tokens/tables.rs` come from it. |
| `src/lib.rs` | Without the C API (the 19 `dav1d_*` functions) and the modules above; no film grain. Without the queue of pictures (`rav1d_send_data`, `rav1d_get_picture`, `gen_picture`, `output_picture_ready`, `output_image`, `drain_picture`): `Parser::send` reads the data (`src/parse.rs` below). `rav1d_open` takes the sink and the two switches of `ParseSettings`. The number of threads and of frames in parse is what the application says (0 is 1): upstream takes the number of processors and its square root, which on Windows are two imports the library does not have otherwise. A crate-level `allow` for the code the removals leave unused, so that the files stay close to upstream. `pub mod parse`, `pub mod levels`. |
| `src/internal.rs` | Without the pixel DSP tables, the film grain task data and the buffers of the reconstruction pass (blocks, coefficients, palette indexes and colours per frame; CDEF and loop restoration line buffers), without what else only that pass reads (its place in each tile, the lowest rows that blocks predict from, the limits and tile edges of the loop filter, the loop restoration units, the steps of the super-resolution), and without the two fields of the state that only the queue of pictures used (`cache`, `drain`). The scratch memory of a thread has the palette and the transform types of the block it reads, 6 KB; upstream's has the buffers of the predictions too, 250 KB. The context has the sink and the parse switches; a frame has its number at the sink. The operating point of the context is a number an application may change (`Parser::set_operating_point`); it is read where upstream reads it, at a sequence header. The context has the queue of `parse_tasks.rs` (`workers`) in place of upstream's threads and tasks, and a mark for "a worker thread ended with a panic" (`broken`, "The threads" above). The state has RefValid of the slots (`ref_valid`) and the mark of a skipped frame (`skipping`), "Random access" above, and the first error of the data (`failed`), "Lost frames" above. A frame has the word of its first parse error (`parse_failure`, "Why a frame failed" above). The CDEF indexes have an array of their own (`Rav1dFrameContextLf::cdef_idx`), because the loop filter masks upstream keeps them in are not allocated with `ParseSettings::lf_masks` off. The state keeps the motion vector arrays of the frames so far (`mvs_pool`, see `decode.rs`). A task context has the memory of the coefficient loops (`TokenScratch`) in place of upstream's coefficients of a block (`Cf`) and the levels in the scratch, which the palette shared. |
| `src/obu.rs` | The sink sees a sequence header before the parser takes it and can refuse it, and it is told when a frame header shows the frame of a reference slot (`show_existing_frame`), before the slots are updated. Nothing of the reading changes. With more than one frame in parse upstream appends the picture of such a header to its queue of pictures: it takes the next frame context and waits for the frame that had it, so a stream that shows a hidden frame in every other temporal unit never has two frames in parse. Here the sink has been told, it keeps the order of the output itself, and the pictures are not used: a shown frame takes no frame context and waits for nothing. The sink is given two things upstream reads and an application wants as they are: with a sequence header the three code points of its colour description as they are coded (the header keeps them as enums, in which a value the specification reserves is "unspecified"), and with a shown frame the HDR metadata the parser has at that header (content light level, mastering display), which is what upstream attaches to the picture it outputs. A frame that names a reference slot no frame has been decoded into, a `show_existing_frame` of such a slot and a frame header before the first sequence header are skipped, not failed ("Random access" above: `parse_frame_hdr` returns `FrameHdr::Skip`, `skip_unreferenced`, `ref_valid`); the frame id of a slot that is not valid is not checked against the header (`parse_refidx`). An error loses its frame, with the slots the frame was to refresh, and not the rest of the data ("Lost frames" above: `Loss`, `lose`, `lose_unfinished_frame`, `rav1d_end_data`). |
| `src/decode.rs` | The parse pass only. A block is handed to the sink when its mode info is read, and its coefficients are read right behind it (upstream stores the block and reads the coefficients in the same pass; the second pass reconstructs). The palette index map goes to the sink as it is read (upstream packs it for the second pass). The sink is told when a frame, a tile and a superblock begin and end, and a frame comes with the HDR metadata upstream attaches to its picture; the loop restoration units of a superblock are collected for it. No reconstruction, no bookkeeping of the lowest pixel a block predicts from, no pixel buffers, and no second pass: `decode_sb` and `decode_b` take the state of the tile they read instead of the pass, and the context above the tiles is there once. A loop restoration unit is read into a value and not into the units of its 128x128 area, and the values that the first one of a tile refers to (`RefLrWiener`, `RefSgrXqd`) are set as the specification says (AV1 5.11.2). The reference handling, the CDF updates and the motion vector storage are upstream's, but for two things: a frame takes a motion vector array that no frame holds any more instead of a new one (`pooled_mvs`; not cleared, because the parse writes every place a later frame reads, and a frame that fails empties the slots its array would be read from), and only a frame that refreshes a reference slot saves its motion vectors. The sink says at the end of a frame whether the frame stands: a frame it could not take fails like a frame with damaged data (its reference slots are emptied, as upstream empties them; with more than one frame in parse it gets the mark of a failed one, and the frames that name it fail). The parse of a superblock row of a tile is timed for the sink, when the sink has a clock. With `ParseSettings::lf_masks` off, the two calls that fill the masks and levels of upstream's loop filter for a block (`rav1d_create_lf_mask_intra`, `rav1d_create_lf_mask_inter`) are left out: the parse reads neither, and they are a quarter of the parse of a 4K frame with few coefficients; the masks and levels are not allocated then either (2.6 MiB for each frame in parse at 4K), and the CDEF indexes, which the parse reads, are in an array of their own. With more than one frame in parse, `rav1d_submit_frame` gives the lock of the queue back as soon as it has the frame context, and takes it again when the frame can be set up (`send_frame`). Upstream holds its lock to the end of the function, across the allocation of the picture; here the function calls the sink, which sets the frame up and may wait for room that the frames in parse give back, and their threads need that lock to go on (a wait for ever otherwise, and without the wait the parse of the other frames would stand still while a frame is set up). Nothing in between needs the lock: no thread works on the frame context. The two places that wait for a frame (the frame context in `rav1d_submit_frame`, the tiles in `parse_tiles`) stop waiting in a context that is broken and return an error. A frame tells the sink whether its tiles are parsed by the worker threads (`ParseFrame::tile_tasks`, more than one thread). The number the sink returns at a tile's begin is kept in the tile's state (`Rav1dTileState::sink_tile`, `internal.rs`) and comes with the tile's block, transform block, palette and superblock calls; a block's call has no palette colours (they come with its palette calls). Three writes of upstream's that only its reconstruction read are left out: the chroma mode of the edges (`uvmode`), the luma mode of an inter block in the mode context (read for `y_mode` of key and intra-only frames only, which have no inter blocks), and, unless `ParseSettings::lf_masks` is on, the mask of the blocks with coefficients for its CDEF (`noskip_mask`). The checks that fail a frame (an intra block copy vector into the superblock in parse, a 4:2:2 partition, a flush, the symbol decoder past the tile data, the trailing bits, a tile size larger than the data) record their reason before they return the error, `rav1d_decode_tile_sbrow` the place of an error that has none, and `rav1d_decode_frame_exit` gives the sink the frame's first one (`ParseSink::frame_failed`) before its `frame_end`; `rav1d_submit_frame` resets the word and gives the sink the slots (`ParseFrame::slots`). "Why a frame failed" above. |
| `src/recon.rs` | Reading of the coefficients and of the palette colours only. `rav1d_read_coef_blocks`, `read_coef_tree` and `decode_coefs` drop the unused `<BD: BitDepth>` generic and `bd_fn.read_coef_blocks` indirect call (`decode_coefs` is `#[inline(never)]` so all call sites share one copy in L1I), borrow `lcoef`/`ccoef` once per block, and use unaligned 64-bit loads for `get_skip_ctx`/`get_dc_sign_ctx` and direct sized stores for `fill_ctx_clamped`. `decode_coefs` asks the sink where the coefficients of a transform block go and has them written there dequantised, 32 bits each, in scan order: the DC coefficient here, the others and all tokens by the loops of `coef_tokens.rs` ("Coefficients" above), where `read_golomb` is now, too. The values and contexts are computed as upstream computes them; the checks that a dequantised coefficient stays below `cf_max` (or 24 bits with a quantiser matrix) are debug asserts, as in dav1d. A transform block the sink has no room for records its reason (`ParseError::SinkNoRoom`) at the block's luma position. |
| `src/picture.rs` | A picture has no samples: each plane is the smallest piece of memory a plane can be. Pictures remain the handles of the reference bookkeeping. Their progress is one value, the rows that are parsed; upstream has a second one for the reconstruction. |

## From dav1d

Fixes and optimisations of dav1d after 1.5.1 (the version rav1d's assembly and logic follow), ported to
the Rust of this copy. They are listed here and not in the rows of the files above, which are rav1g's own
changes. What dav1d changes in its scheduler (`thread_task.c`, and the scheduler's state in `dav1d_flush` and
`dav1d_submit_frame`) has nothing to go to here ("The threads" above).

| dav1d commit | File | What |
| --- | --- | --- |
| `f8ab763d` (master) | `src/obu.rs` | A frame wider or higher than the sequence header's `max_frame_width_minus_1 + 1` or `max_frame_height_minus_1 + 1` is an error of its frame header, both for a coded size (`frame_size_override_flag`, AV1 5.9.5) and for a size taken from a reference (`found_ref`, 5.9.7): a requirement of conformance (6.8.4). |
| `028ea64c` (1.5.5) | `src/refmvs.rs` | The temporal candidates of `rav1d_refmvs_find` (AV1 7.10.2.5, 7.10.2.6): a run of identical records of the projected motion field is one call of `add_temporal_candidate` with the weight of the run (2 per record) instead of one call per record. The stack, its order, its count and the contexts are the same; the comment at the loop has the argument. |
| `705f3cc`, `5f67765`, `df3e7b9` | `src/refmvs.rs`, `src/env.rs`, `src/decode.rs` | Small `refmvs` / context cleanups from dav1d. |
| `9af5ae4` (1.6.0) | `src/x86/msac.asm` | Fold the CDF count increment into the vector store (`paddw`/`pinsrw`) in `adapt4`, `adapt8` and `hi_tok`, removing the overlapping 2-byte store-to-load forwarding stall. |
| `4e3ab21` (1.6.0) | `src/arm/64/refmvs.S` | Use unsigned pointer comparisons (`b.hs`/`b.lo`) in `save_tmvs_neon` (AV1 7.9.2). |
| `f38aa47` (1.6.0) | `src/recon.rs`, `src/decode.rs` | Branchless conditional sign negation for DC coefficients (`decode_coefs`, AV1 5.11.39) and motion vector components (`read_mv_component_diff`, AV1 5.11.33). |
| `2f57632`, `171b2fd`, `1fa8265`, `30ba9be`, `87527f7`, `fb8e108`, `30ef84e` (1.6.0) | `src/cdf.rs`, `src/decode.rs`, `src/recon.rs`, `src/coef_tokens.rs`, `src/coef_tokens/tables.rs` | Shrink `CdfContext` and `DEFAULT_CDF` by dropping unused entries (`interintra`, `interintra_mode`, `motion_mode`, `obmc`, `use_filter_intra`, 64-point chroma `eob_base_tok`/`base_tok`/`eob_hi_bit`, 1D `base_tok` above 16x16, and the two leading `eob_hi_bit` slots) and deduplicating `dc_sign` out of per-qcat `CdfCoefContext` into `CdfModeContext`. |
| `8d2a546`, `6e13716` (1.6.0) | `src/obu.rs` | Reject tile groups with `tg_end >= cols * rows` (AV1 6.10.1), and add the `+ 2` offset to `major_level` in reduced still picture headers (AV1 5.5.1). |

## From Deckard

The Deckard patch series for dav1d 1.5.5 (`patches/dav1d` of https://github.com/timsoret/deckard-ffmpeg) is
under dav1d's licence, BSD-2-Clause.

| Patch | File | What |
| --- | --- | --- |
| `0007-x86-refmvs-load-tmvs-avx2` | `src/x86/refmvs.asm`, `src/refmvs.rs` | `load_tmvs` for AVX2 (AV1 7.9.2, 7.9.3), where dav1d has SSE4.1. Adapted to the 32-bit distances of this copy (`mfmv_ref2cur`, `mfmv_ref2ref`). The test in `refmvs.rs` holds both assembly versions against the Rust one. |

## Added

- `src/coef_tokens.rs`, `src/coef_tokens/tables.rs`, `src/coef_tokens/tests.rs`: the coefficient loops, what
  they look up, and their tests ("Coefficients" above).
- `src/refmvs_find.rs`, `src/refmvs_find/tests.rs`: branchless register-held motion vector candidate search
  (AV1 7.10.2, AVX2 and scalar) and its randomized equivalence tests.
- `src/parse_tasks.rs`, `src/parse_tasks/tests.rs`: the threads and their queue ("The threads" above).
- `src/parse_stats.rs`: the times of each frame of the frame-parallel parse, for `rav1g-parse-check -time
  -frametimes`: its wait for a frame context in `rav1d_submit_frame`, its setup, the wait for the CDFs it
  loads and the setup of its tiles, the parse of its tiles, and the time without a tile running after one was
  held back for the rows of a reference. The hooks are in `decode.rs` (`rav1d_submit_frame`,
  `rav1d_decode_frame_exit`), `parse_tasks.rs`, a field of `Rav1dFrameContextTaskThread` (`internal.rs`) and
  `pub mod parse_stats` (`lib.rs`). They are off unless the tool switches them on (one relaxed load of a flag
  each), and they decide nothing.
- `src/parse.rs`: the interface to the application. `ParseSink` is called per sequence header, frame,
  shown reference slot, skipped frame (`skip`, `ParseSkip`), lost frame (`lost`, `ParseLoss`), tile, block,
  coded transform block, palette plane and superblock; `Parser` takes the temporal units of a stream; `ParseSettings` has its threads, the frames in parse and the two
  switches above. `Parser::send` reads the data OBU by OBU to its end (`rav1d_parse_obus`), with one
  and with several frames in parse, and drops the picture of each frame. It does not go through
  upstream's queue of pictures (`rav1d_send_data`, `rav1d_get_picture`, not in this copy), which is made
  for an application that takes them in the order of the stream: a picture that is ready stops the
  parse of the data until it is taken, and with several frames in parse the second call for a picture
  in a row waits for all of them and the error of an earlier frame comes back in place of a picture,
  with which the rest of the data would be dropped. How a frame's parse ended is told to the sink
  (`frame_end`). `Parser::wait` waits until no frame is in parse and keeps the state of the stream;
  `Parser::set_operating_point`, `Parser::frames` and `Parser::broken` are what their names say. A frame and a shown slot come with the place of their OBU in the data
  that was sent (`data_left`, which `Parser::send` sets for each OBU), for an application that
  decides itself which frame of a temporal unit is output, and a frame with the bytes of its tiles
  (`tile_bytes`), for one that sizes its memory by them. `ParseColorCodes` (with a sequence header)
  and `ParseHdrMetadata` (with a frame and a shown slot) are what the stream says about its colour, for
  the application to pass on: the parse does not use them. The data behind an error is parsed on, and
  nothing of the data of a call stays with the parser.
  The report of a frame that fails ("Why a frame failed" above): `ParseError`, `ParseFailure`,
  `ParsePlace`, the word that holds the first one of a frame (`FailureCell`), `ParseSlot`,
  `ParseSink::frame_failed` and `ParseSink::log`.
- `PATCHES.md`, `UPSTREAM`, `upstream_diff.sh`.

## Checks

- `upstream_diff.sh`, above.
- Upstream itself at this commit, unchanged, decodes the conformance streams of rav1g to their
  reference md5 on Linux (CI job `rav1d`): the base the changes start from is right.
- The changed parser against the entropy decoder of libaom on the same streams, every block, transform
  block and coefficient (`tools/rav1g-parse-check`, CI job `parse-check`), and the tests of the parser's crates
  (the same job), among them the parse by several threads against that by one.
