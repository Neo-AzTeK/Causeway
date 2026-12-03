//! Diagnostics written into translated programs.

use super::super::bitcode::{Attr, Bin, V, pred};
use super::super::bitcode::Cast;
use super::super::{
    LOOP_PROBE_CUT, LOOP_PROBE_FROM, LOOP_PROBE_MAX, PLACE_RECORD, STORE_PROBE_BYTES, STORE_PROBE_FAR, STORE_PROBE_RECORD,
    VALUE_PROBE_AT, VALUE_PROBE_RECORD, VALUE_PROBE_RECORDS, VALUE_PROBE_SCALAR, ValueProbe,
};
use crate::io::Input;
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

    /// Notes a lane's count of a loop that went `next` times round, of a
    /// loop stopped at `limit` ([`super::super::StoreProbe::loops`]). The
    /// current block changes: callers read it afterwards.
    pub(super) fn probe_loop(&mut self, next: V, limit: u32, at: u32) {
        if self.s.threads.is_none() {
            return;
        }
        let records = self.s.memory_dirty_handle();
        let (iu, i32t) = (self.s.m.undef(self.s.t.i32), self.s.t.i32);
        let from = self.s.m.i32(LOOP_PROBE_FROM);
        let past = self.s.m.cmp(self.cur, pred::IUGT, next, from);
        // A nested loop's limit may be under `from`: the limit counts too.
        let stopped = self.s.m.i32(limit);
        let stopped = self.s.m.cmp(self.cur, pred::EQ, next, stopped);
        let either = self.s.m.bin(self.cur, Bin::Or, past, stopped);
        let outer = self.begin_guarded(Some(either));
        // DXIL atomic op codes: 0 add, 7 unsigned max.
        let (umax, add) = (self.s.m.i32(7), self.s.m.i32(0));
        let to = self.s.m.i32(at + 4 * LOOP_PROBE_MAX);
        let args = [records, umax, to, iu, iu, next];
        self.s.op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
        let inner = self.begin_guarded(Some(stopped));
        let (one, to) = (self.s.m.i32(1), self.s.m.i32(at + 4 * LOOP_PROBE_CUT));
        let args = [records, add, to, iu, iu, one];
        self.s.op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
        self.end_guarded(inner, &[]);
        self.end_guarded(outer, &[]);
    }

    /// Whether this lane is the one [`Options::value_probe`] follows, made
    /// in the entry block; `None` where the stage has no such lane.
    fn probe_lane(&mut self, probe: ValueProbe) -> Option<V> {
        if let Some(v) = self.probe_lane {
            return Some(v);
        }
        let entry = self.s.entry;
        let i32t = self.s.t.i32;
        let mut tests = Vec::new();
        match probe {
            ValueProbe::Pixel { x, y } => {
                if self.s.threads.is_some() {
                    return None;
                }
                for (c, want) in [(0, x), (1, y)] {
                    // (A float input is held as its bits.)
                    let Val::I32(f) = self.input(Input::Position(c)) else {
                        return None;
                    };
                    let f = self.s.m.cast(entry, Cast::Bitcast, f, self.s.t.f32);
                    let whole = self.s.m.cast(entry, Cast::FpToUi, f, i32t);
                    let want = self.s.m.i32(want);
                    tests.push(self.s.m.cmp(entry, pred::EQ, whole, want));
                }
            }
            ValueProbe::Thread { group, thread } => {
                self.s.threads?;
                for (c, want) in group.into_iter().enumerate() {
                    let Val::I32(g) = self.compute_id("groupId.i32", 94, c as u8) else {
                        return None;
                    };
                    let want = self.s.m.i32(want);
                    tests.push(self.s.m.cmp(entry, pred::EQ, g, want));
                }
                let name = "flattenedThreadIdInGroup.i32";
                let t = self.s.op(entry, name, Attr::ReadNone, i32t, 96, &[]);
                let want = self.s.m.i32(thread);
                tests.push(self.s.m.cmp(entry, pred::EQ, t, want));
            }
        }
        let first = tests[0];
        let all = tests[1..].iter().fold(first, |a, &t| self.s.m.bin(entry, Bin::And, a, t));
        self.probe_lane = Some(all);
        Some(all)
    }

    /// Records the register values the instruction at `site` wrote, where
    /// the lane [`Options::value_probe`] follows runs it.
    pub(super) fn probe_values(&mut self, site: Site) -> Result<(), Why> {
        let Some(probe) = self.x.value_probe else {
            return Ok(());
        };
        let inst = &self.x.p.blocks[site.0].insts[site.1];
        let place = inst.machine.offset as u32;
        let wrote: Vec<(u32, crate::ir::Value)> = inst
            .writes
            .iter()
            .filter_map(|&(reg, v)| match reg {
                Reg::V(n) => Some((u32::from(n), v)),
                Reg::S(n) => Some((VALUE_PROBE_SCALAR | u32::from(n), v)),
                Reg::Scc => None,
            })
            .collect();
        // (A value with no DXIL form is not recorded.)
        let mut values = Vec::new();
        for (reg, v) in wrote {
            if let Ok(x) = self.i32_of(v) {
                values.push((reg, x));
            }
        }
        if values.is_empty() {
            return Ok(());
        }
        let Some(lane) = self.probe_lane(probe) else {
            return Ok(());
        };
        let active = self.register_guard(site.0, site.1)?;
        let go = match active {
            Some(active) => self.s.m.bin(self.cur, Bin::And, lane, active),
            None => lane,
        };
        let records = self.s.view_writes_handle();
        let outer = self.begin_guarded(Some(go));
        let i32t = self.s.t.i32;
        let iu = self.s.m.undef(i32t);
        let (add, count, at) = (self.s.m.i32(0), self.s.m.i32(values.len() as u32), self.s.m.i32(VALUE_PROBE_AT));
        let args = [records, add, at, iu, iu, count];
        let n = self
            .s
            .op(self.cur, "atomicBinOp.i32", Attr::NoUnwind, i32t, 78, &args);
        let most = self.s.m.i32(VALUE_PROBE_RECORDS - values.len() as u32);
        let room = self.s.m.cmp(self.cur, pred::IULE, n, most);
        let inner = self.begin_guarded(Some(room));
        let size = self.s.m.i32(VALUE_PROBE_RECORD);
        let first = self.s.m.bin(self.cur, Bin::Mul, n, size);
        let place = self.s.m.i32(place);
        let (all, align, void) = (self.s.m.i8(0xF), self.s.m.i32(4), self.s.t.void);
        for (k, (reg, x)) in values.into_iter().enumerate() {
            let base = self.s.m.i32(VALUE_PROBE_AT + VALUE_PROBE_RECORD * (k as u32 + 1));
            let to = self.s.m.bin(self.cur, Bin::Add, first, base);
            let (reg, k) = (self.s.m.i32(reg), self.s.m.i32(k as u32));
            let args = [records, to, iu, place, reg, x, k, all, align];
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
