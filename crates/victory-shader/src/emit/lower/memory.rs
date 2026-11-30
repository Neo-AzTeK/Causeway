//! Title memory at addresses the program computes: the page-table lookup
//! (the contract is `emit`'s "Title memory").

use super::super::bitcode::{Attr, Bin, V, pred};
use super::super::shader::MEMORY_DROPS_WRITES;
use super::Lower;

/// How an access reaches title memory ([`Lower::memory`]): through which of
/// its piece's views ([`super::super::shader::MEMORY_VIEWS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MemoryAccess {
    /// A load of memory the program does not write, one nothing puts after a
    /// write ([`super::super::ordering`]), or one the console does not keep
    /// current either (scalar loads): the SRV.
    Read,
    /// A load that may have to see what the program wrote, in its own lane
    /// or in another group: the UAV.
    ReadWritten,
    /// A store or an atomic: the UAV, or the null one where the entry says
    /// that writes are dropped
    /// ([`super::super::shader::MEMORY_DROPS_WRITES`]).
    Write,
}

/// A page table lookup ([`Lower::memory`]).
struct MemoryEntry {
    handle: V,
    offset: V,
    /// Block × 4096 + page in the block.
    entry: V,
    block: V,
    /// The level-1 index: address bits 28-39.
    l1: V,
    /// No host copy holds the page.
    miss: V,
}

impl Lower<'_> {
    /// Title memory at a raw GPU address. Every access to an address the program computes goes through
    /// here: scalar and global loads, stores and atomics, the BVH node
    /// fetch, and in a program that uses title memory its root SRVs and UAVs
    /// ([`Self::raw_view`]). `(hi:lo)` is the 64-bit address of the access's
    /// first byte (`hi` holds bits 32-47), `bytes` its size, `access` its
    /// kind, `active` the lanes that access (`None`: all; the others look up
    /// but mark nothing). Returns a raw buffer handle (read-only for
    /// [`MemoryAccess::Read`]) and the address's byte offset in it; the
    /// access's dwords follow at `+ 4k`. Memory no host copy holds is the
    /// null view: reads give 0, writes are dropped. Contract (`emit` "Title
    /// memory"): a page table in the root SRV `t0` of
    /// [`super::super::shader::MEMORY_SPACE`]; the root UAV `u0` there takes a bit
    /// per page written and per page or 256 MiB region missed. May end in a
    /// new block: callers take [`Lower::cur`] afresh.
    // shortcut: one lookup per access, so its bytes are taken to lie in one
    // host copy of title memory (any access within a 64 KiB page does).
    pub(super) fn memory(
        &mut self,
        lo: V,
        hi: V,
        bytes: u32,
        access: MemoryAccess,
        active: Option<V>,
    ) -> (V, V) {
        let write = access == MemoryAccess::Write;
        #[cfg(test)]
        {
            self.memory_uav_loads += usize::from(access == MemoryAccess::ReadWritten);
        }
        let e = self.memory_entry(lo, hi, access);
        let c = self.cur;
        // Writes always mark (written or missed pages), reads only misses.
        let marks = match (write, active) {
            (true, Some(a)) => Some(a),
            (true, None) => None,
            (false, Some(a)) => Some(self.s.m.bin(c, Bin::And, e.miss, a)),
            (false, None) => Some(e.miss),
        };
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        // A miss marks its page's entry, or with no block its region's
        // level-1 index (bits 0-4095, block 0's entries, which no copy has).
        let zero = k(self, 0);
        let empty = self.s.m.cmp(c, pred::EQ, e.block, zero);
        let missed = self.s.m.select(c, empty, e.l1, e.entry);
        let first = self.s.m.select(c, e.miss, missed, e.entry);
        let mut bits = vec![first];
        if write {
            // A write marks the pages of its first and last byte (one block).
            let (last, k16) = (k(self, bytes - 1), k(self, 16));
            let end = self.s.m.bin(c, Bin::Add, lo, last);
            let a = self.s.m.bin(c, Bin::LShr, lo, k16);
            let b = self.s.m.bin(c, Bin::LShr, end, k16);
            let pages = self.s.m.bin(c, Bin::Sub, b, a);
            let next = self.s.m.bin(c, Bin::Add, e.entry, pages);
            bits.push(self.s.m.select(c, e.miss, first, next));
        }
        let bitmap = self.s.memory_dirty_handle();
        let at = self.begin_guarded(marks);
        let c = self.cur;
        let (k5, k31, k2, one) = (k(self, 5), k(self, 31), k(self, 2), k(self, 1));
        let iu = self.s.m.undef(self.s.t.i32);
        for n in bits {
            // Byte offset of the bitmap dword; operation 2 is OR.
            let word = self.s.m.bin(c, Bin::LShr, n, k5);
            let word = self.s.m.bin(c, Bin::Shl, word, k2);
            let bit = self.s.m.bin(c, Bin::And, n, k31);
            let bit = self.s.m.bin(c, Bin::Shl, one, bit);
            self.s.op(
                c,
                "atomicBinOp.i32",
                Attr::NoUnwind,
                self.s.t.i32,
                78,
                &[bitmap, k2, word, iu, iu, bit],
            );
        }
        self.end_guarded(at, &[]);
        (e.handle, e.offset)
    }

    /// [`Self::memory`]'s lookup in the page table.
    fn memory_entry(&mut self, lo: V, hi: V, access: MemoryAccess) -> MemoryEntry {
        let c = self.cur;
        let map = self.s.memory_handle();
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        // Level 1: (hi:lo) >> 28, 4096 entries for 40-bit addresses.
        let (k4, k28, k256) = (k(self, 4), k(self, 28), k(self, 256));
        let top = self.s.m.bin(c, Bin::Shl, hi, k4);
        let low = self.s.m.bin(c, Bin::LShr, lo, k28);
        let l1 = self.s.m.bin(c, Bin::Or, top, low);
        let inside = self.s.m.cmp(c, pred::IULT, hi, k256);
        let zero = k(self, 0);
        let l1 = self.s.m.select(c, inside, l1, zero);
        let two = k(self, 2);
        let at = self.s.m.bin(c, Bin::Shl, l1, two);
        let block = self.raw_dword(map, at);
        let block = self.s.m.select(c, inside, block, zero);
        // Level 2: block b holds 4096 entries of two dwords after level 1.
        let (k16, k12, mask, k3, first) =
            (k(self, 16), k(self, 12), k(self, 0xFFF), k(self, 3), k(self, 4096 * 4));
        let page = self.s.m.bin(c, Bin::LShr, lo, k16);
        let page = self.s.m.bin(c, Bin::And, page, mask);
        let entry = self.s.m.bin(c, Bin::Shl, block, k12);
        let entry = self.s.m.bin(c, Bin::Or, entry, page);
        let at = self.s.m.bin(c, Bin::Shl, entry, k3);
        let at = self.s.m.bin(c, Bin::Add, at, first);
        let named = self.raw_dword(map, at);
        let four = k(self, 4);
        let at = self.s.m.bin(c, Bin::Add, at, four);
        let start = self.raw_dword(map, at);
        let (index, drops) = (k(self, !MEMORY_DROPS_WRITES), k(self, MEMORY_DROPS_WRITES));
        let view = self.s.m.bin(c, Bin::And, named, index);
        // Block 0's first entry names the null views: no copy holds the page.
        let null = self.raw_dword(map, first);
        let miss = self.s.m.cmp(c, pred::EQ, view, null);
        // The piece's view for this access ([`super::super::shader::MEMORY_VIEWS`]);
        // writes that are dropped go to the null views' UAV.
        let (view, props) = if access == MemoryAccess::Read {
            (view, (11, 0))
        } else {
            let view = if access == MemoryAccess::Write {
                let dropped = self.s.m.bin(c, Bin::And, named, drops);
                let dropped = self.s.m.cmp(c, pred::EQ, dropped, drops);
                self.s.m.select(c, dropped, null, view)
            } else {
                view
            };
            let one = k(self, 1);
            (self.s.m.bin(c, Bin::Add, view, one), (11 | 0x1000, 0))
        };
        let handle = self.s.heap_handle(c, view, false, true, props);
        // Pages written here are marked in the page table's bitmap.
        self.s.view_index.remove(&handle);
        MemoryEntry {
            handle,
            offset: self.s.m.bin(c, Bin::Sub, lo, start),
            entry,
            block,
            l1,
            miss,
        }
    }
}
