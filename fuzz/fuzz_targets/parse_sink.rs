#![no_main]

use std::cell::UnsafeCell;
use std::sync::{Arc, Mutex};

use libfuzzer_sys::fuzz_target;
use rav1d::include::dav1d::headers::{Rav1dFrameHeader, Rav1dPixelLayout, Rav1dSequenceHeader};
use rav1d::parse::{
    ParseBlock, ParseColorCodes, ParseFrame, ParsePalette, ParseSettings, ParseSink, ParseSuperblock, ParseTile,
    ParseTxb, Parser,
};
use rav1g_parse::record::{self, RecordFrame};
use rav1g_sys::MB_MODE_INFO;

const MAX_COEFS: usize = 1024;
const MAX_WIDTH: i32 = 4096;
const MAX_HEIGHT: i32 = 2176;

struct Tile {
    scratch: Box<[i32; MAX_COEFS]>,
}

impl Tile {
    fn new() -> Self {
        Self { scratch: Box::new([0; MAX_COEFS]) }
    }
}

struct Frame {
    hdr: Rav1dFrameHeader,
    mi_cols: i32,
    mi_rows: i32,
    has_chroma: bool,
}

struct FrameSlot {
    frame: UnsafeCell<Option<Frame>>,
    tiles: UnsafeCell<Vec<UnsafeCell<Tile>>>,
}

impl FrameSlot {
    fn new() -> Self {
        Self { frame: UnsafeCell::new(None), tiles: UnsafeCell::new(Vec::new()) }
    }
}

struct FuzzSink {
    slots: Box<[FrameSlot]>,
    in_use: Mutex<Vec<bool>>,
}

// SAFETY: `ParseSink` guarantees `frame_begin`/`frame_end` run while no tile of that frame slot
// is in parse, and each tile is visited by one thread at a time.
unsafe impl Send for FuzzSink {}
unsafe impl Sync for FuzzSink {}

impl FuzzSink {
    fn new(frames: usize) -> Self {
        let slots = (0..frames).map(|_| FrameSlot::new()).collect();
        Self { slots, in_use: Mutex::new(vec![false; frames]) }
    }

    unsafe fn frame(&self, slot: usize) -> &Frame {
        unsafe { (*self.slots[slot].frame.get()).as_ref().expect("frame slot active") }
    }

    #[allow(clippy::mut_from_ref)]
    unsafe fn tile(&self, slot: usize, tile: usize) -> &mut Tile {
        unsafe { &mut *(&*self.slots[slot].tiles.get())[tile].get() }
    }
}

impl ParseSink for FuzzSink {
    fn sequence(&self, seq: &Rav1dSequenceHeader, _color: ParseColorCodes, _new: bool) -> Result<(), ()> {
        // Match rav1g's host limit so malformed huge headers don't OOM the fuzzer.
        if seq.max_width <= 0 || seq.max_height <= 0 || seq.max_width > MAX_WIDTH || seq.max_height > MAX_HEIGHT {
            return Err(());
        }
        Ok(())
    }

    fn frame_begin(&self, frame: &ParseFrame<'_>) -> Result<usize, ()> {
        let cols = usize::from(frame.frame_hdr.tiling.cols);
        let rows = usize::from(frame.frame_hdr.tiling.rows);
        assert!((1..=64).contains(&cols), "invalid tile cols {cols}");
        assert!((1..=64).contains(&rows), "invalid tile rows {rows}");
        assert!(frame.bw > 0 && frame.bh > 0, "invalid frame mi dims {}x{}", frame.bw, frame.bh);

        let slot = {
            let mut in_use = self.in_use.lock().unwrap();
            let Some(idx) = in_use.iter().position(|&used| !used) else {
                return Err(());
            };
            in_use[idx] = true;
            idx
        };
        let count = cols * rows;
        unsafe {
            let tiles = &mut *self.slots[slot].tiles.get();
            while tiles.len() < count {
                tiles.push(UnsafeCell::new(Tile::new()));
            }
            *self.slots[slot].frame.get() = Some(Frame {
                hdr: frame.frame_hdr.clone(),
                mi_cols: frame.bw,
                mi_rows: frame.bh,
                has_chroma: frame.seq_hdr.layout != Rav1dPixelLayout::I400,
            });
        }
        Ok(slot)
    }

    fn tile_begin(&self, _frame: usize, tile: &ParseTile) -> usize {
        assert!(tile.col_start <= tile.col_end && tile.row_start <= tile.row_end);
        tile.index
    }

    fn block(&self, frame_slot: usize, _tile: usize, block: &ParseBlock<'_>) {
        let frame = unsafe { self.frame(frame_slot) };
        let mut mi = MB_MODE_INFO::default();
        let seg = block.b.seg_id.get();
        assert!(seg < 8, "seg_id out of range: {seg}");
        let lossless = frame.hdr.segmentation.lossless[seg];
        let record_frame = RecordFrame {
            hdr: &frame.hdr,
            mi_cols: frame.mi_cols,
            mi_rows: frame.mi_rows,
            has_chroma: frame.has_chroma,
        };
        record::fill(&mut mi, &record_frame, block, lossless);

        // Shader-assumed invariants on MB_MODE_INFO.
        assert!(mi.sb_type < 22, "sb_type out of range: {}", mi.sb_type);
        assert!(mi.tx_size < 19, "tx_size out of range: {}", mi.tx_size);
        for &txs in &mi.inter_tx_size {
            assert!(txs < 19, "inter_tx_size out of range: {txs}");
        }
        assert!((0..8).contains(&mi.segment_id), "segment_id out of range: {}", mi.segment_id);
        assert!((0..=7).contains(&mi.ref_frame[0]), "ref_frame[0] out of range: {}", mi.ref_frame[0]);
        assert!((-1..=7).contains(&mi.ref_frame[1]), "ref_frame[1] out of range: {}", mi.ref_frame[1]);
        assert!(mi.palette_size[0] <= 8 && mi.palette_size[1] <= 8, "palette_size out of range: {:?}", mi.palette_size);
        assert!(mi.cfl_alpha_signs < 8, "cfl_alpha_signs out of range: {}", mi.cfl_alpha_signs);
        assert!(mi.interp_filters[0] < 4 && mi.interp_filters[1] < 4, "interp_filters out of range: {:?}", mi.interp_filters);
        assert!(
            i32::from(mi.mi_col) < frame.mi_cols && i32::from(mi.mi_row) < frame.mi_rows,
            "block ({}, {}) outside frame ({}, {})",
            mi.mi_col,
            mi.mi_row,
            frame.mi_cols,
            frame.mi_rows
        );
    }

    fn txb(&self, frame_slot: usize, tile: usize, txb: &ParseTxb) -> *mut i32 {
        assert!(txb.plane < 3, "txb plane out of range: {}", txb.plane);
        assert!((txb.tx as usize) < 19, "txb tx out of range: {:?}", txb.tx);
        assert!(txb.txtp <= 16, "txb txtp out of range: {}", txb.txtp);
        assert!(usize::from(txb.eob) < MAX_COEFS, "txb eob out of range: {}", txb.eob);
        assert!(txb.x4 >= 0 && txb.y4 >= 0, "negative txb coords ({}, {})", txb.x4, txb.y4);
        let state = unsafe { self.tile(frame_slot, tile) };
        state.scratch.as_mut_ptr()
    }

    fn palette(&self, _frame_slot: usize, _tile: usize, palette: &ParsePalette<'_>) {
        assert!(palette.plane < 2, "palette plane out of range: {}", palette.plane);
        assert!((2..=8).contains(&palette.pal_sz), "palette size out of range: {}", palette.pal_sz);
        assert!(palette.bw > 0 && palette.h > 0, "empty palette {}x{}", palette.bw, palette.h);
        let planes = if palette.plane == 0 { 0..1 } else { 1..3 };
        for colors in &palette.pal[planes] {
            let _ = &colors[..usize::from(palette.pal_sz)];
        }
        for row in 0..palette.h {
            let _ = &palette.map[row * palette.stride..][..palette.bw];
        }
    }

    fn superblock(&self, _frame_slot: usize, _tile: usize, superblock: &ParseSuperblock<'_>) {
        assert!(superblock.x4 >= 0 && superblock.y4 >= 0);
        for unit in superblock.lr {
            assert!(unit.plane < 3, "lr plane out of range: {}", unit.plane);
            assert!(unit.r#type <= 3, "lr type out of range: {}", unit.r#type);
            if unit.r#type == 3 {
                assert!(unit.sgr_idx < 16, "lr sgr_idx out of range: {}", unit.sgr_idx);
            }
        }
    }

    fn tile_end(&self, _frame_slot: usize, _tile: usize) {}

    fn frame_end(&self, frame_slot: usize, _ok: bool) -> bool {
        unsafe {
            *self.slots[frame_slot].frame.get() = None;
        }
        self.in_use.lock().unwrap()[frame_slot] = false;
        true
    }
}

/// Extract IVF frame payloads if `data` starts with `"DKIF"`, else return `None`.
fn parse_ivf_frames(data: &[u8]) -> Option<Vec<&[u8]>> {
    if data.len() < 32 || &data[..4] != b"DKIF" {
        return None;
    }
    let mut frames = Vec::new();
    let mut pos = 32;
    while pos + 12 <= data.len() && frames.len() < 32 {
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        pos += 12;
        if len > data.len() - pos {
            frames.push(&data[pos..]);
            break;
        }
        frames.push(&data[pos..pos + len]);
        pos += len;
    }
    Some(frames)
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let flags = data[0];
    let split_hint = usize::from(data[1]);
    let payload = &data[2..];

    let multi = (flags & 1) != 0;
    let threads = if multi { 2 } else { 1 };
    let frames = if multi { 2 } else { 1 };
    let lf_masks = (flags & 2) != 0;
    let mode = (flags >> 2) & 3;

    let settings = ParseSettings {
        threads,
        frames,
        operating_point: 0,
        frame_size_limit: (MAX_WIDTH * MAX_HEIGHT) as u32,
        lf_masks,
        tile_keeps_thread: (flags & 16) != 0,
    };
    let sink = Arc::new(FuzzSink::new(frames as usize));
    let Ok(parser) = Parser::new(&settings, sink) else {
        return;
    };

    if let Some(ivf_frames) = parse_ivf_frames(payload) {
        for (i, frame) in ivf_frames.iter().enumerate() {
            let _ = parser.send(frame);
            if mode == 2 && i == 1 {
                parser.flush();
            }
        }
    } else {
        match mode {
            0 => {
                let _ = parser.send(payload);
            }
            1 => {
                let mid = (payload.len() * split_hint) / 256;
                let _ = parser.send(&payload[..mid]);
                let _ = parser.send(&payload[mid..]);
            }
            2 => {
                let mid = (payload.len() * split_hint) / 256;
                let _ = parser.send(&payload[..mid]);
                parser.flush();
                let _ = parser.send(&payload[mid..]);
            }
            _ => {
                let a = (payload.len() * (split_hint & 0xF)) / 16;
                let b = a + ((payload.len() - a) * (split_hint >> 4)) / 16;
                let _ = parser.send(&payload[..a]);
                let _ = parser.send(&payload[a..b]);
                let _ = parser.send(&payload[b..]);
            }
        }
    }
    parser.wait();
});
