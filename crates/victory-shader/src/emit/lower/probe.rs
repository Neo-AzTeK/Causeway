//! Diagnostics written into translated programs.

use super::super::bitcode::{Attr, Bin, V, pred};
use super::super::{STORE_PROBE_BYTES, STORE_PROBE_FAR, STORE_PROBE_RECORD};
#[cfg(doc)]
use super::super::Options;
use super::{Lower, Val, Why};
use crate::resource::Site;

impl Lower<'_> {
    /// Records the store at `site` of the `active` lanes, `off` bytes past
    /// `(lo, hi)`, where that is far ([`Options::store_probe`]).
    pub(super) fn probe_store(&mut self, site: Site, (lo, hi): (V, V), off: V, at: u32, active: Option<V>) -> Result<(), Why> {
        let place = self.x.p.blocks[site.0].insts[site.1].machine.offset as u32;
        if self.s.threads.is_none() {
            return Ok(());
        }
        let Val::I32(group) = self.compute_id("groupId.i32", 94, 0) else {
            return Err("a group id");
        };
        // The host's thread: `Lower::thread_id` only works at the start.
        let i32t = self.s.t.i32;
        let name = "flattenedThreadIdInGroup.i32";
        let thread = self.s.op(self.cur, name, Attr::ReadNone, i32t, 96, &[]);
        let far = self.s.m.i32(STORE_PROBE_FAR - 1);
        let far = self.s.m.cmp(self.cur, pred::IUGT, off, far);
        let far = match active {
            Some(active) => self.s.m.bin(self.cur, Bin::And, far, active),
            None => far,
        };
        let records = self.s.memory_dirty_handle();
        let outer = self.begin_guarded(Some(far));
        let (iu, i32t) = (self.s.m.undef(self.s.t.i32), self.s.t.i32);
        let (add, one, first) = (self.s.m.i32(0), self.s.m.i32(1), self.s.m.i32(at));
        let args = [records, add, first, iu, iu, one];
        let n = self
            .s
            .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
        let last = self.s.m.i32(STORE_PROBE_BYTES / STORE_PROBE_RECORD - 1);
        let room = self.s.m.cmp(self.cur, pred::IULT, n, last);
        let inner = self.begin_guarded(Some(room));
        let size = self.s.m.i32(STORE_PROBE_RECORD);
        let to = self.s.m.bin(self.cur, Bin::Mul, n, size);
        let base = self.s.m.i32(at + STORE_PROBE_RECORD);
        let to = self.s.m.bin(self.cur, Bin::Add, to, base);
        let (place, none, half) = (self.s.m.i32(place), self.s.m.i32(0), self.s.m.i32(16));
        let second = self.s.m.bin(self.cur, Bin::Add, to, half);
        let (all, align, void) = (self.s.m.i8(0xF), self.s.m.i32(4), self.s.t.void);
        for (to, v) in [(to, [place, off, lo, hi]), (second, [group, thread, none, none])] {
            let args = [records, to, iu, v[0], v[1], v[2], v[3], all, align];
            self.s
                .op(self.cur, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
        }
        self.end_guarded(inner, &[]);
        self.end_guarded(outer, &[]);
        Ok(())
    }
}
