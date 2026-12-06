//! What a frame reads that its capture does not hold, and what our own passes
//! would reach outside their buffers: `victory replay <folder> --missing`.
//! From the capture alone (no device, seconds), so a replay that hangs or
//! draws garbage is first asked here.
//!
//! A read is missing where the bytes it names had no contents at the frame's
//! start, no CPU write before its submission and no earlier write by a
//! command of the frame. A buffer the CPU writes counts as held whole from
//! its first write: the recorder's first look keeps only the pages that are
//! not zero. What a draw or dispatch reads is what its arguments
//! and tables name (`query`): a view's range, not what the shader touched, so
//! those lines say so.
//!
//! Our own passes check nothing on the card: they read and write where their
//! root constants (and the detiling shader's tables) say. Each has a check
//! next to its shader: the detiling dispatches against the bytes the capture
//! gives their tables at their submission ([`crate::detile::outside`]), the
//! argument clamp's and the mesh record converter's against their
//! constants ([`crate::indirect::outside`], [`crate::mesh::outside`]); the
//! replay dispatches none of a failing one ([`outside`]).

use super::query::{self, Access, At, How};
use super::*;

/// Merged byte ranges.
#[derive(Clone, Debug, Default)]
struct Ranges(Vec<(u64, u64)>);

impl Ranges {
    fn add(&mut self, (a, b): (u64, u64)) {
        if a >= b {
            return;
        }
        self.0.push((a, b));
        self.0.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(self.0.len());
        for &(a, b) in &self.0 {
            match out.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => out.push((a, b)),
            }
        }
        self.0 = out;
    }

    /// The parts of `(a, b)` none of these hold.
    fn outside(&self, (a, b): (u64, u64)) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut at = a;
        for &(x, y) in &self.0 {
            if y <= at {
                continue;
            }
            if x >= b {
                break;
            }
            if x > at {
                out.push((at, x));
            }
            at = at.max(y);
            if at >= b {
                break;
            }
        }
        if at < b {
            out.push((at, b));
        }
        out
    }
}

fn ranges_text(all: &[(u64, u64)]) -> String {
    let shown: Vec<String> = all.iter().take(4).map(|(a, b)| format!("{a:#x}..{b:#x}")).collect();
    let more = if all.len() > 4 { format!(" and {} more", all.len() - 4) } else { String::new() };
    format!("{}{more}", shown.join(", "))
}

/// One read of bytes the capture does not hold.
#[derive(Debug)]
pub struct Miss {
    pub access: Access,
    /// The bytes of its range (of a buffer) not held; empty for a texture.
    pub bytes: Vec<(u64, u64)>,
}

/// How many heap slots after a root constant count as reachable by it
/// (`--reach`'s default).
const REACH: u32 = 16;

/// How far into a view a read's first missing byte may lie and still be
/// counted near its address: one page.
pub const NEAR: u64 = 0x1000;

impl Miss {
    /// For a read by a view's range: how far past the view's first byte the
    /// first byte not held lies. A root view reaches to its buffer's end, so
    /// a read whose missing bytes all lie far past its address is most
    /// likely an over-estimate; one missing near the address, most likely
    /// not.
    pub fn gap(&self) -> Option<u64> {
        match (self.access.how, self.access.range, self.bytes.first()) {
            (How::Bound, Some((first, _)), Some(&(missing, _))) => Some(missing.saturating_sub(first)),
            _ => None,
        }
    }

    /// Exact, a texture, or a view's range missing near its address.
    pub fn near(&self) -> bool {
        self.gap().is_none_or(|g| g < NEAR)
    }
}

/// The reads of the frame that name memory the capture never recorded, in
/// the frame's order, and where each submission's first list lies. `Reach`
/// reads (a heap slot a constant may lead to; its writes count as holding
/// what they may write), our passes' host words
/// ([`Pass::host_words`]) and reads of views they only store to
/// ([`Pass::written_only`]) are left out.
pub fn misses(frame: &Frame) -> Result<(Vec<Miss>, Vec<u32>)> {
    // Words of the host's own that our passes use are not the title's, and
    // views they only store to are not read.
    let (mut host, mut stored, mut reach) = (HashSet::new(), HashSet::new(), HashMap::new());
    dispatches(frame, &ours(frame), &mut |_, (list, n), pass, b, _| {
        for &p in pass.host_words() {
            if let Some((res, _)) = b.views[p as usize - 1] {
                host.insert(res);
            }
        }
        for &p in pass.written_only() {
            if let Some((res, _)) = b.views[p as usize - 1] {
                stored.insert((At::Command(list, n), res));
            }
        }
        // The clamp's constants say how far into its arguments it reaches.
        if let (Pass::Clamp, Some((res, _))) = (pass, b.views[0]) {
            reach.insert((At::Command(list, n), res), crate::indirect::args_reach(&b.constants));
        }
    })?;
    let all: HashSet<u32> = frame.resources.iter().map(|r| r.id).filter(|r| !host.contains(r)).collect();
    // Slots a root constant may lead to, as `--writers` takes them: their
    // writes count as holding.
    let (mut accesses, firsts) = query::analyse(frame, &all, REACH)?;
    // Within one command, reads before writes: a view that is written and
    // may be read is not held by its own write.
    accesses.sort_by_key(|a| (a.at.key(&firsts), a.write));
    let buffers: HashMap<u32, &wire::Resource> = frame
        .resources
        .iter()
        .filter(|r| r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0)
        .map(|r| (r.id, r))
        .collect();
    let mut held: HashMap<u32, Ranges> = HashMap::new();
    let mut textures: HashSet<u32> = HashSet::new();
    for c in &frame.contents {
        if buffers.contains_key(&c.res) {
            held.entry(c.res).or_default().add((c.first, c.first + c.len));
        } else {
            textures.insert(c.res);
        }
    }
    let mut out = Vec::new();
    for mut a in accesses {
        // A view a constant may lead to: a read only if the shader picks it,
        // but a write there may hold what later reads take.
        if (a.how == How::Reach && !a.write) || (!a.write && stored.contains(&(a.at, a.res))) {
            continue;
        }
        if let (Some(&len), Some((first, end))) = (reach.get(&(a.at, a.res)), a.range) {
            (a.range, a.how) = (Some((first, end.min(first + len))), How::Exact);
        }
        let buffer = buffers.contains_key(&a.res);
        if a.write {
            match (buffer, a.range) {
                // The recorder's first look at a buffer the CPU sees takes
                // the pages a submission reads that are not zero: from the
                // CPU's first write on, what it did not write was zero.
                (true, _) if matches!(a.at, At::Cpu(_)) => {
                    let w = buffers[&a.res].desc.width;
                    held.entry(a.res).or_default().add((0, w));
                }
                (true, Some(r)) => held.entry(a.res).or_default().add(r),
                (true, None) => {
                    let w = buffers[&a.res].desc.width;
                    held.entry(a.res).or_default().add((0, w));
                }
                (false, _) => _ = textures.insert(a.res),
            }
            continue;
        }
        if buffer {
            let range = a.range.unwrap_or((0, buffers[&a.res].desc.width));
            let bytes = held.get(&a.res).map_or_else(|| vec![range], |h| h.outside(range));
            if !bytes.is_empty() {
                out.push(Miss { access: a, bytes });
            }
        } else if !textures.contains(&a.res) {
            out.push(Miss { access: a, bytes: Vec::new() });
        }
    }
    Ok((out, firsts))
}

/// A dispatch of one of our passes that would reach outside its buffers, or
/// (detiling) whose tables the capture does not wholly hold.
#[derive(Debug)]
pub struct Outside {
    /// Which of our passes.
    pub pass: Pass,
    /// Its list (place in the frame) and command.
    pub at: (u32, usize),
    pub submit: usize,
    /// What it reaches outside its buffers: the replay runs it with no groups.
    pub why: Vec<String>,
    /// Table words not in the capture (one the CPU never changed from the
    /// recorder's first look, or one it missed): reported only.
    pub unknown: Vec<String>,
}

/// The capture's bytes of buffers the CPU writes, as they stand when a
/// submission goes to the card: contents at the frame's start, then the
/// CPU's writes up to that submission.
struct Bytes {
    contents: File,
    deltas: File,
    /// Per buffer: (submission, or None for the start; at, len, place in its
    /// file, [`ZERO`] for zeros), in order.
    pieces: HashMap<u32, Vec<(Option<usize>, u64, u64, u64)>>,
}

impl Bytes {
    fn new(folder: &Path, frame: &Frame, of: &HashSet<u32>) -> Result<Bytes> {
        let mut pieces: HashMap<u32, Vec<(Option<usize>, u64, u64, u64)>> = HashMap::new();
        for c in frame.contents.iter().filter(|c| of.contains(&c.res)) {
            pieces.entry(c.res).or_default().push((None, c.first, c.len, c.file));
        }
        for (i, s) in frame.submits.iter().enumerate() {
            for d in s.deltas.iter().filter(|d| of.contains(&d.res)) {
                pieces.entry(d.res).or_default().push((Some(i), d.at, d.len, d.file));
            }
        }
        Ok(Bytes {
            contents: File::open(folder.join("contents.bin"))?,
            deltas: File::open(folder.join("deltas.bin"))?,
            pieces,
        })
    }

    /// The dword at byte `at` of `res` as submission `submit` finds it.
    fn word(&self, res: u32, at: u64, submit: usize) -> Option<u32> {
        let all = self.pieces.get(&res)?;
        let (s, from, _, file) = all
            .iter()
            .rev()
            .find(|(s, from, len, _)| s.is_none_or(|s| s <= submit) && *from <= at && at + 4 <= from + len)?;
        if *file == ZERO {
            return Some(0);
        }
        let f = if s.is_some() { &self.deltas } else { &self.contents };
        let mut b = [0u8; 4];
        f.seek_read(&mut b, file + (at - from)).ok().filter(|&n| n == 4)?;
        Some(u32::from_le_bytes(b))
    }
}

/// Our passes that read and write where their root constants or tables
/// say, each with a check of its own next to its shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Pass {
    /// `crate::detile`: tables read from its input.
    Detiling,
    /// `crate::indirect`: indirect arguments clamped in place.
    Clamp,
    /// `crate::mesh`: mesh dispatch records made into commands.
    MeshRecords,
}

impl Pass {
    /// The root views (parameters) that are words of the host's own, not
    /// title memory: set by the host before the list runs (the clamp's
    /// and the converter's budget, zeroed) or only counted into (the
    /// converter's lost groups).
    /// A capture holds no contents for them, and needs none.
    pub fn host_words(self) -> &'static [u32] {
        match self {
            Pass::Detiling => &[],
            Pass::Clamp => &[2],
            Pass::MeshRecords => &[4, 5],
        }
    }

    /// The root views (parameters) the pass's shader only stores to: no
    /// read of them is (detiling's output).
    pub fn written_only(self) -> &'static [u32] {
        match self {
            Pass::Detiling => &[2],
            Pass::Clamp | Pass::MeshRecords => &[],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Pass::Detiling => "detiling",
            Pass::Clamp => "argument clamp",
            Pass::MeshRecords => "mesh record converter",
        }
    }
}

/// The pipelines of the frame that are our passes: by name, or (a capture
/// made before they were named) by their code.
pub fn ours(frame: &Frame) -> HashMap<u32, Pass> {
    let hash = |c: Option<Vec<u8>>| c.map(|c| *blake3::hash(&c).as_bytes());
    let known = [
        (Pass::Detiling, crate::detile::NAME, hash(crate::detile::code())),
        (Pass::Clamp, super::CLAMP, None),
        (Pass::MeshRecords, crate::mesh::CONVERTER_NAME, hash(crate::mesh::converter_code())),
    ];
    let mut found = HashMap::new();
    for p in &frame.pipelines {
        let by_code = |code: &Option<[u8; 32]>| {
            p.parts.iter().any(|part| match part {
                wire::Part::Code { blob, .. } => frame
                    .codes
                    .get(*blob as usize)
                    .is_some_and(|c| code.is_some_and(|h| h == c.hash)),
                _ => false,
            })
        };
        if let Some((pass, _, _)) = known.iter().find(|(_, name, code)| p.name == *name || by_code(code)) {
            found.insert(p.id, *pass);
        }
    }
    found
}

/// What one of our dispatches had bound: compute root constants (parameter
/// 0) and root views (parameters 1 to 4).
#[derive(Clone, Copy)]
struct Bound {
    constants: [u32; 12],
    views: [Option<(u32, u64)>; 4],
}

impl Bound {
    const NONE: Bound = Bound { constants: [0; 12], views: [None; 4] };
}

/// Each dispatch of our passes in the frame, in order: its submission, list
/// (place in the frame) and command, pass, what it had bound and its groups.
fn dispatches(
    frame: &Frame,
    psos: &HashMap<u32, Pass>,
    each: &mut dyn FnMut(usize, (u32, usize), Pass, &Bound, [u32; 3]),
) -> Result<()> {
    let mut place = 0u32;
    for (i, s) in frame.submits.iter().enumerate() {
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            let here = place;
            place += 1;
            let (mut pso, mut b) = (NONE, Bound::NONE);
            for (n, c) in Cmd::all(&frame.lists[l as usize].commands.0)?.iter().enumerate() {
                match c {
                    Cmd::Pipeline { pso: p } => pso = *p,
                    Cmd::RootSignature { graphics: false, .. } => b = Bound::NONE,
                    Cmd::Constants { graphics: false, param: 0, offset, values } => {
                        for (k, v) in values.iter().enumerate() {
                            if let Some(w) = b.constants.get_mut(*offset as usize + k) {
                                *w = *v;
                            }
                        }
                    }
                    Cmd::RootView { graphics: false, param: p @ 1..=4, va, .. } => {
                        b.views[*p as usize - 1] = match va {
                            Va::At { res, offset } => Some((*res, *offset)),
                            _ => None,
                        };
                    }
                    Cmd::Dispatch { groups } => {
                        if let Some(pass) = psos.get(&pso) {
                            each(i, (here, n), *pass, &b, *groups);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// Every dispatch of our passes in the frame that would read or write
/// outside its buffers or could not be wholly checked, and how many there
/// are in all, by pass.
pub fn outside(folder: &Path, frame: &Frame) -> Result<(Vec<Outside>, BTreeMap<Pass, usize>)> {
    let psos = ours(frame);
    if psos.is_empty() {
        return Ok((Vec::new(), BTreeMap::new()));
    }
    let width: HashMap<u32, u64> = frame.resources.iter().map(|r| (r.id, r.desc.width)).collect();
    let walk = |each: &mut dyn FnMut(usize, (u32, usize), Pass, &Bound, [u32; 3])| dispatches(frame, &psos, each);
    // The detiling inputs first: their table words are read from the capture.
    let mut inputs: HashSet<u32> = HashSet::new();
    walk(&mut |_, _, pass, b, _| {
        if let (Pass::Detiling, Some((res, _))) = (pass, b.views[0]) {
            inputs.insert(res);
        }
    })?;
    let bytes = Bytes::new(&find(folder)?, frame, &inputs)?;
    let (mut out, mut count) = (Vec::new(), BTreeMap::new());
    walk(&mut |submit, at, pass, b, groups| {
        *count.entry(pass).or_default() += 1;
        // The bytes each view reaches, from its address to its buffer's end.
        let reach: Vec<Option<u64>> = b
            .views
            .iter()
            .map(|v| v.map(|(res, offset)| width.get(&res).copied().unwrap_or(0).saturating_sub(offset)))
            .collect();
        let first = |n: usize| reach[..n].iter().copied().collect::<Option<Vec<u64>>>();
        let unbound = || vec!["a root view it uses is not a buffer of the capture: not checked".to_owned()];
        let (why, unknown) = match (pass, b.views[0]) {
            (Pass::Detiling, Some((input, at))) => match first(2) {
                Some(v) => {
                    let mut constants = [0u32; 8];
                    constants.copy_from_slice(&b.constants[..8]);
                    let r = crate::detile::outside(&constants, groups, v[0], v[1], |x| bytes.word(input, at + x, submit));
                    (r.outside, r.unknown)
                }
                None => (Vec::new(), unbound()),
            },
            (Pass::Clamp, _) => match first(2) {
                Some(v) => (crate::indirect::outside(&b.constants, v[0], v[1]), Vec::new()),
                None => (Vec::new(), unbound()),
            },
            // With no count, the count view is the records'.
            (Pass::MeshRecords, _) => match first(4) {
                Some(v) => (crate::mesh::outside(&b.constants, v[0], v[1], v[2], v[3], reach.get(4).copied().flatten()), Vec::new()),
                None => (Vec::new(), unbound()),
            },
            _ => (Vec::new(), unbound()),
        };
        if !why.is_empty() || !unknown.is_empty() {
            out.push(Outside { pass, at, submit, why, unknown });
        }
    })?;
    Ok((out, count))
}

/// Of a capture with `card.bin`: what it puts down to the card that the card
/// cannot have written: in memory it cannot write (an upload heap), after
/// a submission none of whose commands writes (barriers alone), or in pages
/// no command of the submission may write (`card::writable`: by heap
/// memory; work that writes by title address may write anything). Writes
/// of the CPU made while a submission ran (the host's own tables, other
/// title threads), which the look after the submission took for the card's.
/// By submission: the writes.
pub fn cpu_as_card(frame: &Frame, card: &wire::CardWrites) -> Result<Vec<(usize, Vec<Delta>)>> {
    let mut card = card.clone();
    Ok(split_card(&mut card, &CpuOnly::new(frame)?)
        .into_iter()
        .enumerate()
        .filter(|(_, all)| !all.is_empty())
        .collect())
}

/// What decides which of card.bin's writes are the CPU's.
struct CpuOnly {
    upload: HashSet<u32>,
    idle: HashSet<usize>,
    may: super::card::Writable,
    /// Where each resource's bytes lie.
    memory: HashMap<u32, (super::card::Mem, u64, u64)>,
}

impl CpuOnly {
    fn new(frame: &Frame) -> Result<CpuOnly> {
        Ok(CpuOnly {
            upload: upload_buffers(frame),
            idle: idle_submits(frame)?,
            may: super::card::writable(frame)?,
            memory: frame.resources.iter().map(|r| (r.id, super::card::memory_of(r))).collect(),
        })
    }

    /// Of a write card.bin holds after submission `i`: the CPU's parts and
    /// the card's.
    fn split(&self, i: usize, d: Delta) -> (Vec<Delta>, Vec<Delta>) {
        if self.idle.contains(&i) || self.upload.contains(&d.res) {
            return (vec![d], Vec::new());
        }
        let Some(&memory) = self.memory.get(&d.res) else {
            return (Vec::new(), vec![d]);
        };
        by_page(d, |from, to| super::card::may_write_in(&self.may, i, memory, from, to))
    }
}

/// Bytes of a part of card.bin judged at a time.
const CARD_PAGE: u64 = 4 << 10;

/// Splits `d` by 4 KiB page of its resource into the pages no command may
/// write (`may` of a byte range of the resource) and the others.
fn by_page(d: Delta, may: impl Fn(u64, u64) -> bool) -> (Vec<Delta>, Vec<Delta>) {
    let (mut cpu, mut card): (Vec<Delta>, Vec<Delta>) = (Vec::new(), Vec::new());
    let mut at = d.at;
    while at < d.at + d.len {
        let to = ((at / CARD_PAGE + 1) * CARD_PAGE).min(d.at + d.len);
        let side = if may(at, to) { &mut card } else { &mut cpu };
        match side.last_mut() {
            Some(last) if last.at + last.len == at => last.len += to - at,
            _ => side.push(Delta { res: d.res, at, len: to - at, file: d.file + (at - d.at) }),
        }
        at = to;
    }
    (cpu, card)
}

/// The submissions none of whose commands writes memory: no draw, dispatch,
/// copy, clear, resolve or immediate write.
pub fn idle_submits(frame: &Frame) -> Result<HashSet<usize>> {
    let mut out = HashSet::new();
    for (i, s) in frame.submits.iter().enumerate() {
        let mut writes = false;
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            writes |= Cmd::all(&frame.lists[l as usize].commands.0)?.iter().any(Cmd::may_write);
        }
        if !writes && !s.lists.is_empty() {
            out.insert(i);
        }
    }
    Ok(out)
}

/// Moves [`cpu_as_card`] writes from `card` to the CPU's writes of the
/// submission they were seen after, after its own: the tables they fill are
/// of views made for it (live, the submission read them). The bytes moved.
pub fn take_cpu_writes(frame: &mut Frame, card: &mut wire::CardWrites) -> Result<u64> {
    let mut moved = 0;
    let only = CpuOnly::new(frame)?;
    for (i, cpu) in split_card(card, &only).into_iter().enumerate() {
        moved += cpu.iter().map(|d| d.len).sum::<u64>();
        if let Some(s) = frame.submits.get_mut(i) {
            s.deltas.extend(cpu);
        }
    }
    Ok(moved)
}

/// Takes out of `card`, per submission, the writes [`CpuOnly`] calls the
/// CPU's.
fn split_card(card: &mut wire::CardWrites, only: &CpuOnly) -> Vec<Vec<Delta>> {
    card.submits
        .iter_mut()
        .enumerate()
        .map(|(i, all)| {
            let (mut cpu, mut rest) = (Vec::new(), Vec::new());
            for d in std::mem::take(all) {
                let (c, r) = only.split(i, d);
                cpu.extend(c);
                rest.extend(r);
            }
            *all = rest;
            cpu
        })
        .collect()
}

/// The buffers in memory the card cannot write.
pub fn upload_buffers(frame: &Frame) -> HashSet<u32> {
    frame
        .resources
        .iter()
        .filter(|r| matches!(&r.place, Place::Committed { props, .. } if props.kind == D3D12_HEAP_TYPE_UPLOAD.0))
        .map(|r| r.id)
        .collect()
}

/// The report of `--missing`: at most `lines` lines of reads.
/// Committed textures nothing of the frame names: no command, no view in a
/// descriptor heap at the start or written during the frame, no present. A
/// shader reaches a texture only through a view, so none of the frame's
/// work can touch them; the live run need not have had them resident
/// (the host makes big ones resident when a draw first reaches them). With
/// an estimate of their bytes.
pub fn unnamed_textures(frame: &Frame) -> Result<(Vec<u32>, u64)> {
    let mut named: HashSet<u32> = HashSet::new();
    for l in &frame.lists {
        for c in Cmd::all(&l.commands.0)? {
            c.resources(&mut |r| {
                named.insert(r);
            });
        }
    }
    for h in &frame.descriptor_heaps {
        for (_, _, slot) in &h.runs {
            named.insert(slot.res);
            named.insert(slot.counter);
        }
    }
    for s in &frame.submits {
        for (_, _, slot) in &s.views {
            named.insert(slot.res);
            named.insert(slot.counter);
        }
    }
    named.extend(frame.presents.iter().map(|p| p.res));
    let mut bytes = 0;
    let unnamed: Vec<u32> = frame
        .resources
        .iter()
        .filter(|r| {
            r.desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER.0
                && matches!(r.place, wire::Place::Committed { .. })
                && !named.contains(&r.id)
        })
        .inspect(|r| bytes += texture_bytes(&r.desc))
        .map(|r| r.id)
        .collect();
    Ok((unnamed, bytes))
}

/// About the bytes a texture takes: its top level times its layers (or
/// depth), a third more with smaller levels.
pub(super) fn texture_bytes(d: &wire::Desc) -> u64 {
    let (w, h, layers) = (d.width, u64::from(d.height), u64::from(d.depth.max(1)));
    let top = match (super::sim::block(d.format), super::look::texel_bytes(d.format)) {
        (Some((side, block)), _) => w.div_ceil(u64::from(side)) * h.div_ceil(u64::from(side)) * block as u64,
        (None, Some(texel)) => w * h * texel as u64,
        (None, None) => w * h * 4,
    } * layers
        * u64::from(d.samples[0].max(1));
    if d.mips > 1 { top + top / 3 } else { top }
}

pub fn report(folder: &Path, lines: usize, line: &mut dyn FnMut(&str)) -> Result<()> {
    let mut frame = Frame::read(&find(folder)?.join("frame.bin"))?;
    // CPU writes card.bin took for the card's are the CPU's here too.
    let moved = match wire::CardWrites::read(&find(folder)?.join("card.bin"))? {
        Some(mut card) => {
            let moved = cpu_as_card(&frame, &card)?;
            take_cpu_writes(&mut frame, &mut card)?;
            moved
        }
        None => Vec::new(),
    };
    let (unnamed, unnamed_bytes) = unnamed_textures(&frame)?;
    line(&format!(
        "{} committed textures (~{} MB) nothing of the frame names (no command, view or present): a replay does not make them",
        unnamed.len(),
        unnamed_bytes >> 20
    ));
    let (all, firsts) = misses(&frame)?;
    let pipelines: HashMap<u32, &wire::Pipeline> = frame.pipelines.iter().map(|p| (p.id, p)).collect();
    let resources: HashMap<u32, &wire::Resource> = frame.resources.iter().map(|r| (r.id, r)).collect();
    let exact = all.iter().filter(|m| m.access.how == How::Exact).count();
    let far = all.iter().filter(|m| !m.near()).count();
    line(&format!(
        "{} reads name memory the capture does not hold (no contents at the start, no CPU write, no earlier write in the frame): {exact} exact, {} by a view's range missing within {NEAR:#x} bytes of its address, {far} only further on (a root view reaches to its buffer's end: most likely over-estimates)",
        all.len(),
        all.len() - exact - far
    ));
    // By resource: how many reads (near its address first), how many bytes,
    // the first.
    let mut by: BTreeMap<u32, (usize, usize, Ranges, usize)> = BTreeMap::new();
    for (i, m) in all.iter().enumerate() {
        let e = by.entry(m.access.res).or_insert((0, 0, Ranges::default(), i));
        e.0 += usize::from(m.near());
        e.1 += 1;
        for &r in &m.bytes {
            e.2.add(r);
        }
    }
    let mut order: Vec<(&u32, &(usize, usize, Ranges, usize))> = by.iter().collect();
    order.sort_by_key(|(_, (near, n, _, first))| (std::cmp::Reverse((*near, *n)), *first));
    line(&format!("by resource ({}; reads near the address first):", order.len()));
    for (res, (near, n, bytes, first)) in &order {
        let Some(r) = resources.get(res) else { continue };
        let held = if bytes.0.is_empty() {
            String::new()
        } else {
            let total: u64 = bytes.0.iter().map(|(a, b)| b - a).sum();
            format!(", {total:#x} bytes not held: {}", ranges_text(&bytes.0))
        };
        line(&format!(
            "  {}: {n} reads ({near} near), first {}{held}; {}",
            query::called(r),
            query::place(&firsts, all[*first].access.at),
            query::at_start(&frame, **res)
        ));
    }
    // Near reads first: the ones most likely real.
    let (near, further): (Vec<&Miss>, Vec<&Miss>) = all.iter().partition(|m| m.near());
    for (title, reads) in [("reads, in the frame's order", near), ("reads missing only further than a page past the view's address", further)] {
        let first = if reads.len() > lines { format!(" (the first {lines})") } else { String::new() };
        line(&format!("{title} ({}){first}:", reads.len()));
        for m in reads.iter().take(lines) {
            let held = if m.bytes.is_empty() { String::new() } else { format!(" (not held: {})", ranges_text(&m.bytes)) };
            let gap = m.gap().map_or_else(String::new, |g| format!(", +{g:#x} past the view's address"));
            line(&format!(
                "  {} of #{}{held}{gap}",
                query::text(&frame, &pipelines, &firsts, &m.access),
                m.access.res
            ));
        }
    }
    let total: u64 = moved.iter().flat_map(|(_, all)| all).map(|d| d.len).sum();
    line(&format!(
        "CPU writes made while a submission ran, which card.bin puts down to the card (memory the card cannot write; the replay and this report put them in before that submission): {total:#x} bytes in {} submissions",
        moved.len()
    ));
    for (i, all) in &moved {
        let mut by: BTreeMap<u32, u64> = BTreeMap::new();
        for d in all {
            *by.entry(d.res).or_default() += d.len;
        }
        let each: Vec<String> = by
            .iter()
            .map(|(res, n)| format!("{} {n:#x} bytes", resources.get(res).map_or_else(|| format!("#{res}"), |r| query::called(r))))
            .collect();
        line(&format!("  submission {i}: {}", each.join("; ")));
    }
    let (bad, count) = outside(folder, &frame)?;
    let mut psos: Vec<(u32, Pass)> = ours(&frame).into_iter().collect();
    psos.sort_unstable();
    let named: Vec<String> = psos.iter().map(|(id, p)| format!("{id} {}", p.name())).collect();
    let counts: Vec<String> = count.iter().map(|(p, n)| format!("{} {n}", p.name())).collect();
    let reaching = bad.iter().filter(|o| !o.why.is_empty()).count();
    line(&format!(
        "our passes' dispatches (pipelines {}): {}; {reaching} reach outside their buffers (the replay runs these with no groups; --keep-outside: as recorded), {} could not be wholly checked (run as recorded)",
        named.join(", "),
        if counts.is_empty() { "none".to_owned() } else { counts.join(", ") },
        bad.len() - reaching
    ));
    for o in &bad {
        let all: Vec<&String> = o.why.iter().chain(&o.unknown).collect();
        let tag = if o.why.is_empty() { "unchecked" } else { "OUTSIDE" };
        line(&format!(
            "  {}:{} (submission {}, {}) {tag}: {}",
            o.at.0,
            o.at.1,
            o.submit,
            o.pass.name(),
            all.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("; ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes card.bin holds of memory the card cannot write, or of a
    /// submission that writes nothing, leave it, by submission; the card's
    /// own stay.
    #[test]
    fn the_cpu_writes_card_bin_holds_are_taken_out() {
        let d = |res, at| Delta { res, at, len: 4, file: at };
        let mut card = wire::CardWrites { submits: vec![vec![d(1, 0), d(2, 8)], vec![], vec![d(2, 16)]], missed: vec![] };
        let only = |upload, idle| CpuOnly { upload, idle, may: Default::default(), memory: HashMap::new() };
        let cpu = split_card(&mut card, &only(HashSet::from([2]), HashSet::new()));
        assert_eq!(cpu, [vec![d(2, 8)], vec![], vec![d(2, 16)]]);
        assert_eq!(card.submits, [vec![d(1, 0)], vec![], vec![]]);
        // After a submission that writes nothing, all of it is the CPU's.
        let mut card = wire::CardWrites { submits: vec![vec![d(1, 0), d(2, 8)], vec![d(1, 4)]], missed: vec![] };
        let cpu = split_card(&mut card, &only(HashSet::new(), HashSet::from([1])));
        assert_eq!(cpu, [vec![], vec![d(1, 4)]]);
        assert_eq!(card.submits, [vec![d(1, 0), d(2, 8)], vec![]]);
    }

    #[test]
    fn card_writes_split_by_the_pages_a_command_may_write() {
        // Bytes 0x800..0x3800 of a resource; only its second page may be
        // written by a command.
        let d = Delta { res: 7, at: 0x800, len: 0x3000, file: 0x100 };
        let (cpu, card) = by_page(d.clone(), |from, to| from < 0x2000 && 0x1000 < to);
        let part = |at, len| Delta { res: 7, at, len, file: 0x100 + at - 0x800 };
        assert_eq!(card, [part(0x1000, 0x1000)]);
        assert_eq!(cpu, [part(0x800, 0x800), part(0x2000, 0x1800)]);
        // Pages next to each other on one side stay one write.
        let (cpu, card) = by_page(d.clone(), |_, _| false);
        assert_eq!((cpu, card), (vec![d], vec![]));
    }

    #[test]
    fn a_read_missing_far_past_its_view_is_not_near() {
        let read = |how, range, bytes: Vec<(u64, u64)>| Miss {
            access: Access {
                at: At::Cpu(0),
                submit: 0,
                res: 1,
                write: false,
                what: String::new(),
                pso: 0,
                via: String::new(),
                how,
                range,
                parts: query::Parts::ALL,
                slot: None,
            },
            bytes,
        };
        let root = |missing| read(How::Bound, Some((0x10000, 0x800000)), vec![(missing, 0x800000)]);
        assert_eq!(root(0x10010).gap(), Some(0x10));
        assert!(root(0x10010).near());
        assert!(!root(0x10000 + NEAR).near(), "a page past its address");
        assert!(read(How::Exact, Some((0, 4)), vec![(0, 4)]).near());
        assert!(read(How::Bound, None, Vec::new()).near(), "a texture");
    }

    #[test]
    fn ranges_merge_and_say_what_they_lack() {
        let mut r = Ranges::default();
        r.add((0x10, 0x20));
        r.add((0x30, 0x40));
        r.add((0x18, 0x30));
        assert_eq!(r.0, [(0x10, 0x40)]);
        r.add((0x80, 0x90));
        assert_eq!(r.outside((0, 0x100)), [(0, 0x10), (0x40, 0x80), (0x90, 0x100)]);
        assert!(r.outside((0x10, 0x40)).is_empty());
        assert_eq!(r.outside((0x38, 0x88)), [(0x40, 0x80)]);
    }
}
