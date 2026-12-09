//! Halves written to LDS: each is merged into its dword by compare-exchange
//! (`merge_field`), so lanes writing the dword's other half keep theirs. A
//! run of half writes by the same lanes at one address that fills whole
//! dwords writes those dwords plainly: two halves of one lane are its whole
//! dword, as on the console once both writes are done.

use super::super::bitcode::{Bin, Term, V, pred};
use super::{Lower, Why};
use crate::gfx10::{Fields, Operand};
use crate::ir::Inst;

/// One half write of a run: its byte offset and its 16 bits (low bits).
struct Half {
    offset: u32,
    x: V,
}

impl Lower<'_> {
    /// The LDS dword holding byte `bytes` past address `a`.
    pub(super) fn lds_dword(&mut self, a: V, bytes: u32) -> V {
        let c = self.cur;
        let o = self.s.m.i32(bytes);
        let at = self.s.m.bin(c, Bin::Add, a, o);
        let two = self.s.m.i32(2);
        let index = self.s.m.bin(c, Bin::LShr, at, two);
        let lds = self.s.lds();
        self.s.m.element(c, lds, index)
    }

    /// The low `bits` of `x` written at byte `offset` past address `a`,
    /// merged into its dword ([`Self::merge_field`]).
    pub(super) fn lds_merge(&mut self, a: V, offset: u32, bits: u32, x: V) {
        let c = self.cur;
        let mask = self.s.m.i32((1 << bits) - 1);
        let x = self.s.m.bin(c, Bin::And, x, mask);
        let sh = self.lds_shift(a, offset);
        let set = self.s.m.bin(c, Bin::Shl, x, sh);
        let part = self.s.m.bin(c, Bin::Shl, mask, sh);
        let ones = self.s.m.i32(u32::MAX);
        let keep = self.s.m.bin(c, Bin::Xor, part, ones);
        let p = self.lds_dword(a, offset);
        let first = self.s.m.load(self.cur, p);
        self.merge_field(first, keep, set, |l, block, expected, new| {
            l.s.m.cmpxchg(block, p, expected, new)
        });
    }

    /// The data of a half write (`_d16_hi`: the high half of the register).
    fn half_data(&mut self, inst: &Inst, data: &Operand, hi: bool) -> Result<V, Why> {
        let x = self.vgprs(inst, data, 1)?[0];
        Ok(if hi {
            let k16 = self.s.m.i32(16);
            self.s.m.bin(self.cur, Bin::LShr, x, k16)
        } else {
            x
        })
    }

    /// From the half write at (`b`, `i`) at address `a` under `guard`: the
    /// writes after it in the block that are half writes of the same lanes
    /// at the same address, written as one. Where the address is
    /// dword-aligned, each two that fill a dword are one plain store of it;
    /// elsewhere each is merged as alone. False (nothing written) where no
    /// two fill a dword, an offset repeats or is odd, or a probe watches
    /// the program's places.
    pub(super) fn lds_halves(&mut self, b: usize, i: usize, a: V, guard: Option<V>) -> Result<bool, Why> {
        if self.x.store_probe.is_some() || self.x.value_probe.is_some() {
            return Ok(false);
        }
        let insts = &self.x.p.blocks[b].insts;
        let lanes = self.x.st.guards[b][i];
        let mut run = Vec::new();
        for (j, inst) in insts.iter().enumerate().skip(i) {
            let hi = match inst.name() {
                "ds_write_b16" => false,
                "ds_write_b16_d16_hi" => true,
                _ => break,
            };
            let Fields::Ds {
                addr: Some(addr),
                data,
                offset0,
                offset1,
                gds: false,
                ..
            } = &inst.fields
            else {
                break;
            };
            if self.x.st.guards[b][j] != lanes || self.vgprs(inst, addr, 1).ok() != Some(vec![a]) {
                break;
            }
            let Some(d) = data.first() else { break };
            run.push((inst, u32::from(*offset0) | u32::from(*offset1) << 8, d, hi));
        }
        let mut offsets: Vec<u32> = run.iter().map(|r| r.1).collect();
        offsets.sort_unstable();
        let distinct = offsets.windows(2).all(|w| w[0] != w[1]);
        let whole = |o: u32| o.is_multiple_of(4) && offsets.binary_search(&(o + 2)).is_ok();
        if !distinct || offsets.iter().any(|o| !o.is_multiple_of(2)) || !offsets.iter().any(|&o| whole(o)) {
            return Ok(false);
        }
        let mut halves = Vec::new();
        for &(inst, offset, d, hi) in &run {
            halves.push(Half {
                offset,
                x: self.half_data(inst, d, hi)?,
            });
        }
        let at = self.begin_guarded(guard);
        let c = self.cur;
        let (three, zero) = (self.s.m.i32(3), self.s.m.i32(0));
        let low = self.s.m.bin(c, Bin::And, a, three);
        let aligned = self.s.m.cmp(c, pred::EQ, low, zero);
        let (plain, alone, join) = (self.s.m.new_block(), self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(aligned, plain, alone));
        self.cur = plain;
        for h in &halves {
            if whole(h.offset) {
                let hi = &halves.iter().find(|g| g.offset == h.offset + 2).expect("whole").x;
                let (mask, k16) = (self.s.m.i32(0xFFFF), self.s.m.i32(16));
                let c = self.cur;
                let lo = self.s.m.bin(c, Bin::And, h.x, mask);
                let up = self.s.m.bin(c, Bin::Shl, *hi, k16);
                let x = self.s.m.bin(c, Bin::Or, lo, up);
                let p = self.lds_dword(a, h.offset);
                self.s.m.store(self.cur, p, x);
            } else if !(h.offset % 4 == 2 && whole(h.offset - 2)) {
                self.lds_merge(a, h.offset, 16, h.x);
            }
        }
        self.s.m.terminate(self.cur, Term::Br(join));
        self.cur = alone;
        for h in &halves {
            self.lds_merge(a, h.offset, 16, h.x);
        }
        self.s.m.terminate(self.cur, Term::Br(join));
        self.cur = join;
        self.end_guarded(at, &[]);
        self.lds_taken = Some((b, i, i + run.len() - 1));
        Ok(true)
    }
}
