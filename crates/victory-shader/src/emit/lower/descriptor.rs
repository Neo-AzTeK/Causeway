//! A descriptor load the code reads as numbers: its size dwords rebuilt
//! from the host view, or a buffer view's address.

use std::collections::HashMap;

use super::super::bitcode::{Attr, Bin, V};
use super::{Lower, Val, Why};
use crate::gfx10::{Fields, Operand};
use crate::ir::{Inst, Reg, Value};
use crate::native::{ResourceType, RootType};
use crate::resource::{Address, Role, Site, Source};

impl Lower<'_> {
    /// The first resource descriptor, in the program's order, built from
    /// the load at `site`, and the load's dword it starts at. Indexed once
    /// per lowering: a scan per descriptor load, for each of the loads at
    /// the same address, took seconds on programs of a thousand loads.
    fn resource_use(&self, site: Site) -> Option<(Site, u8)> {
        let uses = self.resource_uses.get_or_init(|| {
            let mut uses = HashMap::new();
            for d in self.x.res.descriptors.iter().filter(|d| d.role == Role::Resource) {
                for l in d.source.leaves() {
                    if let Source::Loaded { load, first } = *l {
                        uses.entry(load).or_insert((d.site, first));
                    }
                }
            }
            uses
        });
        uses.get(&site).copied()
    }

    /// A descriptor load (`s_load_dword*` from a table or heap) whose dwords
    /// the code also reads as numbers: the console compiler computes sizes
    /// from descriptor bits (an image's width, height, depth, levels; a
    /// buffer's record count) instead of querying them. Those fields are
    /// rebuilt from the host view's dimensions in the GFX10 layout (image
    /// dword 1 bits 30-31 and dword 2 bits 0-13 width - 1, dword 2 bits
    /// 14-29 height - 1, dword 3 identity swizzle, last level at 16, type at
    /// 28, dword 4 depth or layers - 1; buffer dword 2 the record count).
    // shortcut: the base level reads 0 (the host view starts at its own
    // level 0, so sizes the code shifts by it come out right) and the other
    // dwords (addresses, formats, tiling) have no host value: reading them
    // stops the program.
    pub(super) fn descriptor_data(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
        const OTHER: Why = "a descriptor's address or format read as data";
        let Fields::Smem {
            data: Some(Operand::Scalar { code, .. }),
            ..
        } = inst.fields
        else {
            return Err("a scalar memory read as data");
        };
        let count = match inst.name().strip_prefix("s_load_dword") {
            Some("") => 1u32,
            Some("x2") => 2,
            Some("x4") => 4,
            Some("x8") => 8,
            Some("x16") => 16,
            _ => return Err("a scalar memory read as data"),
        };
        // How the program uses the descriptor tells the view's kind; a load
        // read only as data takes it from a load of the same descriptor that
        // the program uses (the compiler loads a descriptor again rather than
        // keep it, and queries sizes in loops of their own), or, for a size
        // query of an entry no instruction uses, from an image use of
        // another entry of the same table (it queries one entry's sizes and
        // samples another).
        let use_of = |site: Site| self.resource_use(site);
        // The VGPR a waterfall loop reads the first lane of.
        let lane_source = |v: Value| {
            let i = self.def_inst(v)?;
            match i.fields {
                Fields::Valu(ref f) if i.name() == "v_readfirstlane_b32" => match f.src[..] {
                    [Operand::Vector { reg, .. }] => i.read(Reg::V(reg)),
                    _ => None,
                },
                _ => None,
            }
        };
        let same = |a: &Address, b: &Address| {
            a.param == b.param
                && a.offset == b.offset
                && (a.dynamic == b.dynamic
                    || a.dynamic.and_then(lane_source).is_some()
                        && a.dynamic.and_then(lane_source) == b.dynamic.and_then(lane_source))
        };
        let address = self.scalar.get(&site);
        let use_at = use_of(site).or_else(|| {
            self.x
                .res
                .scalar
                .iter()
                .filter(|&(s, a)| *s != site && address.is_some_and(|b| same(a, b)))
                .find_map(|&(s, _)| use_of(s))
        });
        let mut from_table = false;
        let use_at = match use_at {
            Some(u) => Some(u),
            None => {
                // A size query of a descriptor no instruction uses as a
                // resource: the view's kind is the table's, named by an
                // image use of another of its entries (the compiler
                // queries one entry's sizes and samples another).
                from_table = true;
                (|| {
                    let a = address?;
                    if !matches!(
                        self.x.native.layout.get(a.param).map(|p| p.root),
                        Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap)
                    ) || a.offset % 32 != 0
                    {
                        return None;
                    }
                    self.x
                        .res
                        .scalar
                        .iter()
                        .filter(|&(_, b)| b.param == a.param)
                        .find_map(|&(s, _)| {
                            use_of(s)
                                .filter(|&(at, _)| {
                                    matches!(
                                        self.x.p.blocks[at.0].insts[at.1].fields,
                                        Fields::Image { .. }
                                    )
                                })
                                .map(|(at, _)| (at, 0))
                        })
                })()
            }
        };
        let Some((at, first)) = use_at else {
            return self.view_addresses(inst, site, code, count);
        };
        let src = Source::Loaded { load: site, first };
        let used = self.used_kind(&src);
        let ui: &Inst = &self.x.p.blocks[at.0].insts[at.1];
        let un = ui.name();
        let uav = un.contains("store")
            || un.contains("atomic")
            || used.is_some_and(|u| u.kind == ResourceType::Uav);
        let u = if uav { 0x1000 } else { 0 };
        // Bytes per record of a buffer sized in bytes.
        let mut records = 1;
        // What stopped a word being built, if any: the words it leaves
        // read that reason (as before), but the entry's address the first
        // dwords hold can still be built where a read needs it.
        let mut failed: Option<Why> = None;
        let (props, image) = match &ui.fields {
            Fields::Image { dim, .. } => {
                let kind = match dim {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    4 => 6,
                    5 => 7,
                    _ => {
                        failed = Some("an image dimension (cube or MSAA)");
                        0
                    }
                };
                ((kind | u, 0x409), Some(kind))
            }
            Fields::Buffer { idxen, format, .. } => {
                let stride = used.map_or(0, |u| u.stride);
                let props = if un.starts_with("buffer_load_format")
                    || un.starts_with("buffer_store_format")
                {
                    (10 | u, 0x409)
                } else {
                    // The host view is raw: its size is in bytes, which a
                    // byte-address buffer (stride 1) counts as its records.
                    if *idxen && format.is_none() && stride >= 4 && stride.is_multiple_of(4) {
                        records = stride;
                    } else if stride > 1 {
                        failed = Some("a structured buffer of unknown stride");
                    }
                    (11 | u, 0)
                };
                if failed.is_none() && used.is_some_and(|u| u.kind == ResourceType::Cbv) {
                    failed = Some("a constant buffer's descriptor read as data");
                }
                (props, None)
            }
            // A buffer the code reads with scalar loads (`buf[buf.Length - 1]`
            // at a uniform index): raw, whose record count is its size in
            // bytes over the stride the used-resource entry names.
            Fields::Smem { .. } => match used {
                None => {
                    failed = Some("a scalar-loaded buffer of unknown kind read as data");
                    ((11 | u, 0), None)
                }
                Some(used) => {
                    if used.kind == ResourceType::Cbv {
                        failed = Some("a constant buffer's descriptor read as data");
                    }
                    // Raw and structured sizes differ: a use that is neither a
                    // scalar load nor a raw buffer access (a typed one) of the
                    // same descriptor leaves the kind unknown.
                    let other = self.x.res.descriptors.iter().any(|d| {
                        let ui = &self.x.p.blocks[d.site.0].insts[d.site.1];
                        !(matches!(ui.fields, Fields::Smem { .. })
                            || matches!(ui.fields, Fields::Buffer { format: None, .. })
                                && !ui.name().contains("_format_"))
                            && d.source.leaves().into_iter().any(|l| {
                                matches!(*l, Source::Loaded { load, .. }
                                    if load == site
                                        || self.scalar.get(&load).is_some_and(|a| {
                                            address.is_some_and(|b| same(a, b))
                                        }))
                            })
                    });
                    if other {
                        failed = Some("a scalar memory read as data");
                    }
                    // The host view is raw: its size is in bytes.
                    let props = match used.stride {
                        0 | 1 => (11 | u, 0),
                        s if s.is_multiple_of(4) => {
                            records = s;
                            (11 | u, 0)
                        }
                        _ => {
                            failed = Some("a scalar-loaded buffer of odd stride read as data");
                            (11 | u, 0)
                        }
                    };
                    (props, None)
                }
            },
            _ => {
                failed = Some("a scalar memory read as data");
                ((11 | u, 0), None)
            }
        };
        // A descriptor's first dwords are its entry's address in title
        // memory, which the host's view addresses name: not built here
        // (only a read or a join edge builds one, and many are never
        // read), but named, so they can be. Dword 0 for a buffer or an
        // image; dword 1 for a buffer only (an image's holds its width's
        // bits, built above).
        let image_use = matches!(ui.fields, Fields::Image { .. });
        let addr = address.map(|a| (a.param, a.offset));
        let addressable = first == 0
            && addr.is_some_and(|(param, offset)| {
                offset % 32 == 0
                    && matches!(
                        self.x.native.layout.get(param).map(|p| p.root),
                        Some(RootType::Table | RootType::ResourceHeap)
                    )
            });
        let mut words: Vec<(u32, V)> = Vec::new();
        if failed.is_none() {
            let h = self.handle(site, &src, false, props)?;
            let c = self.cur;
            let i32t = self.s.t.i32;
            let dims = self.s.m.named_struct("dx.types.Dimensions", vec![i32t; 4]);
            let mip = if image.is_some() && !uav {
                self.s.m.i32(0)
            } else {
                self.s.m.undef(i32t)
            };
            let d = self
                .s
                .op(c, "getDimensions", Attr::ReadOnly, dims, 72, &[h, mip]);
            let field = |l: &mut Self, k: u32| l.s.m.extract(c, d, k);
            words = match image {
                Some(kind) => {
                    let one = self.s.m.i32(1);
                    let w = field(self, 0);
                    let (height, depth) = match kind {
                        1 => (one, one),
                        2 => (field(self, 1), one),
                        6 => (one, field(self, 1)),
                        _ => (field(self, 1), field(self, 2)),
                    };
                    let levels = if uav { one } else { field(self, 3) };
                    let less = |l: &mut Self, x: V| l.s.m.bin(c, Bin::Sub, x, one);
                    let (w, height, depth, levels) = (
                        less(self, w),
                        less(self, height),
                        less(self, depth),
                        less(self, levels),
                    );
                    let k = |l: &mut Self, v: u32| l.s.m.i32(v);
                    let (k30, k2, k14, k16, mask) = (
                        k(self, 30),
                        k(self, 2),
                        k(self, 14),
                        k(self, 16),
                        k(self, 0x3FFF),
                    );
                    let d1 = self.s.m.bin(c, Bin::Shl, w, k30);
                    let hi = self.s.m.bin(c, Bin::LShr, w, k2);
                    let hi = self.s.m.bin(c, Bin::And, hi, mask);
                    let ht = self.s.m.bin(c, Bin::Shl, height, k14);
                    let d2 = self.s.m.bin(c, Bin::Or, hi, ht);
                    let ty = [0, 8, 9, 0, 10, 0, 12, 13][kind as usize];
                    let base = k(self, 0xFAC | ty << 28);
                    let last = self.s.m.bin(c, Bin::Shl, levels, k16);
                    let d3 = self.s.m.bin(c, Bin::Or, base, last);
                    vec![(1, d1), (2, d2), (3, d3), (4, depth)]
                }
                None => {
                    let mut n = field(self, 0);
                    if records > 1 {
                        let size = self.s.m.i32(records);
                        n = self.s.m.bin(c, Bin::UDiv, n, size);
                    }
                    vec![(2, n)]
                }
            };
            // The kind came from the table, not a use of this load: the words
            // before the sizes are the entry's address in title memory, as the
            // host's view addresses name it (another program reads the same
            // load as a pointer), dword 1 keeping the width's bits at 30-31,
            // as the console descriptor holds them.
            if from_table
                && let Some((lo, hi)) = (|| {
                    let index = self.heap_index(site, first, false).ok()?;
                    Some((self.address_at(index, 0), self.address_at(index, 1)))
                })()
            {
                words.push((0, lo));
                if let Some(w) = words.iter_mut().find(|w| w.0 == 1) {
                    w.1 = self.s.m.bin(self.cur, Bin::Or, w.1, hi);
                }
            }
        }
        for k in 0..count {
            let rel = k.wrapping_sub(u32::from(first));
            match words.iter().find(|w| w.0 == rel) {
                Some(&(_, x)) => self.write(inst, Reg::S(code + k as u8), x, None),
                None => {
                    if let Some(v) = inst.write(Reg::S(code + k as u8)) {
                        if addressable && rel < 2 && (!image_use || rel == 0) {
                            self.materializable.insert(v, (site, rel as u8, rel as u8));
                        }
                        self.vals.insert(v, Val::Missing(failed.unwrap_or(OTHER)));
                    }
                }
            }
        }
        Ok(())
    }

    /// A descriptor entry's address in title memory, dword `word` of it (0
    /// low, 1 high bits 0-15), from the host's view addresses (`t1` in
    /// [`super::super::shader::MEMORY_SPACE`], two dwords per heap index):
    /// the value a program reads where the console descriptor holds the
    /// buffer's base address. The dword `first` of the load `load` names
    /// the entry, as [`Lower::heap_index`] takes it.
    pub(super) fn address_dword(
        &mut self,
        load: Site,
        first: u8,
        word: u8,
    ) -> Result<V, Why> {
        let index = self.heap_index(load, first, false)?;
        Ok(self.address_at(index, u32::from(word)))
    }

    /// Dword `word` of the view-address entry `index` holds.
    fn address_at(&mut self, index: V, word: u32) -> V {
        let c = self.cur;
        let three = self.s.m.i32(3);
        let at = self.s.m.bin(c, Bin::Shl, index, three);
        let w = self.s.m.i32(4 * word);
        let at = self.s.m.bin(c, Bin::Add, at, w);
        let views = self.s.view_addresses_handle();
        self.raw_dword(views, at)
    }

    /// A descriptor load from a table or heap whose dwords the program only
    /// reads as numbers: the base address of a buffer view (dwords 0 and 1,
    /// as a pointer to title memory: the BVH's address in its SRV). They
    /// come from the host's view addresses, `t1` in
    /// [`super::super::shader::MEMORY_SPACE`]: two dwords per heap index.
    // shortcut: dword 1 holds the address bits only (stride and swizzle read
    // 0); the other dwords stop the program when read; the table offset's
    // computed part is taken as whole descriptors (32-byte multiples).
    fn view_addresses(&mut self, inst: &Inst, site: Site, code: u8, count: u32) -> Result<(), Why> {
        const OTHER: Why = "a descriptor read only as data";
        let a = *self.scalar.get(&site).ok_or("a descriptor read only as data")?;
        if !matches!(
            self.x.native.layout.get(a.param).map(|p| p.root),
            Some(RootType::Table | RootType::ResourceHeap)
        ) {
            return Err("a descriptor read only as data");
        }
        let views = self.s.view_addresses_handle();
        for k in 0..count {
            let word = (a.offset / 4 + k) % 8;
            let val = if word < 2 {
                let index = self.heap_index(site, k as u8, false)?;
                let c = self.cur;
                let three = self.s.m.i32(3);
                let at = self.s.m.bin(c, Bin::Shl, index, three);
                let w = self.s.m.i32(4 * word);
                let at = self.s.m.bin(c, Bin::Add, at, w);
                Val::I32(self.raw_dword(views, at))
            } else {
                Val::Missing(OTHER)
            };
            if let Some(v) = inst.write(Reg::S(code + k as u8)) {
                self.vals.insert(v, val);
            }
        }
        Ok(())
    }

}
