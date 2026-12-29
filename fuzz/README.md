# Fuzzing `rav1g-parse` and `third_party/rav1d`

Standalone `cargo fuzz` package (excluded from the main Cargo workspace so normal builds and CI
are unaffected).

## Targets

- `parse_sink`: feeds arbitrary / mutated AV1 OBU or IVF payloads through `rav1d::parse::Parser`
  (single- and multi-threaded, single- and multi-frame, with/without `lf_masks`, chunked `send()`,
  and mid-stream `flush()`) and `rav1g_parse::record::fill`, asserting all shader-assumed bounds
  on `MB_MODE_INFO`, `ParseTxb`, `ParsePalette`, and `ParseSuperblock` under AddressSanitizer.

## Running locally or on a server

Requires nightly Rust and `cargo-fuzz`:

```sh
# Optional: seed a corpus directory from local IVF/OBU clips (never commit corpus files).
mkdir -p /path/to/corpus

# Run 2 workers overnight (e.g., 8 hours) with a 256 KiB max input size:
CARGO_TARGET_DIR=/var/mnt/scratch/tmp/rav1g-fuzz-target \
  cargo +nightly fuzz run --fuzz-dir fuzz parse_sink /path/to/corpus -- \
    -max_len=262144 -jobs=2 -workers=2 -max_total_time=28800
```

Crashes are written to `fuzz/artifacts/parse_sink/` and can be replayed with:

```sh
cargo +nightly fuzz run --fuzz-dir fuzz parse_sink fuzz/artifacts/parse_sink/<crash-file>
```
