// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! What the tests share: the bits and OBUs they write their streams with, and the watch over a parse that may
//! hang.

use std::io::{Write, stderr};
use std::process::abort;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::Duration;

/// The OBU types (AV1 6.2.2) all of them use.
pub const SEQUENCE_HEADER: u8 = 1;
pub const TEMPORAL_DELIMITER: u8 = 2;
pub const FRAME: u8 = 6;

/// Bits, the first one the highest of the first byte (`f(n)`, AV1 4.10.2).
#[derive(Default)]
pub struct Bits {
    pub bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    pub fn put(&mut self, value: impl Into<u32>, count: u32) {
        let value = value.into();
        for bit in (0..count).rev() {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= ((value >> bit & 1) as u8) << (7 - self.used % 8);
            self.used += 1;
        }
    }

    /// `trailing_bits` (5.3.4): the end of an OBU without tile data.
    pub fn end(mut self) -> Vec<u8> {
        self.put(1u32, 1);
        self.bytes
    }

    /// `byte_alignment` (5.3.5).
    pub fn align(&mut self) {
        self.used = self.used.next_multiple_of(8);
    }
}

/// An OBU with its header and its size field, which says `more` bytes than there are.
pub fn push_obu(out: &mut Vec<u8>, kind: u8, temporal_id: u8, payload: &[u8], more: usize) {
    let extension = temporal_id != 0;
    out.push(kind << 3 | u8::from(extension) << 2 | 2);
    if extension {
        out.push(temporal_id << 5);
    }
    let mut size = payload.len() + more;
    while size >= 0x80 {
        out.push(size as u8 | 0x80);
        size >>= 7;
    }
    out.push(size as u8);
    out.extend(payload);
}

/// Numbers that look random (xorshift).
pub struct Random(pub u64);

impl Random {
    /// A number below `end`.
    pub fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % end
    }

    pub fn one_in(&mut self, count: u64) -> bool {
        self.below(count) == 0
    }
}

/// Ends the whole test, and says where it was, when `run` takes longer than any parse does here.
pub fn unless_it_hangs<T>(what: &str, run: impl FnOnce() -> T) -> T {
    let (done, hangs) = channel::<()>();
    thread::scope(move |scope| {
        scope.spawn(move || {
            if hangs.recv_timeout(Duration::from_secs(100)) == Err(RecvTimeoutError::Timeout) {
                // Not with `eprintln!`, whose text the test would keep to itself.
                let _ = writeln!(stderr(), "{what}: the parse hangs");
                abort();
            }
        });
        let out = run();
        drop(done);
        out
    })
}
