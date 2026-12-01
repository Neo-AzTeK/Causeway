//! Diagnostics written into translated programs.

use super::super::bitcode::{Attr, Bin, V, pred};
use super::super::{PLACE_RECORD, STORE_PROBE_BYTES, STORE_PROBE_FAR, STORE_PROBE_RECORD};
#[cfg(doc)]
use super::super::Options;
use super::{Lower, Val, Why};
use crate::ir::Reg;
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

    /// Records that the group's first host thread runs the instruction at
    /// `site`, with its first four register operands (vector or scalar)
    /// ([`super::super::StoreProbe::places`]).
    pub(super) fn probe_place(&mut self, site: Site, at: u32) -> Result<(), Why> {
        if self.s.threads.is_none() {
            return Ok(());
        }
        let inst = &self.x.p.blocks[site.0].insts[site.1];
        let place = inst.machine.offset as u32;
        let mut operands = Vec::new();
        for &(reg, v) in &inst.reads {
            if matches!(reg, Reg::V(_) | Reg::S(_)) && operands.len() < 4 {
                operands.push(self.i32_of(v)?);
            }
        }
        let none = self.s.m.i32(0);
        operands.resize(4, none);
        let active = self.register_guard(site.0, site.1)?;
        let Val::I32(group) = self.compute_id("groupId.i32", 94, 0) else {
            return Err("a group id");
        };
        let i32t = self.s.t.i32;
        let name = "flattenedThreadIdInGroup.i32";
        let thread = self.s.op(self.cur, name, Attr::ReadNone, i32t, 96, &[]);
        let first = self.s.m.cmp(self.cur, pred::EQ, thread, none);
        let first = match active {
            Some(active) => self.s.m.bin(self.cur, Bin::And, first, active),
            None => first,
        };
        let records = self.s.memory_dirty_handle();
        let outer = self.begin_guarded(Some(first));
        let iu = self.s.m.undef(i32t);
        let (add, one, count) = (self.s.m.i32(0), self.s.m.i32(1), self.s.m.i32(at));
        // The place's exact count, in the area's first record (dword 1 + k).
        let k = self.x.store_probe.map_or(0, |p| p.places.iter().position(|&x| x == place).unwrap_or(0));
        let counter = self.s.m.i32(at + 4 + 4 * k as u32);
        let args = [records, add, counter, iu, iu, one];
        self.s
            .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
        let args = [records, add, count, iu, iu, one];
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
        let (place, mark, half) = (self.s.m.i32(place), self.s.m.i32(PLACE_RECORD), self.s.m.i32(16));
        let second = self.s.m.bin(self.cur, Bin::Add, to, half);
        let (all, align, void) = (self.s.m.i8(0xF), self.s.m.i32(4), self.s.t.void);
        let rows = [[place, mark, operands[0], operands[1]], [group, thread, operands[2], operands[3]]];
        for (to, v) in [(to, rows[0]), (second, rows[1])] {
            let args = [records, to, iu, v[0], v[1], v[2], v[3], all, align];
            self.s
                .op(self.cur, "rawBufferStore.i32", Attr::NoUnwind, void, 140, &args);
        }
        self.end_guarded(inner, &[]);
        self.end_guarded(outer, &[]);
        Ok(())
    }
}
