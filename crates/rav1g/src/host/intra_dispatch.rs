// SPDX-License-Identifier: BSD-2-Clause
//
// This source code is subject to the terms of the BSD 2 Clause License and the Alliance for Open Media
// Patent License 1.0. If the BSD 2 Clause License was not distributed with this source code in the LICENSE
// file, you can obtain it at www.aomedia.org/license/software. If the Alliance for Open Media Patent
// License 1.0 was not distributed with this source code in the PATENTS file, you can obtain it at
// www.aomedia.org/license/patent.

//! The lists of a step of the intra wavefront as dispatches of `intra_lean_hbd.hlsl`.
//!
//! A step has a list of blocks for each size of a transform block and each kind of prediction, one behind the
//! other in the buffer of the block records. The shader runs in thread groups of [`GROUP_THREADS`], and every
//! group has blocks of one list: a list begins with a group of its own, and the threads its last group has left
//! over do nothing. A dispatch takes up to [`LISTS`] lists, whose places are its inline constants. A list's blocks
//! end where the next list of the dispatch begins; the filter intra blocks, of which each has a group, have no
//! use for that end and may be from any place in the buffer.

use crate::gpu::MAX_GROUPS;

/// The lists of a dispatch at most (`LISTS` in the shader).
const LISTS: usize = 16;
/// The threads of a group of the shader, one wave of the console's GPU.
const GROUP_THREADS: u32 = 64;
/// The inline constants of a dispatch: two words a list, and the block behind the last one.
pub(super) const CONSTANTS: usize = 2 * LISTS + 1;
/// The first group of a place without a list.
const NO_LIST: u32 = 0xffff;

/// A dispatch that lists are added to.
pub(super) struct IntraDispatch {
    constants: [u32; CONSTANTS],
    lists: usize,
    groups: u32,
}

impl IntraDispatch {
    pub(super) fn new() -> Self {
        IntraDispatch { constants: [0; CONSTANTS], lists: 0, groups: 0 }
    }

    /// The thread groups of the lists so far.
    pub(super) fn groups(&self) -> u32 {
        self.groups
    }

    /// Adds a list: the blocks `first..first + count` of `1 << threads_log2` threads each. Returns how many of
    /// them the dispatch has room for; the others need another one.
    pub(super) fn add(&mut self, first: u32, count: u32, threads_log2: u32, kind: u32) -> u32 {
        let room = MAX_GROUPS - self.groups;
        // Blocks that fit: of a block with fewer threads than a group, several in each.
        let blocks = (u64::from(room) * u64::from(GROUP_THREADS)) >> threads_log2;
        let blocks = blocks.min(u64::from(count)) as u32;
        if self.lists == LISTS || blocks == 0 {
            return 0;
        }
        let place = 2 * self.lists;
        self.constants[place] = self.groups | threads_log2 << 16 | kind << 20;
        self.constants[place + 1] = first;
        // Behind the last list there is none, and its blocks end here.
        self.constants[2 * LISTS] = first + blocks;
        self.lists += 1;
        self.groups += (blocks << threads_log2).div_ceil(GROUP_THREADS);
        blocks
    }

    /// The inline constants of the dispatch and its thread groups; the next list begins a new one.
    pub(super) fn take(&mut self) -> ([u32; CONSTANTS], u32) {
        let end = self.constants[2 * LISTS];
        for place in self.lists..LISTS {
            self.constants[2 * place] = NO_LIST;
            self.constants[2 * place + 1] = end;
        }
        let taken = (self.constants, self.groups);
        *self = IntraDispatch::new();
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The list and the block a thread of the dispatch gets, as the shader finds them; `None` behind the blocks.
    fn block_of(constants: &[u32; CONSTANTS], group: u32, lane: u32) -> Option<(u32, u32, u32)> {
        let list = (0..LISTS).rev().find(|&list| group >= constants[2 * list] & 0xffff).unwrap();
        let word = constants[2 * list];
        let threads_log2 = word >> 16 & 15;
        let thread = (group - (word & 0xffff)) * GROUP_THREADS + lane;
        let block = constants[2 * list + 1] + (thread >> threads_log2);
        // The next list's first block is behind this one's last.
        let end = if list + 1 < LISTS { constants[2 * list + 3] } else { constants[2 * LISTS] };
        (block < end).then_some((block, thread & ((1 << threads_log2) - 1), word >> 20))
    }

    /// Every thread of every block runs once, in a dispatch the device takes, with the kind of its list.
    fn check(lists: &[(u32, u32, u32)]) -> usize {
        let mut dispatches = Vec::new();
        let mut dispatch = IntraDispatch::new();
        let mut first = 7;
        let mut expected = Vec::new();
        for &(count, threads_log2, kind) in lists {
            let (mut at, end) = (first, first + count);
            while at != end {
                let added = dispatch.add(at, end - at, threads_log2, kind);
                if added == 0 {
                    dispatches.push(dispatch.take());
                }
                at += added;
            }
            expected.extend((first..end).map(|block| (block, threads_log2, kind)));
            first = end;
        }
        if dispatch.groups() != 0 {
            dispatches.push(dispatch.take());
        }
        let mut next = expected.iter().flat_map(|&(block, log2, kind)| (0..1 << log2).map(move |at| (block, at, kind)));
        for (constants, groups) in &dispatches {
            assert!((1..=MAX_GROUPS).contains(groups));
            for group in 0..*groups {
                let threads: Vec<_> = (0..GROUP_THREADS).map(|lane| block_of(constants, group, lane)).collect();
                assert!(threads[0].is_some(), "a group without work");
                for thread in threads.into_iter().flatten() {
                    assert_eq!(Some(thread), next.next());
                }
            }
        }
        assert_eq!(next.next(), None);
        dispatches.len()
    }

    #[test]
    fn every_thread_has_its_block() {
        assert_eq!(check(&[]), 0);
        // One block of each size.
        for threads_log2 in 2..=10 {
            assert_eq!(check(&[(1, threads_log2, 5)]), 1);
        }
        // Lists that end inside a group, on its end and behind it.
        assert_eq!(check(&[(3, 10, 1), (15, 4, 5), (4, 4, 0), (17, 2, 3), (16, 2, 2), (1, 2, 1)]), 1);
        // As many lists as fit, and one more.
        let many: Vec<_> = (0..17).map(|list| (list + 1, 2 + list % 9, list % 6)).collect();
        assert_eq!(check(&many[..16]), 1);
        assert_eq!(check(&many), 2);
    }

    #[test]
    fn filter_intra_blocks_come_from_behind_the_others() {
        let mut dispatch = IntraDispatch::new();
        assert_eq!(dispatch.add(40, 3, 6, 6), 3);
        assert_eq!(dispatch.add(10, 20, 2, 1), 20);
        assert_eq!(dispatch.add(30, 10, 7, 5), 10);
        let (constants, groups) = dispatch.take();
        assert_eq!(groups, 3 + 2 + 20);
        assert_eq!(constants[..2], [6 << 16 | 6 << 20, 40]);
        assert_eq!(block_of(&constants, 3, 0), Some((10, 0, 1)));
        assert_eq!(block_of(&constants, 4, 15), Some((29, 3, 1)));
        assert_eq!(block_of(&constants, 4, 16), None);
        assert_eq!(block_of(&constants, 5, 0), Some((30, 0, 5)));
        assert_eq!(block_of(&constants, 24, 63), Some((39, 127, 5)));
    }

    #[test]
    fn a_dispatch_has_no_more_groups_than_the_device_takes() {
        // Exactly full, and a block more: of 1024 threads (16 groups), of 64 and of 4 (16 in a group).
        assert_eq!(check(&[(MAX_GROUPS / 16, 10, 1)]), 1);
        assert_eq!(check(&[(MAX_GROUPS / 16 + 1, 10, 1)]), 2);
        assert_eq!(check(&[(MAX_GROUPS, 6, 1)]), 1);
        assert_eq!(check(&[(MAX_GROUPS + 1, 6, 1), (1, 2, 4)]), 2);
        assert_eq!(check(&[(MAX_GROUPS * 16, 2, 1)]), 1);
        assert_eq!(check(&[(MAX_GROUPS * 16 + 1, 2, 1)]), 2);
        assert_eq!(check(&[(5, 2, 1), (MAX_GROUPS, 6, 3), (2, 7, 4)]), 2);
    }
}
