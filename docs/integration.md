# Integrating the decoder: seeking, the image pool, the device

Answers to the questions of an application that plays streams with the decoder through `rav1g.h`,
first asked for Bale's provider (2026-11-18). The contract is the header; this is how to use it.

## Seeking: flush, and go on with the same decoder

A seek is `rav1g_decoder_flush` (`Decoder::flush`; interface version 4, AV1 7.5 and 7.6): the decoder
forgets the stream and starts again at the next random access point, as `dav1d_flush` does for dav1d,
with the same decoder:

1. Let a `get_image` that waits return non-zero (the decoder may be waiting in it for an image the
   renderer holds), and stop sending samples.
2. `rav1g_decoder_flush`, between two calls of the decoder. Every frame in parse is dropped where it is
   (the parse threads stop at their next superblock), every frame that waits for its submission is not
   recorded (no image is asked for), and every frame on the GPU is not handed over: its image comes back
   through `unused` when the GPU is through with it, on the decoder's completion thread. Once the call
   has returned, no frame given to the decoder before it reaches `frame`. `end_of_frames` is not called
   (nothing was handed over; the return is the end). The result is `RAV1G_STATUS_OK`: the errors of the
   dropped frames are not returned, a flush is not a failure (an error only for a decoder that stopped
   with a panic, before the flush or in it, and decodes nothing any more).
3. Send the temporal units from the new place, from a key frame or another random access point. The
   reference slots are empty: no frame has been decoded into any of them (RefValid 0, 7.20), so the
   frames that name a slot no frame was decoded into since are skipped, as at a start in the middle of
   a stream ([next section](#starting-in-the-middle-of-a-stream-av1-76-random-access)): exactly the
   frames a new decoder started there puts out. The sequence header and the HDR metadata that goes with
   it are kept, so a stream whose sequence header is only in the container's codec data (Matroska's
   `av1C` configOBUs) decodes without it; passing it again in front of the first unit does no harm (the
   same sequence header is no new sequence).

Kept besides: the device buffers (0.5 GiB at 4K), the pipeline states, the threads, the settings, the
count of skipped frames. A `SKIPPED` line for the frames skipped before the flush is written at the flush.

What it costs (sized for the CPU limit: the call runs on the application's decode thread). Nothing is
allocated, no buffer or pipeline is touched, no GPU work is waited for: the GPU frames in flight (at most
one a pipeline slot and two `show_existing_frame` copies) finish behind the call and only their images
come back. The call waits for three things, and a log line that is not an error has each
(`FLUSH <n>: the parse <ms>, the queue of the submission thread <ms>, the output <ms>`):

- the parse: the parse threads stop at their next superblock and park, the dropped frames end. Measured
  on a desktop CPU under wine (1080p, `flush_check.py`): 0.07 to 0.5 ms, 2.6 ms once, with four frames
  in parse.
- the queue (more than one frame in parse): the frames of the queue are dropped in microseconds, but the
  frame the submission thread has taken when the flush begins is recorded and submitted to its end, and
  that may wait for a frame buffer or an image that a frame on the GPU holds, and for its `get_image`
  (which the application answers at once in a seek: step 1). Under wine on lavapipe, a CPU rasteriser,
  0 to 90 ms; on the console it is bounded by a frame's recording and one frame's GPU time, to be
  measured there with the line.
- the output: a `frame` call in progress when the flush begins (only that one: one that begins behind
  the flush finds the new generation and hands nothing over). As long as the application's callback
  takes: rav1g-dec's reads the image back and hashes it, 25 to 50 ms on lavapipe; a callback that
  queues the frame takes microseconds.

So with nothing in flight (after a drain) the call is about 0.1 ms; with frames in flight its own work
stays under 1 ms and the rest is the waits above. The CPU work is well under the 1 to 2 ms of a frame's
budget the decode thread can spare.

Drain first, or not: a `rav1g_decoder_drain` before the flush hands over the frames in flight instead
of dropping them, and waits for the GPU. An application that drops the old frames anyway (a generation
number in `user_data`, which `Rav1gFrame::user_data` carries back) does not need it. With more than one
frame in parse it returns the errors of frames of before the seek, one a call: call it until it returns
`RAV1G_STATUS_OK`, and treat them as part of the seek.

Destroying and creating a decoder works too, and is what a new sequence needs
(`RAV1G_STATUS_NEEDS_RECONFIGURE`: larger frames or more bits a sample than the decoder was created
for). On the console (package 0.2.198, 3840x2176 10-bit): `rav1g_decoder_create` about 0.11 s,
`rav1g_decoder_destroy` about 0.04 s, and the memory is back at once (the "MEMORY destroy" lines of
a decoder with a budget callback show the usage fall buffer kind by buffer kind). The pipeline states
are the device's and are not created again. So a recreate is about 0.15 s and a release and an
allocation of the device buffers; a flush is cheaper and has no moment at which the memory is counted
twice.

Before interface version 4 the decoder had no flush: a seek was a drain, and the reference slots of
before the seek stayed. A seek to a point that is not a full key frame (an open GOP's intra-only
refresh point, a hidden key frame) then decoded the frames behind it from pictures of before the seek
(wrong output, no error), or failed them with `RAV1G_STATUS_CORRUPT_FRAME` where a slot's frame had
failed.

## Starting in the middle of a stream (AV1 7.6, random access)

A decoder that is created and then given the temporal units from a point in the middle of a stream
(the start of playback at a time other than 0, a new decoder after a seek), or a decoder after
`rav1g_decoder_flush` ([Seeking](#seeking-flush-and-go-on-with-the-same-decoder): the same state, but
the sequence header is kept):

1. Pass the sequence header first: the codec data of the container (Matroska's `av1C` configOBUs,
   MP4's `av1C`) in front of the first temporal unit, or in it. The temporal units from the first key
   frame on carry their own in most streams; a frame header before the first sequence header cannot be
   read.
2. Pass the temporal units from the start point on, as they are. They need not start with a key frame.

What comes out: a frame that names a reference slot no frame has been decoded into since the decoder
was created or flushed (the spec's RefValid is 0), a `show_existing_frame` of such a slot, and a frame before the
first sequence header are skipped: not decoded, not output, no frame of the output pool taken, no GPU
work, and `rav1g_decoder_decode` returns `RAV1G_STATUS_OK` for them (also with more than one frame in
parse: a skipped frame takes no frame context and nothing waits for it). The slots a skipped frame would
have refreshed hold nothing from then on, so the frames that name them are skipped too. Every other frame
is decoded as ever: the output starts with the first frame whose references were all decoded and is
right, the same frames as a decode of the whole stream, from there on:

- a key frame random access point (a shown key frame): from that frame on;
- a delayed random access point (a key frame that is not shown, 7.6.2): from its key frame dependent
  recovery point (the `show_existing_frame` of it, which makes it the reference in every slot) on; a
  frame between the two that names only slots the key frame refreshed is shown too, the others are
  skipped;
- the hidden intra-only refresh point of an open GOP (SVT-AV1 with `irefresh-type=1`): the intra-only
  frame itself when it is shown, and the frames that name only slots decoded since. Such a GOP's frames
  name, among their seven references, slots of the GOP before the refresh point (SVT-AV1 does), so
  those frames are skipped up to the next key frame, as libaom (which fails them, "Inter frame requests
  nonexistent reference") and dav1d (which fails them) do. The specification defines no output for a
  start there (it is no random access point of 7.6.2).

The decoder counts what it skipped in one log line a run of skipped frames, not an error
(`rav1g_set_log_callback`, `is_error` false): `SKIPPED <n> frames (<m> of them shown) that name a
reference slot no frame has been decoded into, or come before the first sequence header (random access,
AV1 7.6); <total> since the decoder was created` (a frame before the first sequence header counts as not
shown: nothing of it can be read), when the next frame is decoded or shown, at `rav1g_decoder_drain`, at
`rav1g_decoder_flush` and when the decoder is destroyed. An application that wants the number parses that line; nothing in `rav1g.h` changed for it.

What is still an error: damaged data, and a frame that names a slot whose frame was lost to it
([When a stream is damaged](#when-a-stream-is-damaged)). A stream that starts at its first frame (a shown key
frame, 7.5) skips nothing: every slot is valid from that frame on.

The check: `testing/conformance/random_access_check.py` cuts streams of the conformance set at an
intra-only refresh point, a `show_existing_frame`, an inter frame and a key frame, with and without the
sequence header in front, and holds what the decoder puts out, frame by frame, against the frames of
the whole stream that its own reading of the headers says must come out (CI: `rust-conformance`, one and
four frames in parse, through `rav1g.h` too). `testing/conformance/flush_check.py` does the same for a
flush: streams that jump from a few units of their start to such a cut point (forward and back), a
flush in between, with frames in flight, after a drain with the images refused, twice in a row.

## When a stream is damaged

Every frame that comes out is right. A frame that cannot be decoded is missing, and so are the frames that
are predicted from it, up to the next key frame at the latest; the decoder never predicts a frame from
another one than the stream names, as far as the damage can be seen. (Tile data can be damaged and still
parse; nothing in AV1 tells that.)

- `rav1g_decoder_decode` returns `RAV1G_STATUS_CORRUPT_FRAME` for a temporal unit with damage and for each
  that has a frame missing because of an earlier one; the text of `rav1g_decoder_error_detail` says what it
  was. Go on with the next unit: nothing has to be created again, and no unit has to be sent twice.
- The other frames of the same unit are decoded and output, also behind the damage. Only two things take the
  rest of a unit with them: an OBU whose size is wrong, and a sequence header that cannot be read. Behind the
  second nothing is decoded up to the next sequence header (those frames are in the `SKIPPED` count).
- A metadata OBU that cannot be read is an error of its call and loses no frame.
- Pass whole temporal units: at the end of a call, a frame that has not got all its tile groups is lost.
- Up to v0.9.0-alpha.5 this held for damaged tile data only. A header that could not be read, a missing tile
  group or a frame the decoder had no memory for could leave an older frame in a reference slot, and the
  frames behind it came out wrong and without an error.

The check: `testing/conformance/lost_frames_check.py` damages two streams of the conformance set in each of
these ways and holds the frames out against those that do not depend on the damage; a third stream is whole, and
its decoder is told once that memory is short (CI: `rust-conformance` with one frame in parse, `rust-frames`
with four).

## When the parse of a frame fails: `PARSE FAILED`

A frame whose tile data cannot be parsed fails with `RAV1G_STATUS_CORRUPT_FRAME`. The decoder says why
twice, with the same text: in the error detail (`rav1g_decoder_error_detail`, behind "Failed to decode
tile data: ") and in one log line that is not an error (`rav1g_set_log_callback`, `is_error` false),
`PARSE FAILED <text>`. Neither is part of the interface (the words may change); nothing in `rav1g.h`
changed for them. The text is made only for a frame that fails; a frame that does not fail costs a
store and a copy of a few numbers. The reason, its place, the frame type, the show flags,
`primary_ref_frame`, RefValid and `ref_frame_idx` come first, so an application that cuts the detail to
240 characters keeps them. An example (a stream whose tile data was cut, `testing/conformance/cut_tile_check.py`):

```text
PARSE FAILED symbol_overread tile 0 sb (1,5) 4x4 (80,16); INTER_FRAME show_frame=0 showable_frame=0
show_existing_frame=0 primary_ref_frame=7 RefValid=11111111 ref_frame_idx=0,1,2,3,4,5,6; frame=1 unit=2
units_since_flush=2 frames_since_flush=2 flushes=0; refresh_frame_flags=0x40 error_resilient_mode=0
frame_refs_short_signaling=0 order_hint=8; size=352x288 upscaled=352 render=352x288 use_superres=0
tiles=1x1; apply_grain=0 update_grain=0; seq max=352x288 still_picture=0 reduced_still_picture_header=0
op=0/1 idc=0x0; slots 0-7:V0@352x288; host refs 0-6:0@352x288; the symbol decoder read past the end of
the tile data (AV1 8.2.4)
```

(one line in the log). The parts:

- **The reason**, one word, and where: the tile (its index, row by row), the superblock (row, column)
  and the 4x4 luma position the parser was at. The parser's reasons (`ParseError` of
  `third_party/rav1d/src/parse.rs`): `symbol_overread` (the tile's symbol decoder read past its data,
  AV1 8.2.4: data that ends early, damaged data, or data decoded with CDFs that are not the encoder's),
  `tile_size` (a tile size larger than the tile group, 6.10.1; the tile only), `intrabc_vector` (an
  intra block copy vector into the superblock in parse, 6.10.25), `partition_422`, `trailing_bits`
  (not checked by rav1g), `sink_no_room` (see below), `memory`, `flush`, `reference_failed <ref>` and
  `cdf_from_failed_frame` (with more than one frame in parse: a reference, or the frame its CDFs come
  from, failed), `other` (no check named one). A tile that ran out of what the decoder's pools give is
  `sink_<what> tile <t> sb (r,c) 4x4 (x,y), <pool> pool: <why>`: `<what>` is `mode_info`, `coefs`,
  `coefs_piece` (a piece without room for one transform block) or `transform_blocks`; `<why>` is
  `full`, `refused (could not grow)`, `stopped (release, panic or flush)`, `no pools`, or `the tile has
  taken a chunk for each of its cells` (it asks for more than it can need).
- **The frame**: its type, `show_frame`, `showable_frame`, `show_existing_frame`, `primary_ref_frame`;
  `RefValid` of the eight slots as the parser has them before the frame (slot 0 first, AV1 6.8.2,
  7.20); `ref_frame_idx` (`-` for an intra frame); `frame` the decoder's number of the frame (from 0,
  that of its `MEMORY` lines), `unit` the decode calls since the decoder was created and
  `units_since_flush` since the last `rav1g_decoder_flush` (this call counted), `frames_since_flush` the
  frames begun since the flush (this one counted), `flushes`; `refresh_frame_flags`,
  `error_resilient_mode`, `frame_refs_short_signaling`, the order hint, the frame size, the upscaled
  width and the render size, `use_superres`, the tile columns x rows; `apply_grain`, `update_grain` and,
  with `update_grain` 0, `film_grain_params_ref_idx~<slot>`: the parser keeps the parameters it loaded,
  not the index, so this is the reference whose parameters they are (`?` when none is).
- **The sequence**: `max_frame_width/height`, `still_picture`, `reduced_still_picture_header`, the
  operating point decoded / the sequence's count, and its idc.
- **The slots** as the parser had them before the frame: `V` RefValid (`-` not), the order hint and size
  of the slot's frame, `!` a frame whose parse failed (more than one frame in parse), `none` no frame; a
  run of equal slots is written once (`0-7:`). **The host's references** by the index of
  `ref_frame_idx` (inter frames): the order hint and size of the frame the decoder has for it, `nobuf`
  without a frame buffer, `FAILED`, `empty`.
- Last, the reason in words.

The parser's own log, which went nowhere before (upstream's "Error parsing frame header", "Error parsing
OBU data", "Unknown OBU type ..."), comes to the same callback as lines that are not errors, `RAV1D
<line>`. `rav1g-dec` prints the `PARSE FAILED` and `RAV1D` lines as they are.

## The image pool: `get_image` waits, it does not fail

`Rav1gOutput::get_image` either fills the image and returns 0, or returns another value, and then
**that frame is not output**. It is decoded all the same: its reference slots hold it, and the frames
that refer to it decode as ever (a refused image costs the output of one frame, not its references; up
to interface version 3 the header said the temporal unit failed, which a frame did not, but a
`show_existing_frame` with one frame in parse did: it dropped the rest of its temporal unit and the
slot refresh of a shown key frame, 7.21). `rav1g_decoder_decode` (with more than one frame in parse a
later call or `rav1g_decoder_drain`) returns `RAV1G_STATUS_MEMORY` with the detail "Failed to allocate
output frame." for it. The decoder does not retry. What the header says instead: "The call may wait
until the application has an image free; the decoder then waits with it." So with a fixed pool,
`get_image` blocks until an image is back.

Why decoded and not "never decoded": the frame's data was there and is decoded right; marking its slots
failed would fail every frame behind it with `RAV1G_STATUS_CORRUPT_FRAME`, and marking them as never
decoded (RefValid 0) would skip frames that decode right. A seek forgets the slots anyway, with the
flush.

- **Where it is called.** On the thread that calls `rav1g_decoder_decode`, or, with more than one
  frame in parse (the default above 2560x1440), on a thread of the decoder. `unused` comes on the
  thread that took the image, or on the completion thread for the image of a frame a flush dropped. The
  pool has to be safe between those threads, the completion thread (`frame`) and whoever returns images.
- **How many the decoder holds.** An image is the decoder's from `get_image` until `frame` (or
  `unused`) has returned; then it is the application's. The decoder holds at most one image a
  pipeline slot (`rav1g_decoder_configuration().frame_slots`, at most 4) and one for each of the two
  copies of a frame shown again (`show_existing_frame`) that can be in flight: at 4K with four slots,
  up to 6. The pool needs that many on top of what the application holds: the frames queued for the
  sample thread, those Media Foundation has (queued and on screen). If the pool is smaller, playback
  waits for the renderer to give one back, which it does as it plays.
- **A wait that has to end.** On a pause the renderer keeps its samples and gives nothing back, so the
  decoder may wait in `get_image` for as long as the pause lasts. A stop or a seek has to be able to
  end that wait: let `get_image` return a non-zero value when the stream is stopping or seeking. That
  frame is not output (the error of the call says so), which does not matter for a stream that is
  stopped (the decoder is destroyed), or for one that seeks (`rav1g_decoder_flush` drops what is in
  flight, and does not return such errors). Treat that error as the cancel it is.
- **One size.** The texture of an image has the width and the height of the request (rounded up to
  even). Film keeps one frame size, but a stream with frame size changes inside a sequence (resize
  mode, spatial layers) asks for other sizes. A pool of one size can return non-zero for a request of
  another size and fall back to another decoder, or keep a few textures of the other size.
- **The format.** `Rav1gImageRequest::format` is `RAV1G_IMAGE_FORMAT_NV12` for an 8-bit stream and
  `RAV1G_IMAGE_FORMAT_P010` for a 10-bit one, for every frame of the decoder: the pool's format comes
  from the stream's bit depth (`rav1g_peek_stream_info`).
- **The memory.** `Rav1gSettings::memory_available` has to hold back what the application will still
  allocate for its images. Create the pool before the decoder, or take its size off what the callback
  returns.

## One device for the process

A `Rav1gDevice` holds the D3D12 device, the queue and the pipeline states, and nothing of a stream.
Decoders made one after the other on it share nothing: each has its buffers, its threads and its
output fence. Nothing has to be reset between streams.

- **Create it early, once.** With `pipeline_threads` set to 4, `rav1g_device_create` starts preparing
  pipeline states at the lowest priority while the app responds to input. Open a stream as soon as
  you have one. Decoder creation waits only for states the stream needs. Use
  `rav1g_device_create_with_settings` to [choose which states to prepare](#preparing-the-pipeline-states-interface-version-4).
- **Shader Model 6.0 is required.** `rav1g_device_create` asks the D3D12 device for
  `D3D12_FEATURE_SHADER_MODEL` before setting up the queue or compute pipelines. If the device
  reports a lower model or the query fails, the call returns null. Read `rav1g_last_error()` on the
  same thread for the reason and select another decoder. The Rust API reports `ErrorCode::Incapable`
  (`RAV1G_STATUS_INCAPABLE` in the C enum). The pointer-returning C call has no status return value.
  The default shaders require no wave intrinsics, native 16-bit operations, or optional typed UAV
  loads. This check applies to both application-supplied and decoder-created devices.
- **The decoder on `main` uses DXC `cs_6_0` throughout.** The shader-pick test build selects
  between default DXIL and DXC `-Od` per shader. The frozen FXC decoder and its player are on
  branch `fxc-sm5`. [Shader pick](test-player.md#shader-pick--shaderpick-the-dxc-package)
- **The output fence is the decoder's.** A new decoder has a new fence: open it on the D3D11 device
  again (`rav1g_decoder_output_fence`, `CreateSharedHandle`, `OpenSharedFence`), and close the handle
  of the old one.
- **The `rav1g_set_*` switches are for the whole process** (`rav1g_set_shader_pick`,
  `rav1g_set_log_callback`, `rav1g_set_perf_callback`, `rav1g_set_memory_stats` and the experiment
  switches). An application sets the log callback once and leaves the others alone.
- **A lost device ends everything on it.** After a device removed (the app over its memory limit, a
  driver reset) the device, every decoder on it and every shared texture have to be created again.
- **The adapter.** The D3D12 device has to be on the adapter of the D3D11 device that opens the
  shared textures and the fence. A console has one; on a desktop take the D3D11 device's
  (`IDXGIDevice::GetAdapter`), as the draft does.
- **Release.** `rav1g_device_destroy` releases the application's handle; the device lives on until
  its last decoder is destroyed.

## Preparing the pipeline states (interface version 4)

The decoder has 92 compute pipeline states. The driver compiles each one when it is created: on the
console all of them take 7.3 s on 4 threads (29 s of CPU, 2026-12-23) and about 80 MiB of app memory,
the slowest being the three display passes (2.1, 1.7 and 1.4 s) and the 64-point transforms (about 1.1 s
each). A pipeline cache on disk would avoid that but removes the device on the console
([below](#a-pipeline-cache-on-disk-tried-and-taken-out-2026-11-18)). A stream needs far fewer than 92:
one bit depth's states, at most one of the three display passes, film grain and super-resolution only
when its sequence header has them, the scaled-reference inter states only when a reference has another
size than the frame.

So an application can say at the device creation what to prepare, and the rest is compiled when a
decoder needs it:

```c
Rav1gDeviceSettings device_settings = {0};
device_settings.pipeline_threads = 4;
/* An HDR10 title on an SDR display: the 10-bit states and the PQ display pass. */
device_settings.prepare = RAV1G_PREPARE_ONLY | RAV1G_PREPARE_BIT_DEPTH_10 | RAV1G_PREPARE_DISPLAY_PQ;
Rav1gDevice *device = rav1g_device_create_with_settings(d3d12_device, d3d12_queue, &device_settings);
rav1g_device_wait_pipelines(device); /* optional, blocks until preparation finishes */

Rav1gSettings settings;
rav1g_settings_default(&settings);
/* ... */
rav1g_peek_stream_info(unit, unit_size, &settings.stream); /* the unit with the key frame */
rav1g_decoder_create(device, &settings, &decoder);
```

An application that prepares before it knows the title gives the bits of the likely ones without
`RAV1G_PREPARE_ONLY`: every state is prepared, those first, so a decoder created meanwhile waits less.

```c
/* At the start of the application, which shows mostly 8-bit titles no larger than the display. */
device_settings.prepare = RAV1G_PREPARE_BIT_DEPTH_8;
```

- **The order.** First what every stream needs and the kinds named, then the other display passes, the
  10-bit states and film grain, the 8-bit states, the rest; the slowest first within each (`compile_rank`
  in `compute.rs`). Name few kinds: those named are compiled together, so with all of them named most
  titles wait longer than with none. The order matters to a title opened in the first seconds only.
  Measured on the console with 6 threads, for a title opened so that its decoder is created 3 s after the
  device, the wait of that creation for its states: a 4K HDR10 title on an SDR display 2.0 s with nothing
  named, 1.0 s with `RAV1G_PREPARE_BIT_DEPTH_10 | RAV1G_PREPARE_DISPLAY_PQ` (3.1 s in the order up to
  v0.9.0-alpha.4); a 1080p SDR title that needs no display pass 1.8 s with nothing named, 0.6 s with
  `RAV1G_PREPARE_BIT_DEPTH_8` (0.7 s up to v0.9.0-alpha.4). The decoder plays without a missed frame while
  the other states compile behind it. A library up to v0.9.0-alpha.4 ignores bits without
  `RAV1G_PREPARE_ONLY`.
- **The states and their kinds.** `RAV1G_PREPARE_ONLY` with the bits of the streams: the 38 states every
  stream needs (transforms, CDEF, loop restoration, the copies and block lists) are always prepared;
  `RAV1G_PREPARE_BIT_DEPTH_8` and `_BIT_DEPTH_10` add the 15 states of a bit depth (prediction,
  reconstruction, loop filter), `RAV1G_PREPARE_DISPLAY_SDR`, `_PQ` and `_HLG` one display pass each
  (`Rav1gSettings::display`: SDR is `RAV1G_DISPLAY_TRANSFORM_SCALE` and `_GAMUT`), `RAV1G_PREPARE_FILM_GRAIN`
  3 states, `RAV1G_PREPARE_SUPERRES` 2, `RAV1G_PREPARE_SCALED_REFERENCES` the 8 scaled-reference inter
  states of each bit depth named. `RAV1G_PREPARE_ALL` (0, and what `rav1g_device_create` does) prepares all
  92 as before. A 10-bit PQ prepare is 54 states: on the console 4.8 s instead of 7.3 s on 4 threads.
  On an HDR display (no display pass, passthrough) no display bit is needed.
- **Decoder creation** waits only for the states the stream needs, whether or not preparation has
  started. These include the core and the stream's bit depth, the display pass of its transfer (when
  `Rav1gSettings::display` is on; a forced `transform` names it), film grain when
  `film_grain_params_present`, super-resolution when `enable_superres` (both new in `Rav1gStreamInfo`).
  The stream is `Rav1gSettings::stream`, what `rav1g_peek_stream_info` says of the temporal unit with
  the key frame the decoder starts with. With `stream.bit_depth` 0 (`rav1g_settings_default`) the stream
  is not known, and the creation waits for every state the other settings allow: both bit depths when
  `bit_depth` is above 8, all three display passes, film grain, super-resolution. If all required
  states are ready, creation continues immediately.
- **Later states.** The scaled-reference inter states of the stream's depth (a frame size can change at
  any inter frame, AV1 7.11.3.3, with nothing to announce it) are compiled in the background behind the
  decoder creation: one thread at the lowest priority, which takes only what the decoder's threads leave
  of the cores (the console's 4 are shared with the system and the parse). Any other missing state a later
  sequence may need (another bit depth, a colour that selects another display pass, film grain or
  super-resolution switched on) is compiled when the first frame that needs it is set up, before its
  tiles are parsed: that frame waits for it once (about 1-2 s for a display pass on the console). The
  frames are the same either way.
- **Never before it exists.** Every dispatch takes its pipeline through one accessor, which waits for a
  state that is not ready (and compiles it when no thread has begun it): no state is used before it
  exists, which would remove the device. The frame setup has the states of its frame prepared, so the
  accessor waits only for a state the setup did not foresee; a "PIPELINE at the first dispatch of ..."
  line says so.
- **Threads.** Up to 6 workers prepare states at the lowest priority. The console's 4 shared cores
  give no gain beyond 4 workers. With `pipeline_threads` set to 0, device creation compiles the
  prepared states itself. `rav1g_device_wait_pipelines` waits for the prepared states without raising
  priority. It compiles only if no worker can take the work even after retrying thread creation.
  A decoder creation, frame setup or first dispatch compiles required states on the calling thread
  with up to `pipeline_threads - 1` helpers. Workers run above normal for these states, including
  work already in progress. Once a decoder starts, one worker finishes the remaining preparation at
  the lowest priority, taking the stream's scaled-reference states first. This limits contention
  with the parser and temporary memory once the other workers finish their current states. A device
  that is destroyed while it prepares finishes the states being compiled, up to 2 s on the console.
- **Errors.** A state that cannot be created stays failed: the device creation with 0 threads, or
  `rav1g_device_wait_pipelines`, fails for a prepared one; a decoder creation that needs one fails; a
  frame that needs one fails with a decode error ("A compute pipeline state of the frame could not be
  created"). The log names it ("MEMORY FAILED compute pipeline state ...").
- **Memory.** A state keeps about 0.5–0.9 MiB on the console. While states compile the driver needs
  more: with 6 threads an application went from 139 MiB to 301 MiB at the highest, and had 185 MiB when
  all 96 were done. At creation and each buffer growth the budget guard subtracts 1 MiB per queued or
  compiling state from the app's available memory. With `memory_available`, a `MEMORY pipeline states`
  line gives the count and reserve at creation when work remains.
- **Log lines.** `PIPELINE prepare: 54 of 92 states (...)` at the creation of a device that does not
  prepare all, `PIPELINE prepare: all 92 states, first those of ...` when kinds are named without
  `RAV1G_PREPARE_ONLY`; `PIPELINE states: N created in X ms on T threads, Y ms in all; slowest (ms): ...` when the
  prepared states are complete, possibly long after the first decoder starts. The library logs each
  batch compiled on demand in the same form ("PIPELINE on demand for the decoder creation (display PQ): ...",
  "PIPELINE on demand for frame 120 (film grain): ...",
  "PIPELINE in the background (scaled references 10-bit): ..."), and "PIPELINE decoder
  creation: needs N states (...), M were not ready; waited X ms; K states left for the background thread".
- **The test mode** (`av1_set_pipeline_prepare_test` of `dx/av1_perf.h`, `rav1g-dec -preparetest`, not in
  `rav1g.h`): 1 prepares nothing at the device creation, so every state goes through a decoder creation, a
  frame setup or the background; 2 prepares nothing anywhere, so every state is compiled at the first
  dispatch that takes it. CI decodes the conformance set (and the random-access and flush checks) with
  both and holds every frame to its md5.

## What the settings need

`rav1g_settings_default`, then the size and the bit depth of the sequence (from
`rav1g_peek_stream_info` on the first temporal unit with a sequence header: its largest frame size,
`max_frame_width` and `max_frame_height`, not the size of the first frame), the output callbacks,
`output_kind = RAV1G_OUTPUT_SEMI_PLANAR` and `shared_fence = true`. Leave `low_memory`,
`frames_in_parse`, `frame_slots` and `threads` at their defaults. At 3840x2160 10-bit the decoder begins with
362.1 MiB of device buffers, with four frames in parse, four slots and four threads. A stream that needs more
(very large key frames, about 100 Mbps at 60 frames a second) moves it once to larger pools, 409.7 MiB from then
on and up to 447.6 for the few frames in between ([memory.md](memory.md#small-pools-first)): leave it that much
room. The GPU builds the mode info grid by default.

Four frames in parse on four threads is what makes high-bitrate 4K real time: these streams have one
tile, whose entropy decode is serial, so the frames in parse are what use the cores. On the console in
the idle state (test player, 4 threads), 2 against 4 frames in parse: a 100 Mbps 4K60 stream 53.4 against
63.6 fps, 46 Mbps 4K50 63.0 against 68.7, 40 Mbps 4K60 75.2 against 80.4; the device buffers are the same.
The parse threads are busy while there is parsing to do: on the 100 Mbps stream at 60 fps their CPU time
adds up to about 4.5 logical CPUs. An application that must leave more CPU free sets `threads` (and with
it at most as many frames in parse) lower.

## The display pass (interface version 2)

A draft on branch `exp/display-abi2-opus` (2026-11-23), with the 1:1 and 3:2 paths and the dither of
`exp/display-v2-opus`; not released. With `Rav1gSettings::display` the decoder writes every output image at a display size, downscaled and tone-mapped to BT.709 SDR, the
work an application's own stage does after the decoder today (Bale's D3D11 stage for 4K AV1 on a 1080p
display; the design, the costs and what it saves: [stage-fusion.md](stage-fusion.md), what Bale and its
fork would change: [bale-display-pass.md](bale-display-pass.md)). One compute pass at the end of the
frame's command list reads the decoded frame from its frame buffer and writes the image; the 4K output
image is not written at all, and frames without a postfilter stage lose their copy pass. The decoded
frames and the reference frames are the same bytes with and without it: the per-frame md5 and the Argon
results are taken from the frames, not from the display image.

**Zero is interface version 1's output.** `rav1g_settings_default` zeroes `display`; with `width` and
`height` 0 nothing changes. Every other field's 0 is its default too, so an application sets the size and
leaves the rest:

```c
Rav1gSettings settings;
rav1g_settings_default(&settings);
/* ... size, bit depth, output callbacks ... */
settings.output_kind = RAV1G_OUTPUT_SEMI_PLANAR;   /* needed */
settings.display.width = 1920;                     /* the image size */
settings.display.height = 1080;
/* optional: settings.display.source_peak_nits = 1000; target_white_nits = 100; depth = 10;
   dither = RAV1G_DISPLAY_DITHER_AUTO;
   assumed_* = the container's code points where the sequence header says "unspecified";
   max_cll_nits, mastering_max_nits = the container's HDR metadata (version 3) */
```

| Field | Meaning | 0 |
| --- | --- | --- |
| `width`, `height` | the size of every image, rounded up to even, at most 16384; any ratio to the frame (exactly half, the same size and two thirds in both are the fast paths: 4K to 1080p, 4K to 4K, 4K to 1440p) | no display pass |
| `transform` | `RAV1G_DISPLAY_TRANSFORM_AUTO`, or one of the transforms below for every frame whatever its colour says | by each frame's colour |
| `tone_curve` | `RAV1G_TONE_CURVE_BT2390`; `RAV1G_TONE_CURVE_HABLE` is not in this version (`RAV1G_STATUS_INCAPABLE`) | BT.2390 |
| `source_peak_nits` | the light the EETF maps to the SDR range for HLG, and for PQ without HDR metadata ([the source peak](#the-source-peak-and-the-input-chroma-interface-version-3)), up to 10000 | 1000 |
| `target_white_nits` | the SDR white; the EETF ends at 2.03 times it (203 nits for 100); up to 4926 (Bale's fork passes 80 to 400) | 100 |
| `desaturation` | not in this version: 0 (another value is `RAV1G_STATUS_INCAPABLE`) | none |
| `depth` | 10: P010; 8: NV12 | by `Rav1gSettings::bit_depth` |
| `dither` | `RAV1G_DISPLAY_DITHER_AUTO` (an ordered dither for NV12, rounded P010), `_OFF` (rounded), `_ORDERED` (dithered at either depth) | auto |
| `assumed_primaries`, `assumed_transfer_characteristics`, `assumed_matrix_coefficients` | H.273 code points taken where the sequence header says unspecified (2) | none: unspecified is BT.709 SDR |
| `assumed_chroma_sample_position` | the AV1 `chroma_sample_position` taken where the header says 0 (unknown) | none: unknown is between rows |
| `max_cll_nits`, `mastering_max_nits` | version 3: the application's HDR metadata (its container's MaxCLL and mastering display maximum), nits; each fills what the stream's metadata OBUs do not say | none |
| `reserved` (1; 3 in version 2) | zero | |

**The transforms** (`RAV1G_DISPLAY_TRANSFORM_*`; the same numbers are `Rav1gFrame::display_transform`):

| Transform | Frames (by their transfer and primaries) | What the pass does |
| --- | --- | --- |
| `SCALE` (1) | SDR with BT.709 primaries (or any but BT.2020) | BT.1886 decode (power 2.4), area average, encode; no clip before the encode |
| `GAMUT` (2) | SDR with BT.2020 primaries | as `SCALE`, BT.2020 to BT.709 (BT.2087), one clip |
| `PQ` (3) | PQ (transfer 16) | ST 2084 EOTF, the BT.2390 EETF on the largest channel from the source peak to 2.03 x white, BT.2020 to BT.709 when the primaries are BT.2020, one clip |
| `HLG` (4) | HLG (transfer 18) | inverse OETF and the OOTF of a 1000-nit display (BT.2100), then as `PQ` |

In every case: the chroma at each source pixel by a 4x4 Catmull-Rom cubic at its siting
(`chroma_sample_position`: colocated, or between rows for vertical and unknown; version 2: bilinear),
clamped to the code range, the matrix of the
stream (BT.2020, BT.601, else BT.709 weights) and its range; each output pixel the average of the source
pixels its footprint covers, weighted by their overlap, in display-linear light; the output chroma mixed
in linear light over three output columns and two rows (left-sited); BT.709 limited-range codes. Film
grain (AV1 7.18.3) is applied to the frame before it is downscaled. A monochrome frame takes the pass
too, with neutral chroma, so that every image of a decoder has one size.

**The dither.** The last quantisation is `floor(v + t)`: `t` is 1/2 (rounding), or with the dither a
threshold at the output sample from the R2 sequence (M. Roberts, "The unreasonable effectiveness of
quasirandom sequences", 2018): `frac(x / g + y / g^2)` for the plastic number g = 1.3247..., in 32-bit
fixed point (`x * 0xc13fa9a9 + y * 0x91e10da6`), its top 8 bits, `(t8 + 1/2) / 256`. Luma takes it at its
pixel, Cb at its chroma sample, Cr at the transposed sample (x and y swapped), so that Cb and Cr do not
step together. Why this one: its 256 levels have mean 1/2, so a flat area keeps its level and every code
is within one of the exact value; it has no period (an 8x8 Bayer matrix's cross-hatch is a period of 8)
and its rows and columns are unbiased: on a slow 8-bit ramp the column means stay within 0.01 of a code of
the exact value, where Bayer's are up to 0.32 off; filtered like the eye at a few pixels (a Gaussian of
1.5-2.5 pixels) its noise is the same as Bayer's (0.018 against 0.015 of a code rms); it needs no table
(integer arithmetic, about 6 instructions a sample); and it is the same for every frame, so a still picture
stays still. `testing/display_pass` holds it bit for bit against the model, and fails a run in which more
than 2% of the codes of a plane differ (a dither missing or not the model's moves about half of them).

**The images.** `Rav1gImageRequest::width` and `height` are the display size, `format` is
`RAV1G_IMAGE_FORMAT_P010` for depth 10 and `RAV1G_IMAGE_FORMAT_NV12` for depth 8, for every frame.
The image has to be the texture alone, created with `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS`
(`D3D11_BIND_UNORDERED_ACCESS` for a shared D3D11 texture): the pass writes it, no copy does. Another
image (a buffer, a texture shaders may not write) fails the temporal unit with a "DISPLAY" log line,
as a texture of the wrong size or format does. A device that lets no shader write the format gets no
decoder: `rav1g_decoder_create` returns `RAV1G_STATUS_INCAPABLE` ("DISPLAY ..." in
`rav1g_last_error`), and the application keeps its own stage.

**The frames.** With a display pass, `Rav1gFrame::display_transform` says which transform the frame
took; `width`, `height`, `bit_depth` and `format` describe the image; `monochrome` is false; `color` is
the image's BT.709 SDR (primaries, transfer and matrix 1, limited range, chroma sample position 1). What
was decoded is in `source_width`, `source_height` (after super-resolution) and `source_color` (the
sequence header's code points as the stream has them, not the assumed ones). The HDR metadata stays the
stream's. Without a display pass `display_transform` is `RAV1G_DISPLAY_TRANSFORM_NONE` (0) and the
`source_*` fields repeat `width`, `height` and `color`. `display_source_peak_nits` (version 3) is the
source peak the frame's tone map took ([below](#the-source-peak-and-the-input-chroma-interface-version-3)),
0 without a tone map (SDR, no display pass).

**A sequence change** keeps the display size and depth of the decoder: the images keep their size and
format. A new sequence with another colour description (SDR to PQ, say) changes the transform from its
first frame on; one with another frame size changes `source_width` and `source_height`; one that needs
`RAV1G_STATUS_NEEDS_RECONFIGURE` is a new decoder, created with the same `display`. A display mode
change (another size or depth) is a new decoder too. A frame shown again (`show_existing_frame`) takes the
pass again into its own image.

**The cost** is on the decoder's queue: one dependent step and the pass a shown frame, bound by its
arithmetic (the console's slice of the GPU, 1.86 TFLOP/s), not by its bytes. Per 4K 10-bit frame, P010
(measured on the console, idle state, with the Catmull-Rom input chroma of interface version 3 and the
block paths' chroma window; in brackets version 2's bilinear chroma; HLG expected from the RDNA2 listing, basis in
[stage-fusion.md](stage-fusion.md#11-32-and-the-dither)):

| Image | Path | Bytes (read + written) | SDR | PQ (HDR10) | HLG |
| --- | --- | ---: | ---: | ---: | ---: |
| 1920x1080 | 2:1 | 24.9 + 6.2 MB | 1.20 ms (1.01) | 1.59 ms (1.17) | ~1.9 |
| 2560x1440 | 3:2 | 24.9 + 11.1 MB | 1.31 ms (1.12) | 1.75 ms (1.51) | ~2.1 |
| 3840x2160 | 1:1 | 24.9 + 24.9 MB | 1.61 ms (1.51) | 2.01 ms (1.80) | ~2.4 |
| other | area loop | | slower (36 reads a quad, one after the other) | | |

The Catmull-Rom chroma costs 0.2-0.4 ms at every path (two rounds each, 600 frames of a 4K60 60 Mbps
clip, SDR and HDR10; the same with `av1_set_display_bilinear_chroma`, which only changes the weights;
`v0.8.0-alpha.1`, before the block paths' window, took 1.76 / 2.13 ms at 3:2 and 2.42 / 2.60 at 1:1, and PQ
1.49 at 2:1). With it a 4K HDR10 frame at 1:1 keeps the GPU busy 10.7 ms (10.5 with the bilinear chroma), within the 14 ms
of the 60 fps envelope.

NV12 with the dither adds ~0.03 ms at 1080p and ~0.1 ms at 4K and writes a quarter less. The timing
run's stage `display` (`AV1_PERF_GPU_DISPLAY` of `av1_perf_frame`, with `output_path`
`AV1_PERF_OUTPUT_DISPLAY`) is the pass; `copy_plane` is not dispatched.

**Exactness.** The image is not bit-exact against an application's own stage, nor across GPUs: float32
in a compute shader. `testing/display_pass` holds every code against a float32 model of the pass
(`model.py`) within one code: the shader compiled as C++ on test frames (precheck, CI `sync-check`) and
the decoder on WARP (CI `rust-output`). Against Bale's own CPU reference of its stage (its default
settings, P010, on the C++ check's frames: 2:1, 1:1, 3:2 and the area loop; PQ, HLG, BT.2020 and BT.709
SDR; both sitings, full range) the pass is within one code as well, at most 0.5% of a plane's codes one
apart ([bale-display-pass.md](bale-display-pass.md#how-close-to-bales-stage)).

**Not in this version**: the Hable curve, desaturation, HDR (PQ) targets, the AV1 render size (the pass
takes the upscaled frame), other primaries than BT.709 and BT.2020 (taken as BT.709), and the BT.2020
constant-luminance matrix (taken as NCL).

### The source peak and the input chroma (interface version 3)

Two changes that follow Bale's D3D11 stage (its docs/gpu-tone-map.md, "Source peak from the stream's HDR
metadata" and "Cubic input chroma", 2026-11-24), so that the two look the same.

**The source peak.** A PQ (ST 2084) frame is tone-mapped (the BT.2390 EETF) from the peak of its HDR
metadata, not from a fixed one:

1. MaxCLL, when it is above 0; else
2. the mastering display's largest luminance, when it is above 0; else
3. `source_peak_nits` (0 is 1000), as configured.

When both are there and MaxCLL is above the mastering display's (no pixel is brighter than the display it
was graded on: broken metadata), the mastering display's is taken. A peak from the metadata is clamped to
400..10000 nits (lower is broken metadata, 10000 is the end of PQ); the configured one is taken as it is.
HLG keeps the configured peak (its OOTF renders for a 1000-nit display already), SDR has no tone map.
Bale's checks of its stage: MaxCLL 4057 with a mastering display of 1000 gives 1000; MaxCLL 1184 with 4000
gives 1184; no metadata gives the configured 1000.

Each value is the stream's: its metadata OBUs `METADATA_TYPE_HDR_CLL` (`max_cll`, cd/m2) and
`METADATA_TYPE_HDR_MDCV` (`luminance_max`, 24.8 fixed point) (AV1 5.8.3, 5.8.4, 6.7.3, 6.7.4), the ones that
hold for the frame by rav1d's rule (from the OBU on until one of its kind replaces it; the same values as
`Rav1gFrame::content_light` and `mastering_display`). Where the stream says nothing, or 0, the
application's `max_cll_nits` and `mastering_max_nits` (for example Matroska's MaxCLL and mastering
metadata) fill it: the stream wins, as for the assumed colour code points, value by value.
`Rav1gFrame::display_source_peak_nits` says what each frame took, for a log. The peak changes only with
the metadata (in practice once a stream); the tables of the tone map are made again then on the CPU (well
under a millisecond).

**The input chroma.** Where the pass needs the chroma at a source pixel, it takes the separable 4x4
Catmull-Rom cubic (B 0, C 1/2; Keys' a = -1/2) of the coded chroma samples at the pixel's place, at the
stream's siting (`chroma_sample_position`, AV1 6.4.2, with the assumed one; unknown is between rows),
before any transfer or matrix, with the sample coordinates clamped to the plane, and the result clamped to
the code range (limited range 16..240 at 8 bits, 64..960 at 10; full range every code). The rest of the
pass is as before: the area downscale in linear light, the output chroma averaged in linear light, one
clip at the end. A luma pixel sits at a quarter phase of the chroma grid (0, 1/4, 1/2, 3/4), where every
weight is a multiple of 1/128: with integer codes every product and sum is exact in float32, so the pass
and its model have the same chroma bit for bit. The cubic passes through the samples and reproduces a line
and a parabola, so fine colour detail and colour edges stay sharper than with bilinear; its negative
lobes overshoot a sharp edge by about 7% of the step a side, which the clamp keeps in the code range.

Cost ([stage-fusion.md](stage-fusion.md#catmull-rom-chroma-the-source-peak-from-the-metadata-interface-version-3)):
at 2:1 one source row a step, its luma and its four tap rows of U and V (five columns each) issued
together before the arithmetic, no group memory and no more syncs; the five columns filtered down with
constant weights, then across: +0.2 / +0.3 ms a 4K frame (SDR / PQ) on the console, as expected. The
block paths (1:1 and 3:2) took their rows the same way, measured at +0.6 to +0.9 ms; they now filter a
window of five chroma rows across once a row and down once a source pixel, and carry it from a thread's
quad to the next one below, reading only its new rows ([stage-fusion.md](stage-fusion.md#the-block-paths-chroma-window-11-and-32);
the same codes, byte for byte): measured on the console PQ 1:1 2.60 to 2.01 ms, PQ 3:2 2.13 to 1.75, SDR 3:2
1.76 to 1.31, SDR 1:1 2.42 to 1.61; PQ 2:1 1.49 to 1.59 and SDR 2:1 1.23 to 1.20 (the 2:1 loop itself is
unchanged; the PQ pipeline's cause is not yet known). The area loop (1080p to 4K) ~+0.3-0.5 ms. Bale measured its
own cubic chroma at ~1.1 ms a 4K frame. The SDR and HLG pipelines run 4 waves a SIMD (96 VGPRs; 8 and 6
with the bilinear chroma of version 2), PQ 4 as before (112). Sized for the GPU slice: no new memory,
nothing on the CPU.

**A/B switches** (internal, `libav1/dx/av1_perf.h`, not in `rav1g.h`): `av1_set_display_fixed_peak(1)`
takes `source_peak_nits` for every PQ frame whatever its metadata, `av1_set_display_bilinear_chroma(1)`
the bilinear chroma of version 2 (test flags `-displayfixedpeak`, `-displaybilinearchroma`; Bale's
`tonemap-debug fixedpeak`, `bilinearchroma`). Off by default.

## Measuring the decoder's CPU heap

The internal [`av1_perf.h`](../libav1/dx/av1_perf.h), also used for the timing record, declares
`uint64_t av1_heap_bytes(void)`. It returns the current requested bytes of live Rust heap allocations
from `rav1g.dll` or the C-linked `rav1g.lib`, including the parser and shared state across all decoder
instances. It is always on and can be read from any thread while decoding. The count excludes
allocator overhead, native allocations outside the Rust allocator, device buffers, pipeline states
and other GPU objects. See the `MEMORY` lines and `Rav1gConfiguration` for device memory. When linked
into a Rust executable such as `rav1g-dec`, the global allocator also counts the executable's Rust
heap. `rav1g-dec` prints that count in its `PROCESS` lines.

To limit overhead on the console's shared CPU cores, each successful allocation or reallocation
and each free updates one relaxed atomic counter. A read is a relaxed atomic load.

## Interface version 3: the retired switches, the source peak and the input chroma

Released in `v0.8.0-alpha.1` (fingerprint `f4f314d6ea9678c2`). It takes out the retired switches and adds
the display pass's source peak from the HDR metadata and the Catmull-Rom input chroma
([above](#the-source-peak-and-the-input-chroma-interface-version-3)): `Rav1gDisplay::max_cll_nits` and
`mastering_max_nits` in two of its three reserved words (the struct keeps its size; `reserved` is one
word), `Rav1gFrame::display_source_peak_nits` behind `source_color`. A display pass of version 2 with
these at 0 differs only in its image: PQ streams with metadata take its peak, every stream the cubic
chroma (the two `av1_*` switches give version 2's image back).

The retired switches: `rav1g.h` loses what only test runs used, A/B switches whose new path is the default
and experiments that lost ([test-player.md](test-player.md#retired-switches)):

- the functions `rav1g_set_cdef_v2`, `rav1g_set_intra_opt`, `rav1g_set_clears`, `rav1g_set_async_clear`,
  `rav1g_set_lf_h_split` and `rav1g_set_intra_edge_fix`, and the constants `RAV1G_CLEARS_*`. Their
  defaults are what the decoder does: CDEF through `cdef_filter_v3`, the optimized intra kernels, no
  clears of a slot (the wavefront of intra prediction at the edges of the tiles), the horizontal loop
  filter in one dispatch per plane.
- the parser option bits `RAV1G_PARSER_OPTION_LATE_LISTS` (16), `_CLEAR_GRID` (32), `_GPU_GRID_CHECK`
  (1024) and `_GPU_PRED_LISTS` (4096). The other bits keep their values, and
  `RAV1G_PARSER_OPTIONS_DEFAULT` is 2566 as before. `rav1g_decoder_create` refuses settings with one of
  the four retired bits (`RAV1G_STATUS_INVALID_PARAM`, the bits in `rav1g_last_error`) rather than
  ignoring them; 1 and 256, retired earlier, still mean nothing.

An application that uses none of them (`rav1g_settings_default`, the perf callback) only takes the new
header and checks for version 3. `av1_perf.h`, which an application may copy for the timing record,
loses the declarations of the internal `av1_*` setters of the same switches; `av1_perf_frame` keeps its
layout (640 bytes on x64, 22 GPU stages: `slot_clear`, `pred_count` and `pred_scan` keep their places and
have no time any more).

**Retired in 0.8.0-alpha.3, interface version 3 as before.** The declarations below stayed exactly as they
were (the fingerprint is `f4f314d6ea9678c2`), only their comments changed, and they went with interface
version 4 ([below](#interface-version-4-rav1g_decoder_flush-the-pipeline-states-on-demand-the-retired-declarations-out)):

- the second intra path (`intra_v2.hlsl`, slower on the console): `rav1g_set_intra_v2` does nothing (a
  call with `true` writes a log line that is not an error, `rav1g_set_log_callback`, saying so), and
  `rav1g_decoder_create` refuses `Rav1gSettings::intra_v2` set to true (`RAV1G_STATUS_INVALID_PARAM`,
  the reason in `rav1g_last_error`), as it refuses the retired parser bits. `rav1g_settings_default`
  leaves it false, as it did. `av1_perf_frame::intra_v2` keeps its place and is always 0.
- the fast inter path (`inter_fast.hlsl`, not faster on the console): `rav1g_set_inter_fast` does nothing
  (a call with a mode that is not 0 writes such a log line), `rav1g_decoder_create` refuses
  `Rav1gSettings::inter_fast` set to true in the same way, and `RAV1G_INTER_FAST_*` stay defined, with the
  same values, until the next interface version. The sections of the inter breakdown by motion vector
  class (`AV1_PERF_INTER_SINGLE_COPY` ... `AV1_PERF_INTER_COMP_AVG_FAST_LAST` of `av1_perf.h`) keep their
  numbers and have no time.

An application that sets neither field and calls neither function (Bale) changes nothing: the default
path is the one it ran, and the library compiles 96 pipeline states at `rav1g_device_create` instead of
the 106 of `v0.8.0-alpha.2` (`-intrafilterlegacy` took one, these two nine).

## Interface version 4: `rav1g_decoder_flush`, the pipeline states on demand, the retired declarations out

Fingerprint `c17bb089cbe25bb3` (`tools/rav1g-header/abi.txt`; `f24269ad5a9dad3f` before the pipeline
states on demand, never released). What changed in `rav1g.h`:

- **New:** `enum Rav1gStatus rav1g_decoder_flush(struct Rav1gDecoder *decoder)`, the seek
  ([Seeking](#seeking-flush-and-go-on-with-the-same-decoder)); `Decoder::flush` in the Rust interface.
- **New:** the pipeline states on demand ([Preparing the pipeline states](#preparing-the-pipeline-states-interface-version-4)):
  `struct Rav1gDeviceSettings` (`pipeline_threads`, `prepare`, six reserved words that must be 0) and
  `rav1g_device_create_with_settings`, the `RAV1G_PREPARE_*` constants, `Rav1gStreamInfo::film_grain_params_present`
  and `enable_superres` behind `color` (**the layout of `Rav1gStreamInfo` changed**: two `bool`s at its
  end), and `Rav1gSettings::stream` (a `Rav1gStreamInfo`) behind `display`. `rav1g_device_create` keeps its
  signature and prepares every state, as before: an application that says nothing behaves as now. The
  Rust interface has `DeviceSettings`, `Prepare`, `Device::with_d3d12_settings`, `Device::new_with`,
  `Device::from_raw_settings`, `Settings::stream` and the two `StreamInfo` fields. A second creation
  function, not another parameter of `rav1g_device_create`: an application that does not prepare keeps
  its call unchanged, and the struct's reserved words take later device settings without another
  function.
- **Removed** (retired in 0.8.0-alpha.3, doing nothing since): `rav1g_set_intra_v2`,
  `rav1g_set_inter_fast`, the constants `RAV1G_INTER_FAST_ON`, `_SINGLE_ORIGINAL`, `_COMPOUND_ORIGINAL`,
  `_LISTS_ONLY`, and the two fields `Rav1gSettings::intra_v2` and `Rav1gSettings::inter_fast`. **The
  layout of `Rav1gSettings` changed**: the two `bool`s were between `low_memory` and `packed_10x3`, and
  every field behind them moves. An application recompiles against the new header and fills the settings
  with `rav1g_settings_default` as before; one that set the two fields to false drops those lines.
- **Comments that say more** (no declaration): `Rav1gOutput::get_image` returning non-zero costs that
  frame's output only (it was said to fail the temporal unit; [The image pool](#the-image-pool-get_image-waits-it-does-not-fail));
  `unused` also comes on the completion thread, for the images of frames a flush dropped; a flush calls
  no `end_of_frames`.

The library changed with it in one place an application of version 3 sees without a flush: with one frame
in parse, a `show_existing_frame` whose image `get_image` refused no longer drops the rest of its temporal
unit and the refresh of a shown key frame (7.21); it is not shown, and the decode call returns
`RAV1G_STATUS_MEMORY`, as with more than one frame in parse.

What an application (Bale's fork) adjusts:

1. Take the new `rav1g.h`, check for `RAV1G_ABI_VERSION` 4 at load time, and resolve
   `rav1g_decoder_flush`.
2. Recompile: `Rav1gSettings` has another layout. Remove any use of the four removed declarations.
3. On a seek, after the drain it does now (or instead of it: the drain is no longer needed), call
   `rav1g_decoder_flush` once, before the first packet from the new place. Its `get_image` that
   returns non-zero while it seeks stays as it is; the flush drops those frames and does not return
   their errors. The frames that come out after the flush are all of the new place: the generation
   check of `user_data` keeps working and finds nothing of before.
4. Images of frames a flush dropped while the GPU wrote them come back through `unused` on the
   decoder's completion thread (the pool is shared between threads already: `frame` comes on that
   thread).
5. After the flush, the packets from the new place go in as they are; the container's configOBUs need
   not be passed again (the sequence header is kept), and passing them does no harm.
6. Recompile for the two `bool`s at the end of `Rav1gStreamInfo` and the new `Rav1gSettings::stream`
   (`rav1g_settings_default` zeroes it: nothing else to do for the behaviour of before).
7. To shorten the prewarm: create the device with `rav1g_device_create_with_settings` and the
   `RAV1G_PREPARE_*` bits of the title (its bit depth; the display pass of its transfer when the pass is
   used, none on an HDR display; film grain and super-resolution when its sequence header has them, which
   `rav1g_peek_stream_info` now says), and put the `Rav1gStreamInfo` of the stream's key frame unit into
   `Rav1gSettings::stream` at every decoder creation. A decoder of a stream the device did not prepare for
   compiles its states at its creation ("PIPELINE decoder creation ... waited X ms"); it decodes the same.
   Before the title is known: the bits of the likely titles without `RAV1G_PREPARE_ONLY`, which prepares
   everything, those first.

## Loading the library at run time: the interface version

`rav1g_abi_version()` returns `RAV1G_ABI_VERSION` of the `rav1g.h` the library was built with. A loader
(`LoadPackagedLibrary`, `GetProcAddress`) calls it first and refuses a library whose value is not the
`RAV1G_ABI_VERSION` of the header it was compiled with. The number is raised whenever a declaration of
the header changes (a struct, an enum, a function), not for a constant, a comment or a change inside the
library: `rav1g-header --check` (CI) fails when the declarations of the header have changed and the
number has not (`tools/rav1g-header/abi.txt` has the fingerprint of the declarations of each version).
Version 1 is the interface since package 0.2.202; a library older than that has no `rav1g_abi_version`,
and a loader that finds no such export refuses it too. `rav1g_version()` is the text for a log.
Version 2 (released in `v0.7.0-alpha.1`, fingerprint `4c4ff3bb6491dd86`, with `Rav1gDisplay::dither` in
the first of its four reserved words) adds the display pass: `Rav1gDisplay`, `Rav1gSettings::display` behind `output`,
`Rav1gFrame::display_transform`, `source_width`, `source_height` and `source_color` behind `format`, the
`RAV1G_DISPLAY_TRANSFORM_*`, `RAV1G_TONE_CURVE_*` and `RAV1G_DISPLAY_DITHER_*` constants ([The display pass](#the-display-pass-interface-version-2)). An application
of version 1 recompiled against it and filling the settings with `rav1g_settings_default` gets the
output of version 1. Version 3 (released in `v0.8.0-alpha.1`, fingerprint `f4f314d6ea9678c2`) takes the retired switches out and adds the display pass's
source peak and input chroma ([Interface version 3](#interface-version-3-the-retired-switches-the-source-peak-and-the-input-chroma)).
Version 4 (fingerprint `c17bb089cbe25bb3`, not released yet) adds `rav1g_decoder_flush` and the
pipeline states on demand (`rav1g_device_create_with_settings`, `Rav1gSettings::stream`) and removes the
declarations retired in 0.8.0-alpha.3, with other layouts of `Rav1gSettings` and `Rav1gStreamInfo`
([Interface version 4](#interface-version-4-rav1g_decoder_flush-the-pipeline-states-on-demand-the-retired-declarations-out)).

## Releases

A tag `v<version>` (the workspace version reported by `rav1g_version()`) runs the release checks,
including the shader-pick and parser-switch conformance checks. The extended frame/thread matrix
and uavsync experiments have separate triggers. After the required checks pass, the `release`
job publishes a GitHub pre-release with the following files.

| File | What |
| --- | --- |
| `rav1g.dll` | the library of the default package (no C, linked by lld-link, the app runtime, DXC `cs_6_0` shaders) |
| `rav1g.dll.lib`, `rav1g.pdb` | its import library and its symbols |
| `rav1g.h` | the interface it was built with (`RAV1G_ABI_VERSION`) |
| `rav1g-licenses.zip` | the licences a redistribution carries: rav1g (BSD-2-Clause), AOM's patent licence, rav1d, the notices of the linked crates |
| `SHA256SUMS` | the SHA-256 of each, for an application that pins the release |

An application copies `rav1g.h` from the release (or from the tagged commit) and pins `rav1g.dll` by
the tag and its SHA-256. The first release is `v0.4.0-alpha.1` (2026-11-18). `v0.4.0-alpha.2` (2026-11-18, interface version 1 as before) has the 96-byte mode info record, four pipeline slots and the mode info grid built by the GPU above 2560x1440 (487.8 MiB of device buffers at 3840x2160 10-bit), and the high-bit-depth intra shader with three group syncs. It is the last release of FXC `cs_5_0` shaders (branch `fxc-sm5`). `v0.5.0-alpha.1` (2026-11-19, interface version 1 as before) is the first of branch `main` with DXC `cs_6_0` shaders: on the console 2 to 4 % less GPU time a 4K frame than FXC (loop restoration, the output copy and inter prediction are faster), the same frames, and about 20 MiB more app memory for the pipeline states (116.6 instead of 96.0 MiB after they are created). A device without Shader Model 6.0 is refused: `rav1g_device_create` returns null and `rav1g_last_error` says why. `v0.5.0-alpha.2` (2026-11-20, interface version 1 as before) has every shader ported to Shader Model 6 (intra prediction, loop restoration, loop filter, film grain, inter prediction, CDEF, the copy, transform and clear passes): on the console the heaviest second of a 4K 10-bit film with film grain takes about 790 instead of about 980 ms of GPU time (24.4 to 30.5 frames a second at full speed), with the same frames and the same device memory (488.8 MiB at 3840x2176 10-bit with four slots). It decodes all 765 valid streams of the Argon Profile 0 conformance set within its 4096x2176 limit bit-exact ([testing/argon/RESULTS.md](../testing/argon/RESULTS.md)): the fixes are in palette blocks, 10-bit intra block copy, overlapped prediction, film grain of odd sizes and buffers of dense or narrow frames, and the mode info pools now grow when a frame needs more. The library has no C any more (its shader table is Rust). `v0.6.0-alpha.1` (2026-11-22, interface version 1 as before) plays high-bitrate 4K in real time on the console in the idle state: a 40 Mbps 10-bit 4K60 stream with no dropped frame, a 46 Mbps 10-bit 4K50 stream with 4 late frames in 300 (key frames), where `v0.5.0-alpha.2` dropped hundreds. The parse gives the frames of one-tile streams to more cores: four threads and four frames in parse are the default above 2560x1440 (two and two before; a 100 Mbps 4K60 stream 50.8 to 63.9 frames a second at full speed, 46 Mbps 4K50 62.9 to 68.2, 40 Mbps 4K60 72.1 to 80.7), the block lists are counted a superblock row behind the entropy decoder on idle parse threads, a frame waits only for the reference rows its entropy decode reads, AC tokens are packed and the film grain templates are built on the CPU. The GPU side has faster intra wavefront steps (the heaviest second of the 4K 10-bit film with grain 790 to about 680 ms of GPU time) and a fix to the count of the samples above a block that the intra edge filter reads (AV1 7.11.2.4) in the 10-bit and second intra shaders. The device buffers are the same (488.4 MiB at 3840x2176 10-bit with four slots); the parse threads may keep up to about 4.5 logical CPUs busy on the heaviest streams (`threads` caps them). `v0.6.0-alpha.2` (2026-11-23, interface version 1 as before) takes less GPU time per 4K frame when the output is a semi-planar texture the decoder's shaders may write (`RAV1G_OUTPUT_SEMI_PLANAR` with unordered access, what Bale's image pool creates): the last postfilter stage (CDEF, super-resolution or loop restoration) writes the NV12/P010 output image itself instead of a separate full-frame copy pass, and a frame no later frame can read (refresh_frame_flags 0, AV1 7.20) skips its frame buffer write. On the console a 40 Mbps 10-bit 4K60 stream takes 8.9 instead of 9.9 ms of GPU time a frame, a 100 Mbps one 9.3 instead of 9.8; frames without any postfilter still take the copy. CDEF uses packed skip masks (64 KiB more device memory over four slots, 488.5 MiB at 3840x2176 10-bit). Same frames. `v0.6.0-alpha.3` (2026-11-23, interface version 1 as before) is the same decoder; its timing record (`av1_perf_frame`, the internal `av1_perf.h` that an application copies) ends with the user data of the frame's temporal unit, so that an application can join rav1g's per-frame times with its own log; the record grows from 624 to 632 bytes (a copy of the header updates its size check). `v0.7.0-alpha.1` (2026-11-24) is interface version 2: the optional display pass (`Rav1gSettings::display`, "The display pass" above) writes each output image at the display size, downscaled in linear light and, for HDR on an SDR display, tone-mapped (BT.2390) and gamut-converted to BT.709, in one pass at the end of the frame; with `display` all zero (`rav1g_settings_default`) the output is that of version 1. On the console the pass takes 1.0 / 1.2 ms per 4K frame (SDR / HDR10) at 1920x1080, 1.1 / 1.5 ms at 2560x1440 and 1.5 / 1.8 ms at 3840x2160 (1:1 tone map), against 1.1 ms for the plain 4K output it replaces. It also has the CPU parse changes since `v0.6.0-alpha.3` (1-2.5% faster on the console), and the timing record grows to 640 bytes (`AV1_PERF_GPU_DISPLAY`, `user_data` at 632). `v0.8.0-alpha.1` (2026-11-24) is interface version 3 ([Interface version 3](#interface-version-3-the-retired-switches-the-source-peak-and-the-input-chroma)): `rav1g.h` loses the retired test switches (six functions, `RAV1G_CLEARS_*`, four parser option bits, which `rav1g_decoder_create` now refuses); the display pass takes a PQ stream's source peak from its HDR metadata (MaxCLL, else the mastering display maximum, the smaller of the two when both, 400 to 10000 nits; the stream's metadata OBUs first, then `Rav1gDisplay::max_cll_nits` and `mastering_max_nits` from the application's container), reports it in `Rav1gFrame::display_source_peak_nits`, and upsamples the input chroma with a Catmull-Rom cubic at the stream's siting. The tone map of peaks above about 1200 nits read the wrong intervals of its gain table in version 2; fixed. On the console the pass takes 1.23 / 1.49 ms per 4K frame (SDR / HDR10) at 1920x1080, 1.76 / 2.13 ms at 2560x1440 and 2.42 / 2.60 ms at 3840x2160. The decoded frames are unchanged; the library has 9 shaders fewer (106 pipelines) and about 5300 lines less of retired code. `v0.8.0-alpha.2` (2026-11-26, interface version 3 as before; `rav1g.h` changed in comments only) starts decoding in the middle of a stream ([Starting in the middle of a stream](#starting-in-the-middle-of-a-stream-av1-76-random-access)): a frame that names a reference slot no frame has been decoded into since the decoder was created (RefValid, AV1 6.8.2, 7.6) is skipped with `RAV1G_STATUS_OK` and counted in a `SKIPPED` log line instead of failing the stream with `RAV1G_STATUS_CORRUPT_FRAME`, which is now real damage only; output starts with the first frame whose references were all decoded. From dav1d (`third_party/rav1d/PATCHES.md`): a frame-thread hang after a decoding error is fixed (dav1d 2a0775ca), a frame larger than its sequence header's maximum is refused (f8ab763d, AV1 5.9.5), and the temporal motion vector scan takes runs of identical records at once (028ea64c, 0.1-0.16 % fewer parse instructions on 4K). The display pass's 1:1 and 3:2 paths carry their chroma window from quad to quad, the image byte for byte that of `v0.8.0-alpha.1`: on the console 1.31 / 1.75 ms per 4K frame (SDR / HDR10) at 2560x1440 (1.76 / 2.13 before) and 1.61 / 2.01 ms at 3840x2160 (2.42 / 2.60), 1.20 / 1.59 ms at 1920x1080 (1.23 / 1.49). The decoded frames are unchanged. `v0.8.0-alpha.3` (2026-11-27, interface version 3 as before; `rav1g.h` changed in comments only) retires the last A/B variants: `rav1g_set_intra_v2` and `rav1g_set_inter_fast` do nothing (a log line says so), `Rav1gSettings::intra_v2` and `inter_fast` set are refused (`RAV1G_STATUS_INVALID_PARAM`), all four to be removed with the next interface version; the internal `-intrafilterlegacy` and `-intrasingleedgelegacy` are gone. `rav1g_device_create` compiles 96 pipeline states instead of 106 (about 0.6 s and a few MiB of app memory less at the prewarm, from the 6.5 s and 77 MiB measured for about 99). The default decoder's device memory and the decoded frames are unchanged. `v0.9.0-alpha.1` (2026-11-28) is interface version 4 ([Interface version 4](#interface-version-4-rav1g_decoder_flush-the-pipeline-states-on-demand-the-retired-declarations-out)): `rav1g_decoder_flush` drops the frames in flight and empties the reference slots for a seek (AV1 7.5, 7.6, 7.20), so that a seek inside one decoder decodes as a new decoder started there; `rav1g_device_create_with_settings` says which pipeline states to prepare (`Rav1gDeviceSettings::prepare`: bit depths, display-pass modes, film grain, super-resolution, scaled references) and a decoder compiles the others it needs (`Rav1gSettings::stream`); the declarations retired in `v0.8.0-alpha.3` are gone, and `Rav1gSettings` and `Rav1gStreamInfo` changed their layout. On the console (test player, 4 threads, two fresh launches each) preparing a 10-bit stream with the PQ display pass compiles 56 states in 5.8 s instead of 96 in 7.9 s (22 instead of 35 s of compile in all), a decoder of such a stream waits 0 ms, and the 8 scaled-reference states compile in 0.8 s in the background with no cost to the first 600 frames of a 4K60 HDR10 60 Mbps stream (80.5 / 82.3 fps against 78.6 / 79.2). A refused `get_image` leaves its frame decoded (only its output is lost). The decoded frames are unchanged (CI md5, Argon). `v0.9.0-alpha.2` (2026-11-28, interface version 4 as before) says why a frame's parse failed ([When the parse of a frame fails](#when-the-parse-of-a-frame-fails)): the error detail and a `PARSE FAILED` log line name the reason (a symbol read past the tile's end, an intra block copy vector, a tile size, the sink without room and why, ...), the tile and superblock, and the frame's header and reference slots, and rav1d's own log lines reach the log callback (`RAV1D ...`). The decoded frames are unchanged. `v0.9.0-alpha.3` (2026-12-01, interface version 4 as before; `av1_perf.h` gains `av1_heap_bytes`) reports the CPU heap the library holds: `uint64_t av1_heap_bytes(void)` in `av1_perf.h`, thread-safe, the current bytes of its live Rust heap allocations (device buffers and pipeline states are not in it), from a counting allocator that costs one relaxed atomic operation per allocation. The decoded frames are unchanged. `v0.9.0-alpha.4` (2026-12-22, interface version 4 as before; `rav1g.h` changed in comments only) compiles the prepared pipeline states below the application's UI ([Preparing the pipeline states](#preparing-the-pipeline-states-interface-version-4)): the threads run at the lowest priority, a decoder creation waits only for the states its stream needs and raises only those, one thread finishes the rest, and `rav1g_device_wait_pipelines` only waits. Measured in an application on the console while all 96 states compile on 6 threads (about 7 s), against `v0.9.0-alpha.2`: 2 instead of 21 UI calls wait more than 33 ms, a key press is answered in 177 instead of 336 ms (95th percentile; 165 without the compile), a 1080p H.264 film opened as it starts takes 4.5 instead of 6.6 s (4.4 without it) and a 4K AV1 film 7.5-8.0 instead of 8.8 s. The budget guard keeps 1 MiB for every state that is not finished. The decoded frames are unchanged. `v0.9.0-alpha.5` (2026-12-22, interface version 4 as before; `rav1g.h` changed in comments only) prepares the states by the kind of stream that needs them and takes a hint: the `RAV1G_PREPARE_*` bits without `RAV1G_PREPARE_ONLY` prepare every state, those of the kinds named first ([Preparing the pipeline states](#preparing-the-pipeline-states-interface-version-4)). An application that creates a decoder while the states compile waits less for them. Measured in an application on the console, a title opened about 2 s after the preparation began shows its first picture after 2.5 instead of 3.5 s (4K HDR10 on an SDR display, `RAV1G_PREPARE_BIT_DEPTH_10 | RAV1G_PREPARE_DISPLAY_PQ` named, against nothing named) and after 2.0 instead of 3.3 s (1080p SDR, `RAV1G_PREPARE_BIT_DEPTH_8`), with no missed frame. An application that names nothing gets the display passes and the 10-bit states early and the 8-bit states later than before: one that shows 8-bit titles should name them. The decoded frames are unchanged. `v0.9.0-alpha.6` (2026-12-23, interface version 4 as before; `rav1g.h` changed in comments only) is about damaged streams and about errors of the decoder itself, found by a review of the whole decoder. Up to `v0.9.0-alpha.5` the frames behind a lost one could be decoded from the wrong references, without an error; now a frame comes out right or is missing with an error, and the undamaged frames of a damaged temporal unit are decoded ([When a stream is damaged](#when-a-stream-is-damaged)). A `show_existing_frame` of a lost frame is `RAV1G_STATUS_CORRUPT_FRAME` and no longer `RAV1G_STATUS_UNSUPPORTED_BITSTREAM`; a 12-bit stream, which came out as wrong pictures, is unsupported at its first sequence header, also behind damage in the same unit. A panic in the decoder, which could end the process or leave a call waiting for ever, is an error of the call, and of a flush that waits for the frame. With more than one frame in parse, a flush in the middle of a tile could make a later damaged tile write to freed memory; a `show_existing_frame` that got no image could take the commands of the next frame with it. The display pass shows HLG for an SDR white of a few nits too, which was black. New in the texts of `rav1g.h`: the context of a log, timing or dump callback that is replaced has to live as long as the decoders that are there. The decoded frames of a stream without damage are unchanged. `v0.9.0-alpha.7` (2026-12-23, interface version 4 as before, `rav1g.h` changed in comments only) decodes the same frames with less memory and less work. The device buffers of a decoder take 409.7 MiB for 3840x2160 10-bit with four slots (488.5 before), 276.8 MiB for 8-bit (344.1), and with the two slots of the default 117.1 and 81.5 MiB for 1920x1080 (132.9 and 93.9): the residuals share the back buffer, the wavefront grid is gone, and the lists of a frame are sized for what the frame has ([memory.md](memory.md)). The parser needs 10 MiB less memory. On the console the process takes 10 to 22 % less processor time a decoded frame (3.0 to 5.7 ms of all its threads, measured free running with five 4K streams against `v0.9.0-alpha.6`), and the GPU 0.14 to 0.31 ms less. When there is no memory for a list of the parse, the frame fails with an error, where the process ended. `v0.9.0-alpha.8` (2026-12-23, interface version 4 as before, `rav1g.h` changed in comments only) begins a decoder above 1920x1088 with small buffers for what the parse writes: 362.1 MiB of device buffers for 3840x2160 10-bit with four slots (409.7 before) and 229.1 MiB for 8-bit (276.8). A stream that needs more, by the size of a frame or by tiles that wait, moves the decoder to the buffers it had before, once; `device_size` of `Rav1gMemoryRequirements` is what the creation takes, and such a stream takes 47.7 MiB more for good and 85.5 MiB more for the few frames of the move ([memory.md](memory.md#small-pools-first)). The vertical edges of the loop filter are filtered in one pass, on the console 0.58 instead of 0.79 ms a frame for a 4K stream of 8 bits and as long as before for 10 bits. A frame that finds no memory for its restoration units fails with an error, where the process ended. `v0.9.0-alpha.9` (2026-12-23, interface version 4 and `rav1g.h` as before) needs less GPU time for the same samples: motion prediction, loop restoration and CDEF multiply with 24 bits where the factors fit, motion prediction loads six samples instead of eight where the outer two have no weight ([gpu-av1-decoder.md](gpu-av1-decoder.md#products-of-24-bits-2026-12-23)), and the vertical edges of the loop filter are filtered in shared memory ([the same](gpu-av1-decoder.md#the-vertical-loop-filter-in-shared-memory-2026-12-23)). On the console a 4K frame takes 0.1 ms less with a stream of 40 Mbit/s, 0.35 ms with one of 8 bits, and 0.6 and 1.6 ms with two films (5.9 and 12.1 ms before). The device buffers are those of `v0.9.0-alpha.8`. `v0.9.0-alpha.10` (2026-12-23, interface version 4 and `rav1g.h` as before) predicts intra blocks with one shader for each step, which works on blocks of one size and one kind of prediction at a time ([gpu-av1-decoder.md](gpu-av1-decoder.md#intra-prediction-by-one-shader-for-each-step-2026-12-23)): on the console that stage takes 36 to 64 % less GPU time, and a whole 4K frame 1.5 ms less with a stream of 40 Mbit/s (8.7 before), 0.4 ms with one of 46 Mbit/s and one of 8 bits, 0.55 and 0.2 ms with two films. The device has 92 pipeline states instead of 96, and preparing them all takes 7.3 s (8.5 before). At the right and lower edge of a frame the chroma of a lossless block is predicted inside the frame only (AV1 5.11.35). The device buffers of a decoder take up to 0.5 MiB more (362.5 MiB for 3840x2160 10-bit with four slots). `v0.9.0-alpha.11` (2026-12-28, interface version 4 and `rav1g.h` as before) adds the 0-LDS film grain shader (`film_grain_filter_v2` / `film_grain_filter_sp`, AV1 7.18.3), which cuts GPU film grain time on the console by 21 to 26 % on 4K 10-bit film grain content (planar 1.94-2.00 to 1.43-1.58 ms, semi-planar buffer 1.95 to 1.48 ms) and show-existing copies by 12 to 26 %. General `loop_restoration` on D3D12 uses 16x4 luma tiles (AV1 7.17), fixing a non-deterministic SGR radius-2 issue on the console while raising RDNA2 occupancy to 16 waves/SIMD. On the CPU parse side, it ports dav1d 1.6.0's MSAC store-to-load forwarding fix, branchless DC/MV sign negations, ARM64 unsigned pointer comparisons, CDF table shrinking (~936 B smaller `CdfContext`), and OBU edge-case checks (`tg_end >= cols * rows`, reduced still picture `major_level` offset), plus an unsplit `inter_tx` fast path and direct sized context stores (−4.7 to −7.5 % parse cycles on 4K). Also adds the portable `wgpu` backend (Vulkan/Metal/WebGPU) with Mali/Android shader optimizations, Kani proof harnesses for `rav1g-parse`, and a standalone `cargo-fuzz` target. The decoded frames are unchanged (CI md5, Argon, and 3,900/3,900 frames bit-exact on the console). `v0.9.0-alpha.12` (2026-12-29, interface version 4 and `rav1g.h` as before) fixes a multi-threaded `lcoef`/`ccoef` disjoint-slice borrow bug in `rav1d`'s `recon.rs` on 64x64 superblocks with adjacent tile columns (found by `cargo-fuzz`, verified with 2.28 million ASan fuzz runs over 8 hours with 0 crashes), and removes the internal test-only `av1_set_*` exports (`av1_set_panic_test`, `av1_set_poison_buffers`, `av1_set_stage_dump`, `av1_set_pipeline_prepare_test`, `av1_set_intra_step_timing`) from the release `rav1g.dll` (now gated behind the `test-exports` Cargo feature). The decoded frames are unchanged.

## A pipeline cache on disk: tried, and taken out (2026-11-18)

Compiling the 99 pipeline states takes about 6.5 s and 77 MiB of app memory on the console at every
device creation. A cache on disk (`rav1g_device_create_with_cache`, ABI 2, never released) kept them in
the app's LocalCache folder, as a D3D12 pipeline library or as the cached blob of each pipeline state;
on WARP both worked. On the console both removed the D3D12 device in a UWP app
(`CreatePipelineLibrary` and `GetCachedBlob` fail with `DXGI_ERROR_DEVICE_REMOVED`,
`GetDeviceRemovedReason` `DXGI_ERROR_DRIVER_INTERNAL_ERROR`), although the device reports both kinds of
cache as supported, and the GPU ran about 2.6 times slower afterwards until the console was restarted.
So the cache is gone again (the commits d9ad86a, d023fda, c9c93ab and 2030cac reverted) and the
interface is version 1 as released. An application hides the 6.5 s by creating the device early, before
the first stream needs it (Bale does it when an AV1 title's Detail page opens).
