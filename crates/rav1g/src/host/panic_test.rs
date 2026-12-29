// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The test of a bug in the decoder (`av1_set_panic_test` of `dx/av1_perf.h`, the test flag -panictest;
//! docs/phase2-rav1d.md, "Panics"): a frame panics where it is set up, where a tile of it begins or where
//! it is recorded. A panic in the middle of a tile has its own switch (`ParseOptions::test_panic`).

use std::ffi::c_int;
use std::sync::atomic::{AtomicI32, Ordering};

use crate::sys::AV1_PANIC_OFF;

static PLACE: AtomicI32 = AtomicI32::new(AV1_PANIC_OFF);
static FRAME: AtomicI32 = AtomicI32::new(0);

/// `av1_set_panic_test` (`dx/av1_perf.h`).
#[cfg_attr(feature = "test-exports", unsafe(no_mangle))]
pub extern "C" fn av1_set_panic_test(place: c_int, frame: c_int) {
    FRAME.store(frame, Ordering::Relaxed);
    PLACE.store(place, Ordering::Relaxed);
}

/// Whether the frame with this number of its decoder (`av1_frame_thread_data::frame_number`, from 0) is
/// the one that panics at `place`.
pub(crate) fn due(place: c_int, frame_number: c_int) -> bool {
    PLACE.load(Ordering::Relaxed) == place && FRAME.load(Ordering::Relaxed) == frame_number + 1
}

/// Panics when it is due.
pub(crate) fn at(place: c_int, frame_number: c_int) {
    assert!(!due(place, frame_number), "the test of a bug in the decoder (av1_set_panic_test)");
}
