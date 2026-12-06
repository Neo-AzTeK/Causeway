//! Which commands of a frame write or read a resource: `--writers` and
//! `--readers`. The static part reads the recorded calls alone (no device, as
//! `--flow` does): copies, clears, resolves and the CPU's deltas are exact;
//! of a draw or dispatch it knows what its root arguments, tables and targets
//! name, not what the shader did with them, so a range there is the view's.
//! The measured part ([`Player::measure`]) runs the frame with a copy of the
//! range after each command that may write it and says what really changed.

use super::look::texel_bytes;
use super::*;

/// Words of a view's description.
fn word(s: &Slot, i: usize) -> u32 {
    u32::from_le_bytes([s.desc[i * 4], s.desc[i * 4 + 1], s.desc[i * 4 + 2], s.desc[i * 4 + 3]])
}

fn word64(s: &Slot, i: usize) -> u64 {
    u64::from(word(s, i)) | u64::from(word(s, i + 1)) << 32
}

/// The most of a count: to the end.
const REST: u32 = u32::MAX;

/// The part of a texture an access is of: mip levels and array slices, each
/// as the first and how many ([`REST`]: to the end).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Parts {
    pub mips: (u32, u32),
    pub slices: (u32, u32),
}

impl Parts {
    pub const ALL: Parts = Parts {
        mips: (0, REST),
        slices: (0, REST),
    };

    /// Of the subresource `sub` of a texture of `mips` levels.
    fn sub(sub: u32, mips: u32) -> Parts {
        if sub == ALL {
            return Parts::ALL;
        }
        let mips = mips.max(1);
        Parts {
            mips: (sub % mips, 1),
            slices: (sub / mips, 1),
        }
    }

    fn within((first, count): (u32, u32), n: u32) -> bool {
        n >= first && (count == REST || n - first < count)
    }

    /// Whether subresource `sub` (of a texture of `mips` levels) is in it.
    pub fn holds(&self, sub: u32, mips: u32) -> bool {
        sub == ALL || {
            let mips = mips.max(1);
            Self::within(self.mips, sub % mips) && Self::within(self.slices, sub / mips)
        }
    }

    fn text(&self) -> String {
        let one = |what: &str, (first, count): (u32, u32)| match count {
            REST if first == 0 => String::new(),
            REST => format!(" {what} {first}.."),
            1 => format!(" {what} {first}"),
            n => format!(" {what} {first}..{}", first + n - 1),
        };
        let all = format!("{}{}", one("mip", self.mips), one("slice", self.slices));
        if all.is_empty() { " all subresources".into() } else { all }
    }
}

/// What a view of a texture is of.
fn view_parts(s: &Slot) -> Parts {
    if s.described == 0 {
        return Parts::ALL;
    }
    let one = |first: u32| (first, 1);
    let n = |first: u32, count: u32| (first, count);
    let (mips, slices) = match (s.kind, word(s, 1)) {
        // Shader resource views: the union starts at word 4.
        (slot::SRV, 2) | (slot::SRV, 4) | (slot::SRV, 8) | (slot::SRV, 9) => {
            (n(word(s, 4), word(s, 5)), (0, REST))
        }
        (slot::SRV, 3) | (slot::SRV, 5) => (n(word(s, 4), word(s, 5)), n(word(s, 6), word(s, 7))),
        (slot::SRV, 7) => ((0, REST), n(word(s, 4), word(s, 5))),
        (slot::SRV, 10) => (n(word(s, 4), word(s, 5)), n(word(s, 6), word(s, 7).saturating_mul(6))),
        // Unordered access and render target views: the union starts at word 2.
        (slot::UAV | slot::RTV, 2 | 4 | 8) => (one(word(s, 2)), (0, REST)),
        (slot::UAV | slot::RTV, 3 | 5) => (one(word(s, 2)), n(word(s, 3), word(s, 4))),
        (slot::RTV, 7) => ((0, REST), n(word(s, 2), word(s, 3))),
        // Depth views: after the flags, at word 3.
        (slot::DSV, 1 | 3) => (one(word(s, 3)), (0, REST)),
        (slot::DSV, 2 | 4) => (one(word(s, 3)), n(word(s, 4), word(s, 5))),
        (slot::DSV, 6) => ((0, REST), n(word(s, 3), word(s, 4))),
        _ => return Parts::ALL,
    };
    Parts { mips, slices }
}

/// A buffer view's bytes, and whether the view says them (else: the whole
/// buffer).
fn buffer_range(s: &Slot, width: u64) -> ((u64, u64), bool) {
    let whole = ((0, width), false);
    match s.kind {
        slot::CBV => {
            let at = s.address();
            let size = u64::from(word(s, 2));
            if s.described == 0 {
                return ((at.min(width), width), false);
            }
            ((at.min(width), (at + size).min(width)), true)
        }
        slot::SRV | slot::UAV if s.described != 0 && word(s, 1) == 1 => {
            let (first, count, stride, flags) = if s.kind == slot::SRV {
                (word64(s, 4), u64::from(word(s, 6)), word(s, 7), word(s, 8))
            } else {
                (word64(s, 2), u64::from(word(s, 4)), word(s, 5), word(s, 8))
            };
            let size = match (stride, flags & 1, texel_bytes(word(s, 0) as i32)) {
                (0, 0, Some(b)) => b as u64,
                (0, 1, _) => 4,
                (0, _, None) => return whole,
                (stride, _, _) => u64::from(stride),
            };
            ((first * size, ((first + count) * size).min(width)), true)
        }
        _ => whole,
    }
}

/// How sure an access is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum How {
    /// The command's own bytes, or the CPU's.
    Exact,
    /// What the command's arguments or table name: the view's range, not what
    /// the shader touched.
    Bound,
    /// A view that a root constant may lead to (a shader picking from the
    /// heap by number): only if the shader does.
    Reach,
    /// A view the command's shaders took from the heap, measured
    /// (`--picked`): its range, as `Bound`.
    Picked,
}

/// Where an access comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum At {
    /// The CPU wrote it before this submission.
    Cpu(usize),
    /// A command: list (in the frame) and its number.
    Command(u32, usize),
}

impl At {
    pub(super) fn key(self, firsts: &[u32]) -> (u32, i64) {
        match self {
            At::Cpu(s) => (firsts.get(s).copied().unwrap_or(0), -1),
            At::Command(l, c) => (l, c as i64),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Access {
    pub at: At,
    pub submit: usize,
    pub res: u32,
    pub write: bool,
    /// The command, as it reads in a listing.
    pub what: String,
    pub pso: u32,
    /// How the resource got to it.
    pub via: String,
    pub how: How,
    /// Of a buffer: the bytes.
    pub range: Option<(u64, u64)>,
    /// Of a texture.
    pub parts: Parts,
    /// The heap and slot of the view that names it, when one does.
    pub slot: Option<(u32, u32)>,
}

/// The resource a question is of.
#[derive(Clone, Debug, Default)]
pub struct Target {
    /// A number, or text in the name.
    pub what: String,
    /// A subresource of a texture.
    pub sub: Option<u32>,
    /// Bytes of a buffer, from..to.
    pub range: Option<(u64, u64)>,
}

impl Target {
    /// `<resource>[.<subresource>][:<from>..<to>]`; numbers decimal or `0x`.
    pub fn parse(text: &str) -> Option<Target> {
        let number = |t: &str| {
            let t = t.trim();
            match t.strip_prefix("0x") {
                Some(h) => u64::from_str_radix(h, 16).ok(),
                None => t.parse().ok(),
            }
        };
        let (what, range) = match text.rsplit_once(':') {
            // (A name may hold a colon: the range is what has `..`.)
            Some((w, r)) if r.contains("..") => {
                let (a, b) = r.split_once("..")?;
                (w, Some((number(a)?, number(b)?)))
            }
            _ => (text, None),
        };
        let (what, sub) = match what.rsplit_once('.') {
            Some((w, s)) if w.parse::<u32>().is_ok() => (w, Some(s.trim().parse().ok()?)),
            _ => (what, None),
        };
        (!what.is_empty()).then(|| Target {
            what: what.trim().to_owned(),
            sub,
            range,
        })
    }
}

/// What to ask.
#[derive(Clone, Debug)]
pub struct Query {
    pub targets: Vec<Target>,
    /// Writers (else readers).
    pub writes: bool,
    /// Only the last one before this command (`<list>:<command>`) is named.
    pub before: Option<(u32, usize)>,
    /// Slots after a constant that is a place in the heap that are taken as
    /// reachable.
    pub span: u32,
    /// Leave out views only a root constant may lead to.
    pub bound_only: bool,
    /// Only these lists.
    pub lists: Option<(u32, u32)>,
    /// Heap slots measured as taken (`--picked`): those commands' views
    /// are these, not what root constants may lead to.
    pub picked: Option<super::picked::Picked>,
}

impl Default for Query {
    fn default() -> Self {
        Query {
            targets: Vec::new(),
            writes: true,
            before: None,
            span: 16,
            bound_only: false,
            lists: None,
            picked: None,
        }
    }
}

/// A root signature's parameters, as far as tables go.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Table(Vec<RootRange>),
    /// Constants (a count) or a root view.
    Other,
}

/// A range of a descriptor table: type (0 shader resource, 1 unordered
/// access, 2 constant buffer, 3 sampler), count ([`REST`]: unbounded), and
/// where in the table ([`REST`]: after the one before).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootRange {
    pub kind: u32,
    pub count: u32,
    pub offset: u32,
}

/// The parameters of a serialized root signature (a container with an `RTS0`
/// part, or that part alone).
pub fn root_params(blob: &[u8]) -> Option<Vec<Param>> {
    let u32_at = |b: &[u8], at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let chunk = if blob.get(..4)? == b"DXBC" {
        let n = u32_at(blob, 0x1c)? as usize;
        let mut found = None;
        for i in 0..n {
            let at = u32_at(blob, 0x20 + 4 * i)? as usize;
            if blob.get(at..at + 4)? == b"RTS0" {
                let size = u32_at(blob, at + 4)? as usize;
                found = blob.get(at + 8..at + 8 + size);
            }
        }
        found?
    } else {
        blob
    };
    let version = u32_at(chunk, 0)?;
    let count = u32_at(chunk, 4)? as usize;
    let at = u32_at(chunk, 8)? as usize;
    let mut out = Vec::new();
    for i in 0..count {
        let p = at + 12 * i;
        let (kind, body) = (u32_at(chunk, p)?, u32_at(chunk, p + 8)? as usize);
        if kind != 0 {
            out.push(Param::Other);
            continue;
        }
        let (n, first) = (u32_at(chunk, body)? as usize, u32_at(chunk, body + 4)? as usize);
        let size = if version >= 2 { 24 } else { 20 };
        let mut ranges = Vec::new();
        for r in 0..n {
            let at = first + size * r;
            ranges.push(RootRange {
                kind: u32_at(chunk, at)?,
                count: u32_at(chunk, at + 4)?,
                offset: u32_at(chunk, at + size - 4)?,
            });
        }
        out.push(Param::Table(ranges));
    }
    Some(out)
}

/// How a pipeline writes what it draws to.
#[derive(Clone, Copy, Debug)]
struct Draws {
    targets: u32,
    /// Per target: whether any channel is written.
    color: [bool; 8],
    depth: bool,
    stencil: bool,
}

impl Default for Draws {
    fn default() -> Self {
        Draws {
            targets: 8,
            color: [true; 8],
            depth: true,
            stencil: true,
        }
    }
}

fn draws_of(p: &wire::Pipeline) -> Draws {
    let mut d = Draws::default();
    let int = |b: &[u8], at: usize| {
        b.get(at..at + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    for part in &p.parts {
        let wire::Part::Plain { kind, data } = part else {
            continue;
        };
        let b = &data.0;
        match kind {
            // The blend state: 8 targets of 40 bytes after two flags; the
            // write mask is the last byte of each.
            8 if b.len() >= 8 + 8 * 40 => {
                for (i, c) in d.color.iter_mut().enumerate() {
                    let at = if int(b, 4) != 0 { i } else { 0 };
                    *c = b[8 + at * 40 + 36] & 15 != 0;
                }
            }
            // The depth and stencil state (the first two forms share what is
            // used here).
            11 | 21 if b.len() >= 18 => {
                d.depth = int(b, 0) != 0 && int(b, 4) != 0;
                d.stencil = int(b, 12) != 0 && b[17] != 0;
            }
            15 if b.len() >= 36 => d.targets = int(b, 32).min(8),
            _ => {}
        }
    }
    d
}

fn has_code(p: &wire::Pipeline, kind: i32) -> bool {
    p.parts
        .iter()
        .any(|part| matches!(part, wire::Part::Code { kind: k, .. } if *k == kind))
}

/// The state of a list while its commands are read.
#[derive(Default)]
struct List {
    pso: u32,
    compute: bool,
    roots: [u32; 2],
    heaps: Vec<u32>,
    binds: BTreeMap<(bool, u32), Bind>,
    targets: (Vec<Slot>, Option<Slot>),
    index: Option<(Va, u32)>,
    vertex: BTreeMap<u32, (Va, u32)>,
}

enum Bind {
    View(u8, Va),
    Table(u32, u32),
    Constants(Vec<u32>),
}

/// Views that name the resources asked about, as the frame goes on.
type Names = BTreeMap<(u32, u32), Slot>;

struct Walk<'a> {
    frame: &'a Frame,
    wanted: &'a HashSet<u32>,
    span: u32,
    pipelines: HashMap<u32, &'a wire::Pipeline>,
    resources: HashMap<u32, &'a wire::Resource>,
    roots: HashMap<u32, Vec<Param>>,
    heap_sizes: HashMap<u32, (u32, i32)>,
    names: Names,
    out: Vec<Access>,
    seen: HashSet<(At, u32, bool, How, Option<(u64, u64)>, Parts, Option<(u32, u32)>)>,
    submit: usize,
    /// Only this command's accesses.
    only: Option<(u32, usize)>,
    /// The slot of the view being walked.
    at_slot: Option<(u32, u32)>,
    /// Heap slots measured as taken (`--picked`): these commands' views are
    /// those, not what root constants may lead to.
    picked: Option<&'a super::picked::Picked>,
}

/// Every access to the resources in `wanted` that the frame's commands and
/// CPU make, in order, and where each submission's first list lies.
pub fn analyse(frame: &Frame, wanted: &HashSet<u32>, span: u32) -> Result<(Vec<Access>, Vec<u32>)> {
    analyse_at(frame, wanted, span, None)
}

/// As [`analyse`]; with `only` (a list and command), the accesses of that
/// command alone (the views it names, as the frame has them at that time).
pub fn analyse_at(
    frame: &Frame,
    wanted: &HashSet<u32>,
    span: u32,
    only: Option<(u32, usize)>,
) -> Result<(Vec<Access>, Vec<u32>)> {
    analyse_with(frame, wanted, span, only, None)
}

/// As [`analyse_at`]; the commands in `picked` take the heap slots measured
/// for them instead of what root constants may lead to.
pub fn analyse_with(
    frame: &Frame,
    wanted: &HashSet<u32>,
    span: u32,
    only: Option<(u32, usize)>,
    picked: Option<&super::picked::Picked>,
) -> Result<(Vec<Access>, Vec<u32>)> {
    let mut w = Walk {
        frame,
        wanted,
        span,
        pipelines: frame.pipelines.iter().map(|p| (p.id, p)).collect(),
        resources: frame.resources.iter().map(|r| (r.id, r)).collect(),
        roots: frame
            .roots
            .iter()
            .filter_map(|(id, b)| Some((*id, root_params(&b.0)?)))
            .collect(),
        heap_sizes: frame
            .descriptor_heaps
            .iter()
            .map(|h| (h.id, (h.count, h.kind)))
            .collect(),
        names: Names::new(),
        out: Vec::new(),
        seen: HashSet::new(),
        submit: 0,
        only,
        at_slot: None,
        picked,
    };
    // The views of the heaps as the frame starts.
    for h in &frame.descriptor_heaps {
        for (first, n, s) in &h.runs {
            if wanted.contains(&s.res) || wanted.contains(&s.counter) {
                for i in 0..(*n).min(1 << 16) {
                    w.names.insert((h.id, first + i), *s);
                }
            }
        }
    }
    let mut firsts = Vec::new();
    let mut place = 0u32;
    for (i, s) in frame.submits.iter().enumerate() {
        w.submit = i;
        firsts.push(place);
        for (heap, at, slot) in &s.views {
            if wanted.contains(&slot.res) || wanted.contains(&slot.counter) {
                w.names.insert((*heap, *at), *slot);
            } else {
                w.names.remove(&(*heap, *at));
            }
        }
        for d in &s.deltas {
            if wanted.contains(&d.res) {
                w.push(At::Cpu(i), d.res, true, "the CPU wrote it".into(), NONE, "memory the CPU sees".into(), How::Exact, Some((d.at, d.at + d.len)), Parts::ALL);
            }
        }
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            let here = place;
            place += 1;
            w.list(here, &Cmd::all(&frame.lists[l as usize].commands.0)?);
        }
    }
    Ok((w.out, firsts))
}

impl Walk<'_> {
    /// Whether the walk looks at one command only and this is not it.
    fn skipped(&self, at: At) -> bool {
        self.only.is_some_and(|(l, c)| at != At::Command(l, c))
    }

    fn width(&self, res: u32) -> u64 {
        self.resources.get(&res).map_or(0, |r| r.desc.width)
    }

    fn is_buffer(&self, res: u32) -> bool {
        self.resources
            .get(&res)
            .is_some_and(|r| r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0)
    }

    fn mips(&self, res: u32) -> u32 {
        self.resources.get(&res).map_or(1, |r| u32::from(r.desc.mips.max(1)))
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        at: At,
        res: u32,
        write: bool,
        what: String,
        pso: u32,
        via: String,
        how: How,
        range: Option<(u64, u64)>,
        parts: Parts,
    ) {
        if self.skipped(at) {
            return;
        }
        if !self.wanted.contains(&res) || !self.seen.insert((at, res, write, how, range, parts, self.at_slot)) {
            return;
        }
        let submit = self.submit;
        self.out.push(Access {
            at,
            submit,
            res,
            write,
            what,
            pso,
            via,
            how,
            range,
            parts,
            slot: self.at_slot,
        });
    }

    /// An access to a buffer's bytes `from` on (to the end of the buffer: the
    /// size is not said), or all of it.
    fn va_range(&self, va: &Va, len: Option<u64>) -> Option<(u32, (u64, u64))> {
        match va {
            Va::At { res, offset } => {
                let w = self.width(*res);
                let mut end = len.map_or(w, |l| offset + l);
                if w > 0 {
                    end = end.min(w);
                }
                Some((*res, (*offset, end.max(*offset))))
            }
            _ => None,
        }
    }

    fn list(&mut self, here: u32, cmds: &[Cmd]) {
        let mut l = List::default();
        for (n, c) in cmds.iter().enumerate() {
            let at = At::Command(here, n);
            match c {
                Cmd::Pipeline { pso } => {
                    l.pso = *pso;
                    l.compute = self
                        .pipelines
                        .get(pso)
                        .is_some_and(|p| has_code(p, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS.0));
                }
                Cmd::RootSignature { graphics, root } => {
                    l.roots[usize::from(*graphics)] = *root;
                    l.binds.retain(|k, _| k.0 != *graphics);
                }
                Cmd::Heaps { heaps } => l.heaps.clone_from(heaps),
                Cmd::RootView { graphics, kind, param, va } => {
                    l.binds.insert((*graphics, *param), Bind::View(*kind, va.clone()));
                }
                Cmd::Table { graphics, param, heap, slot } => {
                    l.binds.insert((*graphics, *param), Bind::Table(*heap, *slot));
                }
                Cmd::Constants { graphics, param, offset, values } => {
                    let Bind::Constants(all) = l
                        .binds
                        .entry((*graphics, *param))
                        .or_insert_with(|| Bind::Constants(Vec::new()))
                    else {
                        continue;
                    };
                    let end = *offset as usize + values.len();
                    if all.len() < end {
                        all.resize(end, 0);
                    }
                    all[*offset as usize..end].copy_from_slice(values);
                }
                Cmd::Targets { colors, depth } => l.targets = (colors.clone(), *depth),
                Cmd::IndexBuffer { view } => l.index = view.as_ref().map(|(va, size, _)| (va.clone(), *size)),
                Cmd::VertexBuffers { start, views, count } => {
                    for i in 0..*count {
                        match views.as_ref().and_then(|v| v.get(i as usize)) {
                            Some((va, size, _)) => _ = l.vertex.insert(start + i, (va.clone(), *size)),
                            None => _ = l.vertex.remove(&(start + i)),
                        }
                    }
                }
                c if c.runs_shaders() => self.work(at, c, &l),
                _ => self.other(at, c),
            }
        }
    }

    /// A buffer's or texture's access by a view in a table or root argument.
    #[allow(clippy::too_many_arguments)]
    fn viewed(&mut self, at: At, c: &Cmd, pso: u32, s: &Slot, via: String, how: How) {
        let what = describe(c);
        if s.kind == slot::UAV && self.wanted.contains(&s.counter) && s.counter != NONE {
            let off = word64(s, 6);
            self.push(at, s.counter, true, what.clone(), pso, format!("{via} (the view's counter)"), how, Some((off, off + 4)), Parts::ALL);
        }
        let res = s.res;
        if res == NONE || !self.wanted.contains(&res) {
            return;
        }
        let write = s.kind == slot::UAV;
        let via = format!("{via}: {}", slot_name(s));
        if self.is_buffer(res) {
            let (range, _) = buffer_range(s, self.width(res));
            self.push(at, res, write, what.clone(), pso, via.clone(), how, Some(range), Parts::ALL);
            if write {
                // (A view with unordered access can be read too.)
                self.push(at, res, false, what, pso, format!("{via} (may be read as well)"), how, Some(range), Parts::ALL);
            }
        } else {
            let parts = view_parts(s);
            self.push(at, res, write, what.clone(), pso, via.clone(), how, None, parts);
            if write {
                self.push(at, res, false, what, pso, format!("{via} (may be read as well)"), how, None, parts);
            }
        }
    }

    /// The heap slots `at` was measured to take, if it was.
    fn measured(&self, at: At) -> Option<Vec<u32>> {
        match at {
            At::Command(l, n) => self.picked?.get(&(l, n)).cloned(),
            At::Cpu(_) => None,
        }
    }

    /// A draw or dispatch.
    fn work(&mut self, at: At, c: &Cmd, l: &List) {
        if self.skipped(at) {
            return;
        }
        let what = describe(c);
        let pso = l.pso;
        let graphics = !l.compute;
        let root = l.roots[usize::from(graphics)];
        let params = self.roots.get(&root).cloned().unwrap_or_default();
        let binds: Vec<(u32, &Bind)> = l
            .binds
            .iter()
            .filter(|(k, _)| k.0 == graphics)
            .map(|(k, b)| (k.1, b))
            .collect();
        for (param, bind) in binds {
            match bind {
                Bind::View(kind, va) => {
                    let Some((res, range)) = self.va_range(va, None) else {
                        continue;
                    };
                    let name = ["?", "constant buffer", "shader resource", "unordered access"]
                        .get(*kind as usize)
                        .copied()
                        .unwrap_or("?");
                    let via = format!("root view {param} ({name}) +{:#x}", range.0);
                    let (write, other) = (*kind == 3, *kind == 3);
                    if self.is_buffer(res) {
                        self.push(at, res, write, what.clone(), pso, via.clone(), How::Bound, Some(range), Parts::ALL);
                        if other {
                            self.push(at, res, false, what.clone(), pso, format!("{via} (may be read as well)"), How::Bound, Some(range), Parts::ALL);
                        }
                    }
                }
                Bind::Table(heap, first) => {
                    let Some(Param::Table(ranges)) = params.get(param as usize) else {
                        continue;
                    };
                    let mut next = 0u32;
                    for r in ranges {
                        let start = if r.offset == REST { next } else { r.offset };
                        let count = if r.count == REST {
                            self.heap_sizes.get(heap).map_or(0, |h| h.0).saturating_sub(first + start)
                        } else {
                            r.count
                        };
                        next = start.saturating_add(count);
                        if r.kind == 3 {
                            continue;
                        }
                        let how = if r.count == REST { How::Reach } else { How::Bound };
                        let Some(&want) = [slot::SRV, slot::UAV, slot::CBV].get(r.kind as usize) else {
                            continue;
                        };
                        let (lo, hi) = (first + start, first.saturating_add(start).saturating_add(count));
                        let found: Vec<(u32, Slot)> = self
                            .names
                            .range((*heap, lo)..(*heap, hi))
                            .filter(|(_, s)| s.kind == want)
                            .map(|(k, s)| (k.1, *s))
                            .collect();
                        for (i, s) in found {
                            let via = format!("table {param} slot {i} (heap {heap})");
                            self.at_slot = Some((*heap, i));
                            self.viewed(at, c, pso, &s, via, how);
                            self.at_slot = None;
                        }
                    }
                }
                Bind::Constants(_) if self.measured(at).is_some() => {}
                Bind::Constants(values) => {
                    // A constant that is a place in a heap (32 bytes a slot):
                    // what the shader may pick from there.
                    let heaps: Vec<u32> = l
                        .heaps
                        .iter()
                        .copied()
                        .filter(|h| self.heap_sizes.get(h).is_some_and(|s| s.1 != D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER.0))
                        .collect();
                    for (k, v) in values.iter().enumerate() {
                        if v & 31 != 0 || v >> 5 < 64 {
                            continue;
                        }
                        let first = v >> 5;
                        for heap in &heaps {
                            let found: Vec<(u32, Slot)> = self
                                .names
                                .range((*heap, first)..(*heap, first.saturating_add(self.span)))
                                .map(|(k, s)| (k.1, *s))
                                .collect();
                            for (i, s) in found {
                                let via = format!("root constant {param}[{k}] = {v:#x} leads to slot {i} (heap {heap})");
                                self.at_slot = Some((*heap, i));
                                self.viewed(at, c, pso, &s, via, How::Reach);
                                self.at_slot = None;
                            }
                        }
                    }
                }
            }
        }
        // The heap slots the command was measured to take.
        if let Some(slots) = self.measured(at) {
            let heaps: Vec<u32> = l
                .heaps
                .iter()
                .copied()
                .filter(|h| self.heap_sizes.get(h).is_some_and(|s| s.1 != D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER.0))
                .collect();
            for heap in heaps {
                for &i in &slots {
                    if let Some(s) = self.names.get(&(heap, i)).copied() {
                        self.at_slot = Some((heap, i));
                        self.viewed(at, c, pso, &s, format!("picked slot {i} (heap {heap})"), How::Picked);
                        self.at_slot = None;
                    }
                }
            }
        }
        if graphics {
            let p = self.pipelines.get(&pso).map(|p| draws_of(p)).unwrap_or_default();
            for (i, s) in l.targets.0.iter().enumerate() {
                if i < p.targets as usize && p.color.get(i).copied().unwrap_or(true) && s.res != NONE {
                    let parts = view_parts(s);
                    self.push(at, s.res, true, what.clone(), pso, format!("render target {i}"), How::Bound, None, parts);
                }
            }
            if let Some(s) = &l.targets.1
                && s.res != NONE
            {
                let flags = if s.described != 0 { word(s, 2) } else { 0 };
                let written = (p.depth && flags & 1 == 0) || (p.stencil && flags & 2 == 0);
                let parts = view_parts(s);
                if written {
                    let part = match (p.depth && flags & 1 == 0, p.stencil && flags & 2 == 0) {
                        (true, true) => "depth and stencil",
                        (true, false) => "depth",
                        _ => "stencil",
                    };
                    self.push(at, s.res, true, what.clone(), pso, format!("depth target ({part} written by the pipeline's state)"), How::Bound, None, parts);
                }
                self.push(at, s.res, false, what.clone(), pso, "depth target (tested)".into(), How::Bound, None, parts);
            }
            if matches!(c, Cmd::DrawIndexed { .. } | Cmd::Indirect { .. })
                && let Some((va, size)) = &l.index
                && let Some((res, range)) = self.va_range(va, Some(u64::from(*size)))
            {
                self.push(at, res, false, what.clone(), pso, "index buffer".into(), How::Bound, Some(range), Parts::ALL);
            }
            if !matches!(c, Cmd::DispatchMesh { .. }) {
                for (slot, (va, size)) in &l.vertex {
                    if let Some((res, range)) = self.va_range(va, Some(u64::from(*size))) {
                        self.push(at, res, false, what.clone(), pso, format!("vertex buffer {slot}"), How::Bound, Some(range), Parts::ALL);
                    }
                }
            }
        }
        if let Cmd::Indirect { signature, most, args, at: from, count, count_at } = c {
            let stride = self
                .frame
                .signatures
                .iter()
                .find(|s| s.id == *signature)
                .map_or(0, |s| u64::from(s.stride));
            self.push(at, *args, false, what.clone(), pso, "indirect arguments".into(), How::Exact, Some((*from, from + stride * u64::from(*most))), Parts::ALL);
            if *count != NONE {
                self.push(at, *count, false, what, pso, "indirect count".into(), How::Exact, Some((*count_at, count_at + 4)), Parts::ALL);
            }
        }
    }

    /// A copy, clear, resolve or other command that is not a draw.
    fn other(&mut self, at: At, c: &Cmd) {
        if self.skipped(at) {
            return;
        }
        let what = describe(c);
        let none = NONE;
        let whole = |w: &Self, res: u32| w.is_buffer(res).then(|| (0, w.width(res)));
        match c {
            Cmd::CopyBuffer { dst, dst_at, src, src_at, len } => {
                self.push(at, *dst, true, what.clone(), none, "copy destination".into(), How::Exact, Some((*dst_at, dst_at + len)), Parts::ALL);
                self.push(at, *src, false, what, none, "copy source".into(), How::Exact, Some((*src_at, src_at + len)), Parts::ALL);
            }
            Cmd::CopyResource { dst, src } => {
                let (d, s) = (whole(self, *dst), whole(self, *src));
                self.push(at, *dst, true, what.clone(), none, "copy destination".into(), How::Exact, d, Parts::ALL);
                self.push(at, *src, false, what, none, "copy source".into(), How::Exact, s, Parts::ALL);
            }
            Cmd::CopyTexture { dst, src, .. } => {
                for (loc, write) in [(dst, true), (src, false)] {
                    let via = if write { "copy destination" } else { "copy source" };
                    match loc {
                        Loc::Sub { res, sub } => {
                            let parts = Parts::sub(*sub, self.mips(*res));
                            self.push(at, *res, write, what.clone(), none, via.into(), How::Exact, None, parts);
                        }
                        Loc::Placed { res, offset, format, size, pitch } => {
                            // A row of a block-compressed format is a row of blocks.
                            let (rows, row) = match super::sim::block(*format) {
                                Some((side, bytes)) => (
                                    u64::from(size[1].div_ceil(side)) * u64::from(size[2].max(1)),
                                    u64::from(size[0].div_ceil(side)) * bytes as u64,
                                ),
                                None => (
                                    u64::from(size[1]) * u64::from(size[2].max(1)),
                                    texel_bytes(*format).map_or(u64::from(*pitch), |b| b as u64 * u64::from(size[0])),
                                ),
                            };
                            let len = rows.saturating_sub(1) * u64::from(*pitch) + row;
                            let range = (*offset, offset + len);
                            self.push(at, *res, write, what.clone(), none, format!("{via} (laid out as a texture)"), How::Exact, Some(range), Parts::ALL);
                        }
                    }
                }
            }
            Cmd::Resolve { dst, dst_sub, src, src_sub, .. } | Cmd::ResolveRegion { dst, dst_sub, src, src_sub, .. } => {
                let (d, s) = (Parts::sub(*dst_sub, self.mips(*dst)), Parts::sub(*src_sub, self.mips(*src)));
                self.push(at, *dst, true, what.clone(), none, "resolve destination".into(), How::Exact, None, d);
                self.push(at, *src, false, what, none, "resolve source".into(), How::Exact, None, s);
            }
            Cmd::ClearTarget { view, .. } | Cmd::ClearDepth { view, .. } => {
                let parts = view_parts(view);
                self.push(at, view.res, true, what, none, "cleared".into(), How::Exact, None, parts);
            }
            Cmd::Discard { res, subs, .. } => {
                let parts = match subs {
                    Some([first, n]) => Parts { mips: (0, REST), slices: (*first, *n) },
                    None => Parts::ALL,
                };
                let all = whole(self, *res);
                self.push(at, *res, true, what, none, "its contents are undefined afterwards".into(), How::Exact, all, parts);
            }
            Cmd::ResolveQuery { kind, first: _, count, dst, at: to, .. } => {
                let each = if *kind == 3 { 88 } else { 8 };
                self.push(at, *dst, true, what, none, "query results".into(), How::Exact, Some((*to, to + u64::from(*count) * each)), Parts::ALL);
            }
            Cmd::WriteImmediate { all } => {
                for (va, _, _) in all {
                    if let Some((res, range)) = self.va_range(va, Some(4)) {
                        self.push(at, res, true, what.clone(), none, "written immediately".into(), How::Exact, Some(range), Parts::ALL);
                    }
                }
            }
            _ => {}
        }
    }
}

fn describe(c: &Cmd) -> String {
    match c {
        Cmd::Draw { vertices, instances, .. } => format!("Draw {vertices} vertices x {instances}"),
        Cmd::DrawIndexed { indices, instances, .. } => format!("DrawIndexed {indices} indices x {instances}"),
        Cmd::Dispatch { groups } => format!("Dispatch {}x{}x{}", groups[0], groups[1], groups[2]),
        Cmd::DispatchMesh { groups } => format!("DispatchMesh {}x{}x{}", groups[0], groups[1], groups[2]),
        Cmd::Indirect { most, .. } => format!("Indirect (up to {most})"),
        Cmd::CopyBuffer { len, .. } => format!("CopyBuffer {len} bytes"),
        Cmd::CopyTexture { .. } => "CopyTexture".into(),
        Cmd::CopyResource { .. } => "CopyResource".into(),
        Cmd::Resolve { .. } | Cmd::ResolveRegion { .. } => "Resolve".into(),
        Cmd::ClearTarget { .. } => "ClearRenderTarget".into(),
        Cmd::ClearDepth { .. } => "ClearDepthStencil".into(),
        Cmd::Discard { .. } => "DiscardResource".into(),
        Cmd::ResolveQuery { .. } => "ResolveQueryData".into(),
        Cmd::WriteImmediate { .. } => "WriteBufferImmediate".into(),
        other => format!("{other:?}"),
    }
}

fn slot_name(s: &Slot) -> String {
    let kind = ["empty", "cbv", "srv", "uav", "sampler", "rtv", "dsv"]
        .get(s.kind as usize)
        .copied()
        .unwrap_or("?");
    if s.described == 0 {
        format!("{kind} of all of it")
    } else {
        format!("{kind} view")
    }
}

/// A resource as a report names it.
pub(super) fn called(r: &wire::Resource) -> String {
    if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
        format!("#{} '{}' buffer {:#x} bytes", r.id, r.name, r.desc.width)
    } else {
        format!(
            "#{} '{}' {}x{}x{} m{} f{}",
            r.id, r.name, r.desc.width, r.desc.height, r.desc.depth, r.desc.mips, r.desc.format
        )
    }
}

/// The resources a target names: its number, or those with the text in their
/// names.
fn resolve<'a>(frame: &'a Frame, t: &Target) -> Vec<&'a wire::Resource> {
    match t.what.parse::<u32>() {
        Ok(id) => frame.resources.iter().filter(|r| r.id == id).collect(),
        Err(_) => frame.resources.iter().filter(|r| r.name.contains(&t.what)).collect(),
    }
}

fn overlap(a: Option<(u64, u64)>, b: Option<(u64, u64)>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.0 < b.1 && b.0 < a.1,
        _ => true,
    }
}

fn dxil(frame: &Frame, p: &wire::Pipeline) -> String {
    let all: Vec<String> = p
        .parts
        .iter()
        .filter_map(|part| match part {
            wire::Part::Code { blob, .. } => {
                let c = frame.codes.get(*blob as usize)?;
                Some(c.hash[..8].iter().map(|b| format!("{b:02x}")).collect())
            }
            _ => None,
        })
        .collect();
    all.join(" ")
}

/// How a resource got its contents at the frame's start.
pub(super) fn at_start(frame: &Frame, res: u32) -> String {
    let own: Vec<_> = frame.contents.iter().filter(|c| c.res == res).collect();
    let Some(r) = frame.resources.iter().find(|r| r.id == res) else {
        return String::new();
    };
    if r.late {
        "made after the frame started: no contents at its start".into()
    } else if r.idle {
        "shares memory with another resource that was in use: its contents are not in the capture".into()
    } else if own.is_empty() {
        "no contents in the capture (never read by the frame, or not recorded)".into()
    } else if own.iter().all(|c| c.file == ZERO) {
        "all bytes zero at the frame's start".into()
    } else {
        "recorded contents at the frame's start".into()
    }
}

/// The report of a query, from the capture alone.
pub fn ask(folder: &Path, q: &Query, line: &mut dyn FnMut(&str)) -> Result<()> {
    let frame = Frame::read(&find(folder)?.join("frame.bin"))?;
    let mut found: Vec<(&Target, &wire::Resource)> = Vec::new();
    for t in &q.targets {
        let r = resolve(&frame, t);
        if r.is_empty() {
            line(&format!("{}: no such resource in the frame", t.what));
        }
        found.extend(r.into_iter().map(|r| (t, r)));
    }
    let wanted: HashSet<u32> = found.iter().map(|(_, r)| r.id).collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let (all, firsts) = analyse_with(&frame, &wanted, q.span, None, q.picked.as_ref())?;
    let pipelines: HashMap<u32, &wire::Pipeline> = frame.pipelines.iter().map(|p| (p.id, p)).collect();
    for (t, r) in found {
        report(&frame, &pipelines, &all, &firsts, q, t, r, line);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn report(
    frame: &Frame,
    pipelines: &HashMap<u32, &wire::Pipeline>,
    all: &[Access],
    firsts: &[u32],
    q: &Query,
    t: &Target,
    r: &wire::Resource,
    line: &mut dyn FnMut(&str),
) {
    let is_buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
    let verb = if q.writes { "writes" } else { "reads" };
    let mips = u32::from(r.desc.mips.max(1));
    let mut head = called(r);
    if let Some(sub) = t.sub {
        let _ = write!(head, ", subresource {sub}");
    }
    if let Some((a, b)) = t.range {
        let _ = write!(head, ", bytes {a:#x}..{b:#x}");
    }
    line(&format!("{head}: {}", at_start(frame, r.id)));
    let range = t.range.filter(|_| is_buffer);
    let mut mine: Vec<&Access> = all
        .iter()
        .filter(|a| {
            a.res == r.id
                && a.write == q.writes
                && overlap(a.range, range)
                && t.sub.is_none_or(|s| is_buffer || a.parts.holds(s, mips))
                && !(q.bound_only && a.how == How::Reach)
                && match a.at {
                    At::Command(l, _) => q.lists.is_none_or(|(x, y)| (x..=y).contains(&l)),
                    At::Cpu(_) => true,
                }
        })
        .collect();
    mine.sort_by_key(|a| a.at.key(firsts));
    if let Some((l, c)) = q.before {
        let key = (l, c as i64);
        mine.retain(|a| a.at.key(firsts) < key);
        line(&format!("  before {l}:{c}, the last that {verb} it:"));
        let last = mine.last().copied();
        let last_certain = mine.iter().rev().find(|a| a.how != How::Reach).copied();
        match (last, last_certain) {
            (None, _) => line("  nothing does."),
            (Some(a), c) => {
                line(&format!("  {}", text(frame, pipelines, firsts, a)));
                if let Some(c) = c.filter(|c| !std::ptr::eq(*c, a)) {
                    line(&format!("  the last whose arguments or own range name it: {}", text(frame, pipelines, firsts, c)));
                }
            }
        }
        return;
    }
    let count = |h: How| mine.iter().filter(|a| a.how == h).count();
    if mine.is_empty() {
        let views = view_names(frame, r.id);
        line(&format!(
            "  nothing in the frame {verb} it: no copy, clear, resolve, draw, dispatch or CPU delta{}{}.",
            if q.writes { "" } else { " (or index, vertex, indirect, root, table or constant-reachable read)" },
            if range.is_some() { " overlaps that range" } else { "" },
        ));
        if !views.is_empty() {
            line(&format!("  views of it in the heaps: {views}"));
            line("  (a view no command's root arguments, tables or constants lead to is never used.)");
        }
        return;
    }
    line(&format!(
        "  {} commands {verb} it: {} exact, {} named by arguments or tables (the view's range, not what the shader touched), {} that a root constant may lead to",
        mine.len(),
        count(How::Exact),
        count(How::Bound),
        count(How::Reach),
    ));
    for a in &mine {
        line(&format!("  {}", text(frame, pipelines, firsts, a)));
    }
}

fn view_names(frame: &Frame, res: u32) -> String {
    let mut by: BTreeMap<(u32, u8), (u32, u32)> = BTreeMap::new();
    for h in &frame.descriptor_heaps {
        for (first, n, s) in &h.runs {
            if s.res == res || s.counter == res {
                let e = by.entry((h.id, s.kind)).or_insert((*first, 0));
                e.0 = e.0.min(*first);
                e.1 += n;
            }
        }
    }
    let kind = |k: u8| {
        ["empty", "cbv", "srv", "uav", "sampler", "rtv", "dsv"]
            .get(k as usize)
            .copied()
            .unwrap_or("?")
    };
    by.iter()
        .map(|((h, k), (first, n))| format!("{n} {} from slot {first} of heap {h}", kind(*k)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Where an access is, as a report says it.
pub(super) fn place(firsts: &[u32], at: At) -> String {
    match at {
        At::Cpu(s) => format!("before submission {s} (list {})", firsts.get(s).copied().unwrap_or(0)),
        At::Command(l, c) => format!("{l}:{c}"),
    }
}

pub(super) fn text(frame: &Frame, pipelines: &HashMap<u32, &wire::Pipeline>, firsts: &[u32], a: &Access) -> String {
    let place = place(firsts, a.at);
    let pso = match pipelines.get(&a.pso) {
        Some(p) => format!(" pso {} '{}' DXIL {}", p.id, p.name, dxil(frame, p)),
        None => String::new(),
    };
    let range = match a.range {
        Some((lo, hi)) => format!(" bytes {lo:#x}..{hi:#x}"),
        None => a.parts.text(),
    };
    let how = match a.how {
        How::Exact => "",
        How::Bound => " [view's range only]",
        How::Reach => " [only if the shader picks it]",
        How::Picked => " [picked, measured]",
    };
    format!("{place} {}{pso}: {}{range}{how}", a.what, a.via)
}

/// The bytes of `a` and `b` (as long as the shorter) that differ, and the
/// first and last of them (`from`: where `a` starts in its buffer).
pub fn differ(a: &[u8], b: &[u8], from: u64) -> (u64, Option<(u64, u64)>) {
    let (mut n, mut span) = (0u64, None);
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        if x != y {
            n += 1;
            let at = from + i as u64;
            span = Some(span.map_or((at, at), |(f, _)| (f, at)));
        }
    }
    (n, span)
}

impl Player {
    /// Runs the frame with a copy of the buffer's range (`target`) after every
    /// command that the static analysis says may write it (and before, if the
    /// room allows), and says which of them changed bytes, and which bytes.
    pub fn measure(
        &mut self,
        o: &Options,
        q: &Query,
        target: &Target,
        say: &mut dyn FnMut(String),
    ) -> Result<()> {
        let (id, width, name, writers) = {
            let frame = &self.frame;
            let rs = resolve(frame, target);
            let res = match rs.as_slice() {
                [r] => *r,
                [] => bail!("{}: no such resource in the frame", target.what),
                more => bail!(
                    "{}: {} resources have that in their names; use a number",
                    target.what,
                    more.len()
                ),
            };
            if res.desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER.0 {
                bail!("--measured is of buffers; for a texture's texels use --pixel or --images");
            }
            let width = res.desc.width;
            let (lo, hi) = target.range.map_or((0, width), |(a, b)| (a.min(width), b.min(width)));
            let wanted: HashSet<u32> = [res.id].into();
            let (all, _) = analyse(frame, &wanted, q.span)?;
            // The commands that may write it, and their pipelines.
            let mut writers: BTreeMap<(u32, usize), u32> = BTreeMap::new();
            for a in &all {
                if let At::Command(l, c) = a.at
                    && a.write
                    && overlap(a.range, Some((lo, hi)))
                    && !(q.bound_only && a.how == How::Reach)
                    && q.lists.is_none_or(|(x, y)| (x..=y).contains(&l))
                {
                    writers.insert((l, c), a.pso);
                }
            }
            (res.id, width, called(res), writers)
        };
        let (lo, hi) = target.range.map_or((0, width), |(a, b)| (a.min(width), b.min(width)));
        let len = hi.saturating_sub(lo);
        if len == 0 {
            bail!("the range is empty");
        }
        if writers.is_empty() {
            say(format!("{name}: no command may write it, so there is nothing to measure"));
            return Ok(());
        }
        // A copy before and after each; fewer if the room is short.
        let budget = 512u64 << 20;
        let n = writers.len() as u64;
        let both = (2 * n) * len <= budget;
        let copies = if both { 2 * n } else { n + 1 };
        if copies * len > budget {
            bail!(
                "{n} commands x {len} bytes is more than {} MB: give a narrower range (`<resource>:<from>..<to>`) or --lists",
                budget >> 20,
            );
        }
        let mut report = Report::default();
        self.set_merging(self.merges(o))?;
        let submits = self.edited(o, &mut report, &[])?;
        let mut made = Vec::new();
        let (mut here, mut slot, mut first) = (0u32, 0u64, true);
        for lists in &submits {
            let mut out_lists = Vec::new();
            // A buffer is in the common state at each submission's start.
            let mut state = COMMON;
            for cmds in lists {
                let mut out = Vec::with_capacity(cmds.len());
                for (n, c) in cmds.iter().enumerate() {
                    let writes = writers.contains_key(&(here, n));
                    let snap = |state: u32, slot: &mut u64, out: &mut Vec<Cmd>| {
                        let sources = state & COPY_SOURCE != 0;
                        let barrier = |before: u32, after: u32| Cmd::Barriers {
                            all: vec![Barrier::Transition {
                                flags: 0,
                                res: id,
                                sub: ALL,
                                before: before as i32,
                                after: after as i32,
                            }],
                        };
                        if !sources {
                            out.push(barrier(state, COPY_SOURCE));
                        }
                        out.push(Cmd::CopyBuffer {
                            dst: edit::PROBE,
                            dst_at: *slot * len,
                            src: id,
                            src_at: lo,
                            len,
                        });
                        if !sources {
                            out.push(barrier(COPY_SOURCE, state));
                        }
                        *slot += 1;
                    };
                    if writes && (both || first) {
                        snap(state, &mut slot, &mut out);
                        first = false;
                    }
                    out.push(c.clone());
                    // The state the command leaves it in: its barriers; and a
                    // buffer in the common state is promoted by its use.
                    let mut changed = Vec::new();
                    states::changes(c, &mut changed);
                    for ch in changed.iter().filter(|ch| ch.res == id && !ch.alias) {
                        state = match (ch.promoted, state) {
                            (true, COMMON) => COPY_DEST,
                            (true, s) => s,
                            (false, _) => ch.after,
                        };
                    }
                    if writes && state == COMMON {
                        state = match c {
                            Cmd::CopyBuffer { .. } => COPY_DEST,
                            c if c.runs_shaders() => UNORDERED_ACCESS,
                            _ => COMMON,
                        };
                    }
                    if writes {
                        snap(state, &mut slot, &mut out);
                    }
                }
                out_lists.push(out);
                here += 1;
            }
            made.push(out_lists);
        }
        let bytes = self.probed(o, &made, slot * len)?;
        say(format!(
            "{name}: bytes {lo:#x}..{hi:#x}, copied after {n} commands that may write it (and before each: {both})"
        ));
        for n in report.notes.drain(..) {
            say(n);
        }
        let get = |i: u64| &bytes[(i * len) as usize..][..len as usize];
        let (mut i, mut last, mut changed_by): (u64, Option<&[u8]>, Option<(u32, usize)>) =
            (0, None, None);
        for (idx, (key, pso)) in writers.iter().enumerate() {
            let was = if both || idx == 0 {
                let before = get(i);
                i += 1;
                if let Some(was) = last {
                    let (n, span) = differ(was, before, lo);
                    if n > 0 {
                        say(format!(
                            "  before {}:{}, not by the commands above: {n} bytes changed{}",
                            key.0,
                            key.1,
                            span_text(span)
                        ));
                    }
                }
                before
            } else {
                last.unwrap_or(get(i))
            };
            let now = get(i);
            i += 1;
            let (n, span) = differ(was, now, lo);
            let pipeline = if *pso == NONE {
                String::new()
            } else {
                format!(" pso {pso} {}", self.pipeline_name(*pso))
            };
            let what = self.command_text(*key);
            let result = if n == 0 {
                "changed no byte".to_owned()
            } else {
                format!("changed {n} bytes{}", span_text(span))
            };
            say(format!("  {}:{} {what}{pipeline}: {result}", key.0, key.1));
            if n > 0 {
                changed_by = Some(*key);
            }
            last = Some(now);
        }
        match changed_by {
            Some((l, c)) => say(format!("the last command that changed it: {l}:{c}")),
            None => say("no command changed a byte of it in this run".into()),
        }
        Ok(())
    }

    fn command_text(&self, (list, command): (u32, usize)) -> String {
        let mut here = 0;
        for s in &self.frame.submits {
            for &l in s.lists.iter().filter(|&&l| l != MISSING) {
                if here == list {
                    return self
                        .commands
                        .get(l as usize)
                        .and_then(|c| c.get(command))
                        .map(describe)
                        .unwrap_or_default();
                }
                here += 1;
            }
        }
        String::new()
    }
}

fn span_text(span: Option<(u64, u64)>) -> String {
    span.map_or(String::new(), |(a, b)| format!(" in {a:#x}..={b:#x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_read() {
        let t = Target::parse("12").unwrap();
        assert_eq!((t.what.as_str(), t.sub, t.range), ("12", None, None));
        let t = Target::parse("12.3").unwrap();
        assert_eq!((t.what.as_str(), t.sub), ("12", Some(3)));
        let t = Target::parse("12:0x100..0x200").unwrap();
        assert_eq!(t.range, Some((0x100, 0x200)));
        let t = Target::parse("glass mask:16..32").unwrap();
        assert_eq!((t.what.as_str(), t.range), ("glass mask", Some((16, 32))));
        assert!(Target::parse("").is_none());
        let t = Target::parse("some.name").unwrap();
        assert_eq!((t.what.as_str(), t.sub), ("some.name", None));
    }

    #[test]
    fn parts_hold_subresources() {
        // A texture of 3 mips: subresource = mip + 3 * slice.
        let p = Parts::sub(4, 3);
        assert_eq!(p.mips, (1, 1));
        assert_eq!(p.slices, (1, 1));
        assert!(p.holds(4, 3) && !p.holds(3, 3) && !p.holds(5, 3));
        assert!(Parts::ALL.holds(7, 3));
        let some = Parts { mips: (0, REST), slices: (2, 2) };
        assert!(some.holds(6, 3) && some.holds(11, 3) && !some.holds(12, 3) && !some.holds(5, 3));
    }

    /// Root signatures as the host's serializer writes them, in both
    /// versions: a table of an unordered-access range and an unbounded shader
    /// resource range after it, and constants.
    #[test]
    fn root_tables_are_read() {
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let ranges = [
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                NumDescriptors: 4,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            },
            D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: u32::MAX,
                BaseShaderRegister: 0,
                RegisterSpace: 1,
                OffsetInDescriptorsFromTableStart: u32::MAX,
            },
        ];
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: 2,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 2,
            pParameters: params.as_ptr(),
            ..Default::default()
        };
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: descriptions that live through the call; the blob's own bytes.
        let v1 = unsafe {
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1_0, &mut blob, None).unwrap();
            let b = blob.take().unwrap();
            std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec()
        };
        // Version 1.1, from the same ranges (the new fields as the old ones
        // were: volatile).
        let ranges11: Vec<D3D12_DESCRIPTOR_RANGE1> = ranges
            .iter()
            .map(|r| D3D12_DESCRIPTOR_RANGE1 {
                RangeType: r.RangeType,
                NumDescriptors: r.NumDescriptors,
                BaseShaderRegister: r.BaseShaderRegister,
                RegisterSpace: r.RegisterSpace,
                Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
                OffsetInDescriptorsFromTableStart: r.OffsetInDescriptorsFromTableStart,
            })
            .collect();
        let params11 = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                        NumDescriptorRanges: 2,
                        pDescriptorRanges: ranges11.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let versioned = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: 2,
                    pParameters: params11.as_ptr(),
                    ..Default::default()
                },
            },
        };
        // SAFETY: as above.
        let v11 = unsafe {
            D3D12SerializeVersionedRootSignature(&versioned, &mut blob, None).unwrap();
            let b = blob.take().unwrap();
            std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec()
        };
        let expected = [
            Param::Table(vec![
                RootRange { kind: 1, count: 4, offset: 0 },
                RootRange { kind: 0, count: u32::MAX, offset: u32::MAX },
            ]),
            Param::Other,
        ];
        for (what, blob) in [("1.0", &v1), ("1.1", &v11)] {
            assert_eq!(root_params(blob).as_deref(), Some(&expected[..]), "version {what}");
        }
        // The chunk alone parses as the container's part does.
        assert!(root_params(&v1[..30]).is_none());
        assert!(root_params(b"").is_none());
    }

    #[test]
    fn views_say_their_bytes() {
        let mut s = Slot::EMPTY;
        s.kind = slot::UAV;
        s.described = 1;
        let set = |s: &mut Slot, i: usize, v: u32| s.desc[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        // R32_TYPELESS raw: 4 bytes an element, elements 10..30.
        set(&mut s, 0, 0);
        set(&mut s, 1, 1);
        set(&mut s, 2, 10);
        set(&mut s, 4, 20);
        set(&mut s, 8, 1);
        assert_eq!(buffer_range(&s, 1000), ((40, 120), true));
        // A structure of 16 bytes.
        set(&mut s, 5, 16);
        set(&mut s, 8, 0);
        assert_eq!(buffer_range(&s, 1000), ((160, 480), true));
        assert_eq!(buffer_range(&s, 300), ((160, 300), true), "the buffer ends it");
        let mut c = Slot::EMPTY;
        c.kind = slot::CBV;
        c.described = 1;
        c.set_address(64);
        set(&mut c, 2, 32);
        assert_eq!(buffer_range(&c, 1000), ((64, 96), true));
    }

    #[test]
    fn differences_are_counted() {
        assert_eq!(differ(&[1, 2, 3, 4], &[1, 2, 3, 4], 0), (0, None));
        assert_eq!(differ(&[1, 2, 3, 4], &[1, 9, 3, 8], 16), (2, Some((17, 19))));
    }
}
