//! f16 results: narrowing an f32 to a half as the console rounds, and the
//! half's exact f32, kept per VGPR half so the next 16-bit read takes it in
//! place of widening the bits again (`wide16`).

use super::super::bitcode::{Attr, Bin, Cast, V, pred};
use super::Lower;
use crate::gfx10::{Fields, Operand};
use crate::ir::{Inst, Reg};

impl Lower<'_> {
    /// `f` as an f16 in the low bits, rounded as the program's MODE says at
    /// this point: toward zero where it set that for 16-bit results (the
    /// title does around its 16-bit interpolation), else to nearest even
    /// ([`Self::f16_nearest_even`]); f32 denormals read as zero; on the
    /// bits, where the host's own conversion rounds as it likes (toward zero
    /// on the RX 6700 XT and WARP).
    // shortcut: rounding toward +-infinity, or a mode not known at this
    // point (paths that set it differently join), rounds to nearest even.
    pub(super) fn narrow16(&mut self, f: V) -> V {
        if self.mode16 != Some(3) {
            return self.f16_nearest_even(f);
        }
        let c = self.cur;
        let x = self.as_int(f);
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let (k13, k16, k31) = (k(self, 13), k(self, 16), k(self, 31));
        let t = self.s.m.bin(c, Bin::LShr, x, k16);
        let m = k(self, 0x8000);
        let sign = self.s.m.bin(c, Bin::And, t, m);
        let m = k(self, 0x7FFF_FFFF);
        let a = self.s.m.bin(c, Bin::And, x, m);
        // Normal halves: the exponent rebased, the mantissa rounded.
        let bias = k(self, 0x3800_0000);
        let rebased = self.s.m.bin(c, Bin::Sub, a, bias);
        let normal = self.s.m.bin(c, Bin::LShr, rebased, k13);
        let (inf, big) = (k(self, 0x7C00), k(self, 0x7BFF));
        let over = self.s.m.cmp(c, pred::IUGE, normal, inf);
        let normal = self.s.m.select(c, over, big, normal);
        let infinity = k(self, 0x7F80_0000);
        let is_inf = self.s.m.cmp(c, pred::EQ, a, infinity);
        let normal = self.s.m.select(c, is_inf, inf, normal);
        // Denormal halves: the mantissa shifted into units of 2^-24.
        let k23 = k(self, 23);
        let e = self.s.m.bin(c, Bin::LShr, a, k23);
        let k126 = k(self, 126);
        let s = self.s.m.bin(c, Bin::Sub, k126, e);
        let far = self.s.m.cmp(c, pred::IUGT, s, k31);
        let s = self.s.m.select(c, far, k31, s);
        let (frac, hidden, zero) = (k(self, 0x7F_FFFF), k(self, 0x80_0000), k(self, 0));
        let mant = self.s.m.bin(c, Bin::And, a, frac);
        let mant = self.s.m.bin(c, Bin::Or, mant, hidden);
        let f32_denormal = self.s.m.cmp(c, pred::EQ, e, zero);
        let mant = self.s.m.select(c, f32_denormal, zero, mant);
        let den = self.s.m.bin(c, Bin::LShr, mant, s);
        let min_normal = k(self, 0x3880_0000);
        let small = self.s.m.cmp(c, pred::IULT, a, min_normal);
        let r = self.s.m.select(c, small, den, normal);
        let is_nan = self.s.m.cmp(c, pred::IUGT, a, infinity);
        // A NaN keeps the top of its payload, quieted (as the RX 6700 XT,
        // RDNA2 like the console, converts).
        let payload = self.s.m.bin(c, Bin::LShr, a, k13);
        let (low10, quiet) = (k(self, 0x3FF), k(self, 0x7E00));
        let payload = self.s.m.bin(c, Bin::And, payload, low10);
        let nan = self.s.m.bin(c, Bin::Or, payload, quiet);
        let r = self.s.m.select(c, is_nan, nan, r);
        self.s.m.bin(c, Bin::Or, r, sign)
    }

    /// `f` as an f16 in the low bits, rounded to nearest even, as the
    /// console. `|f|` is rounded in f32 to the step of halves at its size
    /// (`(|f| + c) - c`, `c` 2^13 times its power of two, at least 2^-14's:
    /// the denormal halves' step), which an f32 add rounds to nearest even;
    /// the host's conversion of that value, a half exactly, is exact however
    /// the host rounds. Past the largest half's midpoint to infinity (65520)
    /// the result is infinity; a NaN keeps the top of its payload, quieted
    /// (as the RX 6700 XT, RDNA2 like the console, converts); f32 denormals
    /// give zero.
    pub(super) fn f16_nearest_even(&mut self, f: V) -> V {
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let k = |l: &mut Self, v: u32| l.s.m.i32(v);
        let x = self.as_int(f);
        let (abs_mask, exponent) = (k(self, 0x7FFF_FFFF), k(self, 0x7F80_0000));
        let abs_bits = self.s.m.bin(c, Bin::And, x, abs_mask);
        let a = self.s.m.cast(c, Cast::Bitcast, abs_bits, f32t);
        // c = 2^13 * max(2^e, 2^-14): the exponent field plus 13.
        let e = self.s.m.bin(c, Bin::And, x, exponent);
        let least = k(self, 0x3880_0000);
        let small = self.s.m.cmp(c, pred::IULT, e, least);
        let e = self.s.m.select(c, small, least, e);
        let k13 = k(self, 13 << 23);
        let magic = self.s.m.bin(c, Bin::Add, e, k13);
        let magic = self.s.m.cast(c, Cast::Bitcast, magic, f32t);
        let up = self.s.m.bin(c, Bin::Add, a, magic);
        let rounded = self.s.m.bin(c, Bin::Sub, up, magic);
        let h = self
            .s
            .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[rounded]);
        let low15 = k(self, 0x7FFF);
        let r = self.s.m.bin(c, Bin::And, h, low15);
        // From the midpoint between the largest half and 65536 on: infinity.
        let (midpoint, inf) = (self.s.m.f32(65520f32.to_bits()), k(self, 0x7C00));
        let over = self.s.m.cmp(c, pred::OGE, a, midpoint);
        let r = self.s.m.select(c, over, inf, r);
        // A NaN keeps the top of its payload, quieted.
        let is_nan = self.s.m.cmp(c, pred::IUGT, abs_bits, exponent);
        let k13 = k(self, 13);
        let payload = self.s.m.bin(c, Bin::LShr, abs_bits, k13);
        let (low10, quiet) = (k(self, 0x3FF), k(self, 0x7E00));
        let payload = self.s.m.bin(c, Bin::And, payload, low10);
        let nan = self.s.m.bin(c, Bin::Or, payload, quiet);
        let r = self.s.m.select(c, is_nan, nan, r);
        let (k16, sign_bit) = (k(self, 16), k(self, 0x8000));
        let sign = self.s.m.bin(c, Bin::LShr, x, k16);
        let sign = self.s.m.bin(c, Bin::And, sign, sign_bit);
        let h = self.s.m.bin(c, Bin::Or, r, sign);
        // The half's exact f32, as the console widens it: the rounded
        // magnitude with the sign, infinity past the midpoint, a NaN's kept
        // payload quieted. Dead (and dropped) where no read takes it.
        let sign32 = k(self, 0x8000_0000);
        let sign32 = self.s.m.bin(c, Bin::And, x, sign32);
        let w = self.as_int(rounded);
        let w = self.s.m.bin(c, Bin::Or, w, sign32);
        let inf32 = self.s.m.bin(c, Bin::Or, sign32, exponent);
        let w = self.s.m.select(c, over, inf32, w);
        let top = k(self, 0xFFFF_E000);
        let top = self.s.m.bin(c, Bin::And, x, top);
        let quiet32 = k(self, 0x0040_0000);
        let nan32 = self.s.m.bin(c, Bin::Or, top, quiet32);
        let w = self.s.m.select(c, is_nan, nan32, w);
        let wide = self.as_float(w);
        self.last_narrow = Some((h, wide));
        h
    }

    /// `f` as an f16 in the low bits, rounded toward zero: the nearest-even
    /// conversion, one step back toward zero where it rounded away (which
    /// also turns an overflow to infinity into the largest finite half).
    pub(super) fn f16_toward_zero(&mut self, f: V) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        let h = self
            .s
            .op(c, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f]);
        let back = self
            .s
            .op(c, "legacyF16ToF32", Attr::ReadNone, self.s.t.f32, 131, &[h]);
        let (fa, ba) = (self.unary(6, f), self.unary(6, back));
        // Ordered: never for NaN.
        let away = self.s.m.cmp(c, pred::OGT, ba, fa);
        let one = self.s.m.i32(1);
        let stepped = self.s.m.bin(c, Bin::Sub, h, one);
        self.s.m.select(c, away, stepped, h)
    }

    /// The exact f32 of `h` if it is the last nearest-even narrowing.
    pub(super) fn wide_of_narrow(&self, h: V) -> Option<V> {
        self.last_narrow.filter(|&(n, _)| n == h).map(|(_, w)| w)
    }

    /// The exact f32 of half `high` of the value VGPR `reg` holds at `inst`.
    pub(super) fn wide_of(&self, inst: &Inst, reg: u8, high: bool) -> Option<V> {
        inst.read(Reg::V(reg)).and_then(|o| self.wide16.get(&(o, high)).copied())
    }

    /// Notes `wide` as the exact f32 of half `high` of what `inst` wrote to
    /// VGPR `reg`; under `guard` the other lanes keep the old half, whose
    /// f32 must then be known too.
    pub(super) fn note_wide(&mut self, inst: &Inst, reg: u8, high: bool, wide: Option<V>, guard: Option<V>) {
        let Some(new) = inst.write(Reg::V(reg)) else {
            return;
        };
        let wide = match (wide, guard) {
            (Some(w), None) => w,
            (Some(w), Some(g)) => match self.wide_of(inst, reg, high) {
                Some(old) => self.s.m.select(self.cur, g, w, old),
                None => return,
            },
            (None, _) => return,
        };
        self.wide16.insert((new, high), wide);
    }

    /// Carries the halves' exact f32s through a move, a pack of halves or a
    /// permute that moves whole halves (`v_mov_b32`, `v_pack_b32_f16`,
    /// `v_perm_b32` with a constant selector), after it was lowered.
    pub(super) fn carry_wide(&mut self, inst: &Inst, guard: Option<V>) {
        let Fields::Valu(v) = &inst.fields else {
            return;
        };
        if v.sdwa.is_some() || v.dpp.is_some() || v.clamp || v.omod != 0 {
            return;
        }
        let Some(Operand::Vector { reg: dst, .. }) = v.dst else {
            return;
        };
        let vgpr = |k: usize| match v.src.get(k) {
            Some(&Operand::Vector { reg, .. }) => Some(reg),
            _ => None,
        };
        // Per result half: the source VGPR and its half.
        let from: [Option<(u8, bool)>; 2] = match inst.name() {
            "v_mov_b32" if v.abs == 0 && v.neg == 0 => {
                let r = vgpr(0);
                [r.map(|r| (r, false)), r.map(|r| (r, true))]
            }
            "v_pack_b32_f16" => std::array::from_fn(|k| {
                (v.abs >> k & 1 == 0 && v.neg >> k & 1 == 0)
                    .then(|| vgpr(k).map(|r| (r, v.opsel >> k & 1 != 0)))
                    .flatten()
            }),
            "v_perm_b32" => {
                let sel = match v.src.get(2) {
                    Some(&Operand::Literal(x)) => x,
                    _ => return,
                };
                std::array::from_fn(|i| {
                    let lo = sel >> (16 * i) & 0xFF;
                    let hi = sel >> (16 * i + 8) & 0xFF;
                    // Bytes 0-3 are src1's, 4-7 src0's.
                    (lo < 8 && lo % 2 == 0 && hi == lo + 1)
                        .then(|| vgpr(if lo >= 4 { 0 } else { 1 }).map(|r| (r, lo % 4 == 2)))
                        .flatten()
                })
            }
            _ => return,
        };
        for (high, src) in [false, true].into_iter().zip(from) {
            let wide = src.and_then(|(r, h)| self.wide_of(inst, r, h));
            self.note_wide(inst, dst, high, wide, guard);
        }
    }

    /// Source `k` of a 16-bit operation as its exact f32, where the half
    /// [`Self::half_src`] reads has one noted (`wide16`).
    pub(super) fn half_wide(&self, inst: &Inst, k: usize) -> Option<V> {
        let Fields::Valu(v) = &inst.fields else {
            return None;
        };
        if self.src0.is_some() && k == 0 {
            return None;
        }
        let Some(&Operand::Vector { reg, .. }) = v.src.get(k) else {
            return None;
        };
        let mut high = v.opsel >> k & 1 != 0;
        if let Some(sd) = v.sdwa {
            match sd.src_sel.get(k).copied().unwrap_or(6) {
                4 | 6 => {}
                5 => high = true,
                _ => return None,
            }
        }
        self.wide_of(inst, reg, high)
    }
}
