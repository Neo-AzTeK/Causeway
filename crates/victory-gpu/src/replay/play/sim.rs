//! One command of a frame on its own: `--extract` and `victory sim`
//! (docs/replay.md).
//!
//! `--extract <list>:<command>` plays a capture up to that draw or dispatch
//! and saves a small capture of the same format with the one command in it:
//! the pipeline and root signature, the bound descriptors and root arguments,
//! the contents of exactly the resources (subresources, byte ranges) the
//! command can read or write as they were just before it, and in `sim.bin`
//! and `expected.bin` what it wrote. `victory sim` makes only those
//! resources, runs the command (on the card or on WARP, with the recorded
//! shader or another one) and says how each output differs from the recorded
//! one.

use std::collections::BTreeSet;

use super::look::{texel, texel_bytes};
use super::query::{self, Access, How};
use super::wire::Wire as _;
use super::*;

/// What to extract.
#[derive(Clone, Debug)]
pub struct Extract {
    /// The command: the list's place in the frame and its number in the list.
    pub at: (u32, usize),
    /// Where the one-command capture goes.
    pub folder: PathBuf,
    /// Slots after a root constant that is a place in the heap that count as
    /// reachable by it (as `--reach`).
    pub reach: u32,
    /// The most bytes of contents the capture may hold.
    pub most: u64,
    /// Keep buffers whole, not the ranges their views name: a shader may read
    /// beyond its view (the title's own memory is one big buffer).
    pub whole: bool,
    /// More resources to keep whole, with all their views in the heaps (a
    /// shader that picks views by numbers it reads may use any of them).
    pub also: Vec<u32>,
    /// Keep also what the commands before it in its list wrote (copies, clears,
    /// resolves): they are most likely what it is for.
    pub locals: bool,
    /// The heap views its shaders were measured to pick
    /// ([`Player::picked`], a run of its own with shaders that mark every
    /// read), taken instead of those within `reach` of a root constant.
    pub picked: Option<super::picked::Picked>,
}

/// How a simulation is judged.
#[derive(Clone, Debug)]
pub struct Check {
    /// Also read back every input after loading and say which differ from the
    /// saved ones (a load that went wrong).
    pub inputs: bool,
    /// The greatest difference of a value (a channel, a 32-bit word that
    /// holds a number) that counts as equal, relative to its size (at least
    /// 1).
    pub tolerance: f64,
    /// How many of the first different places are listed for each output.
    /// Compare with `baseline.bin` (what the recorded program made on this
    /// machine, see `make_baseline`) in place of the recorded outputs: the
    /// replay that recorded them is not repeatable where atomics order work.
    pub baseline: bool,
    /// After the run, save what the outputs hold as the baseline.
    pub make_baseline: bool,
    pub show: usize,
    /// Runs after the checked one, timed on the card: a lone command's
    /// first run waits for the card to clock up, and the wall clock around
    /// one submission counts its sending.
    pub repeat: u32,
}

impl Default for Check {
    fn default() -> Self {
        Check { inputs: false, tolerance: 0.0, show: 8, baseline: false, make_baseline: false, repeat: 0 }
    }
}

/// What a command reads or writes of one resource.
#[derive(Clone, Debug, PartialEq)]
enum Items {
    /// Byte ranges, sorted, not touching.
    Bytes(Vec<(u64, u64)>),
    /// Subresources.
    Subs(BTreeSet<u32>),
}

impl Items {
    fn bytes(&self) -> u64 {
        match self {
            Items::Bytes(r) => r.iter().map(|r| r.1 - r.0).sum(),
            Items::Subs(_) => 0,
        }
    }
}

/// Merges ranges that overlap or touch.
fn merged(mut all: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    all.retain(|r| r.1 > r.0);
    all.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for r in all {
        match out.last_mut() {
            Some(last) if r.0 <= last.1 => last.1 = last.1.max(r.1),
            _ => out.push(r),
        }
    }
    out
}

/// What a command needs: found from the capture alone.
struct Plan {
    submit: usize,
    /// The commands the one-command capture runs: what was bound, then the
    /// command.
    commands: Vec<Cmd>,
    pso: u32,
    /// Resources it names.
    keep: BTreeSet<u32>,
    /// The heap slots whose views name them.
    slots: BTreeSet<(u32, u32)>,
    /// Resources kept with all their views.
    extras: BTreeSet<u32>,
    /// What of them it reads or writes (what it may write is read too:
    /// unwritten parts keep what they held).
    reads: BTreeMap<u32, Items>,
    writes: BTreeMap<u32, Items>,
    /// Texture states at the command.
    states: HashMap<u32, Vec<u32>>,
    notes: Vec<String>,
    what: String,
    /// Accesses that only a shader that picks the view makes.
    reach: usize,
    /// Every access, as a line.
    lines: Vec<String>,
}

/// A command's key among the commands that set state: a later one with the
/// same key replaces it.
fn setter(c: &Cmd) -> Option<String> {
    Some(match c {
        Cmd::Pipeline { .. } => "pso".into(),
        Cmd::RootSignature { graphics, .. } => format!("rs|{graphics}"),
        Cmd::Heaps { .. } => "heaps".into(),
        Cmd::Table { graphics, param, .. } | Cmd::RootView { graphics, param, .. } => {
            format!("bind|{graphics}|{param}|view")
        }
        Cmd::Constants { graphics, param, offset, values } => {
            format!("bind|{graphics}|{param}|const|{offset}|{}", values.len())
        }
        Cmd::Topology { .. } => "topology".into(),
        Cmd::Viewports { .. } => "viewports".into(),
        Cmd::Scissors { .. } => "scissors".into(),
        Cmd::BlendFactor { .. } => "blend".into(),
        Cmd::StencilRef { .. } => "stencil".into(),
        Cmd::DepthBounds { .. } => "bounds".into(),
        Cmd::Targets { .. } => "targets".into(),
        Cmd::IndexBuffer { .. } => "index".into(),
        Cmd::VertexBuffers { start, count, .. } => format!("vertex|{start}|{count}"),
        _ => return None,
    })
}

/// The commands that set state before command `n` of a list, as they stand
/// there (a root signature drops what was bound for it, later settings
/// replace earlier), in their order.
fn state_before(cmds: &[Cmd], n: usize) -> Vec<Cmd> {
    let mut kept: Vec<(String, Cmd)> = Vec::new();
    for c in &cmds[..n] {
        let Some(key) = setter(c) else { continue };
        match c {
            Cmd::RootSignature { graphics, .. } => {
                let prefix = format!("bind|{graphics}|");
                kept.retain(|(k, _)| !k.starts_with(&prefix));
            }
            Cmd::Table { graphics, param, .. } | Cmd::RootView { graphics, param, .. } => {
                // A view or table at a parameter replaces what constants set there.
                let prefix = format!("bind|{graphics}|{param}|");
                kept.retain(|(k, _)| !k.starts_with(&prefix));
            }
            _ => {}
        }
        kept.retain(|(k, _)| *k != key);
        kept.push((key, c.clone()));
    }
    kept.into_iter().map(|(_, c)| c).collect()
}

/// Whether the slot `at` of heap `heap` is kept: a sampler, or a view that the
/// command names.
fn wanted_slot(heap: u32, at: u32, s: &Slot, p: &Plan) -> bool {
    s.kind == slot::SAMPLER
        || (s.res != NONE && p.keep.contains(&s.res) && (p.slots.contains(&(heap, at)) || p.extras.contains(&s.res)))
}

fn is_buffer(r: &wire::Resource) -> bool {
    r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0
}

/// What command `at` needs, from the capture alone.
fn plan(frame: &Frame, at: (u32, usize), x: &Extract, picked: Option<&super::picked::Picked>) -> Result<Plan> {
    let mut place = 0u32;
    let mut found = None;
    'all: for (i, s) in frame.submits.iter().enumerate() {
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            if place == at.0 {
                found = Some((i, l as usize));
                break 'all;
            }
            place += 1;
        }
    }
    let Some((submit, list)) = found else {
        bail!("--extract {}:{}: the frame has no list {}", at.0, at.1, at.0);
    };
    let cmds = Cmd::all(&frame.lists[list].commands.0)?;
    let Some(target) = cmds.get(at.1) else {
        bail!("--extract {}:{}: list {} has {} commands", at.0, at.1, at.0, cmds.len());
    };
    if !target.runs_shaders() {
        bail!("--extract {}:{}: that is {target:?}, not a draw or dispatch", at.0, at.1);
    }
    let before = state_before(&cmds, at.1);
    let pso = before
        .iter()
        .rev()
        .find_map(|c| if let Cmd::Pipeline { pso } = c { Some(*pso) } else { None })
        .context("no pipeline is set before the command")?;
    let resources: HashMap<u32, &wire::Resource> = frame.resources.iter().map(|r| (r.id, r)).collect();
    let all: HashSet<u32> = resources.keys().copied().collect();
    let (accesses, _) = query::analyse_with(frame, &all, x.reach, Some(at), picked)?;
    let mut notes = Vec::new();
    let mut keep: BTreeSet<u32> = BTreeSet::new();
    let mut reads: BTreeMap<u32, Vec<&Access>> = BTreeMap::new();
    let mut writes: BTreeMap<u32, Vec<&Access>> = BTreeMap::new();
    for a in &accesses {
        keep.insert(a.res);
        reads.entry(a.res).or_default().push(a);
        if a.write {
            writes.entry(a.res).or_default().push(a);
        }
    }
    let lines: Vec<String> = accesses
        .iter()
        .map(|a| {
            let tag = match a.how {
                How::Exact => "",
                How::Bound => " [view's range only]",
                How::Reach => " [only if the shader picks it]",
                How::Picked => " [picked, measured]",
            };
            let range = a.range.map_or(String::new(), |r| format!(" bytes {:#x}..{:#x}", r.0, r.1));
            format!("{} #{} {}{range}{tag}", if a.write { "writes" } else { "reads" }, a.res, a.via)
        })
        .collect();
    let slots: BTreeSet<(u32, u32)> = accesses.iter().filter_map(|a| a.slot).collect();
    let reach_count = accesses.iter().filter(|a| a.how == How::Reach).count();
    // The views the command renders to are made from their slots.
    let mut targets: Vec<Slot> = Vec::new();
    for c in &before {
        if let Cmd::Targets { colors, depth } = c {
            targets = colors.iter().chain(depth).copied().collect();
        }
    }
    let items = |of: &BTreeMap<u32, Vec<&Access>>| -> BTreeMap<u32, Items> {
        of.iter()
            .filter_map(|(&id, list)| {
                let r = resources.get(&id)?;
                Some((
                    id,
                    if is_buffer(r) {
                        let whole = (0, r.desc.width);
                        Items::Bytes(merged(
                            list.iter()
                                .map(|a| {
                                    let (from, to) = a.range.unwrap_or(whole);
                                    (from.min(whole.1), to.min(whole.1))
                                })
                                .collect(),
                        ))
                    } else {
                        let subs = gpu::subresources(&r.desc);
                        let mips = u32::from(r.desc.mips.max(1));
                        Items::Subs(
                            (0..subs)
                                .filter(|&s| list.iter().any(|a| a.parts.holds(s, mips)))
                                .collect(),
                        )
                    },
                ))
            })
            .collect()
    };
    let mut reads = items(&reads);
    let writes = items(&writes);
    if x.whole {
        for (id, i) in reads.iter_mut() {
            if let (Items::Bytes(r), Some(res)) = (i, resources.get(id)) {
                *r = vec![(0, res.desc.width)];
            }
        }
    }
    // Resources kept whole with all their views: asked for, and what the commands
    // before it in its list wrote.
    let mut extras: BTreeSet<u32> = x.also.iter().copied().collect();
    if x.locals {
        for c in &cmds[..at.1] {
            match c {
                Cmd::CopyBuffer { dst, .. } | Cmd::CopyResource { dst, .. } | Cmd::Resolve { dst, .. } | Cmd::ResolveRegion { dst, .. } => _ = extras.insert(*dst),
                Cmd::CopyTexture { dst: Loc::Sub { res, .. } | Loc::Placed { res, .. }, .. } => _ = extras.insert(*res),
                Cmd::ClearTarget { view, .. } | Cmd::ClearDepth { view, .. } | Cmd::ClearUav { view, .. } => _ = extras.insert(view.res),
                _ => {}
            }
        }
    }
    extras.retain(|id| resources.get(id).is_some_and(|r| !is_buffer(r) || r.desc.width <= 256 << 20));
    for id in &extras {
        let Some(r) = resources.get(id) else { continue };
        keep.insert(*id);
        reads.insert(*id, if is_buffer(r) { Items::Bytes(vec![(0, r.desc.width)]) } else { Items::Subs((0..gpu::subresources(&r.desc)).collect()) });
    }
    for s in &targets {
        if s.res != NONE && resources.contains_key(&s.res) {
            keep.insert(s.res);
            if let Some(r) = resources.get(&s.res)
                && !is_buffer(r)
                && !reads.contains_key(&s.res)
            {
                // A target the pipeline does not write: its view is still made.
                reads.insert(s.res, Items::Subs(BTreeSet::from([0])));
                notes.push(format!("target #{} is bound but not written by the pipeline's state", s.res));
            }
        }
    }
    // Resources that are not made again hold nothing.
    keep.retain(|id| resources.contains_key(id));
    // Texture states at the command.
    let mut states = States::default();
    for r in frame.resources.iter().filter(|r| !is_buffer(r) && keep.contains(&r.id)) {
        let decays = r.desc.flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0 != 0;
        let (subs, first) = (gpu::subresources(&r.desc), r.state.first().copied().unwrap_or(COMMON));
        states.add(r.id, subs, first, decays);
        if r.state.len() > 1 {
            for (i, s) in r.state.iter().enumerate() {
                states.change(&states::Change { res: r.id, sub: i as u32, after: *s, promoted: false, alias: false });
            }
        }
    }
    let mut seen = 0u32;
    'walk: for s in &frame.submits {
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            let cmds = Cmd::all(&frame.lists[l as usize].commands.0)?;
            let upto = if seen == at.0 { at.1 } else { cmds.len() };
            for c in &cmds[..upto] {
                let mut changes = Vec::new();
                states::changes(c, &mut changes);
                changes.iter().filter(|ch| keep.contains(&ch.res)).for_each(|ch| states.change(ch));
            }
            if seen == at.0 {
                break 'walk;
            }
            seen += 1;
        }
        states.decay();
    }
    let states: HashMap<u32, Vec<u32>> = keep.iter().filter_map(|id| Some((*id, states.get(*id)?))).collect();
    let mut commands = before;
    commands.push(target.clone());
    let pipeline = frame.pipelines.iter().find(|p| p.id == pso).map_or("?", |p| p.name.as_str());
    let what = format!("{}:{} {target:?} pso {pso} {pipeline}", at.0, at.1);
    Ok(Plan {
        submit,
        commands,
        pso,
        keep,
        extras,
        slots,
        reads,
        writes,
        states,
        notes,
        what,
        reach: reach_count,
        lines,
    })
}

/// The heap slots as they stand when submission `submit` goes to the card:
/// the views `keep` wants, of the heaps `heaps`, in runs.
fn heaps_at(
    frame: &Frame,
    heaps: &BTreeSet<u32>,
    submit: usize,
    p: &Plan,
) -> Vec<wire::DescriptorHeap> {
    let mut out = Vec::new();
    for h in frame.descriptor_heaps.iter().filter(|h| heaps.contains(&h.id)) {
        let mut slots: BTreeMap<u32, Slot> = BTreeMap::new();
        for (first, n, s) in &h.runs {
            for i in 0..*n {
                if wanted_slot(h.id, first + i, s, p) {
                    slots.insert(first + i, *s);
                }
            }
        }
        for s in frame.submits.iter().take(submit + 1) {
            for (heap, at, v) in &s.views {
                if *heap != h.id {
                    continue;
                }
                if wanted_slot(h.id, *at, v, p) {
                    slots.insert(*at, *v);
                } else {
                    slots.remove(at);
                }
            }
        }
        let mut runs: Vec<(u32, u32, Slot)> = Vec::new();
        for (at, s) in slots {
            match runs.last_mut() {
                Some((first, n, last)) if *first + *n == at && *last == s => *n += 1,
                _ => runs.push((at, 1, s)),
            }
        }
        out.push(wire::DescriptorHeap { id: h.id, kind: h.kind, count: h.count, flags: h.flags, runs });
    }
    out
}

/// The frame of a one-command capture, without contents and with the shader
/// blobs still numbered as in the capture it comes from; and those numbers.
fn reduced(frame: &Frame, p: &Plan) -> Result<(Frame, Vec<u32>)> {
    let heap_props: HashMap<u32, &wire::Heap> = frame.heaps.iter().map(|h| (h.id, h)).collect();
    let mut resources = Vec::new();
    for r in frame.resources.iter().filter(|r| p.keep.contains(&r.id)) {
        let mut r = r.clone();
        if let Place::Placed { heap, .. } = r.place {
            let h = heap_props.get(&heap).with_context(|| format!("resource {}: heap {heap} is not in the capture", r.id))?;
            r.place = Place::Committed { props: h.props.clone(), flags: 0 };
        }
        r.idle = false;
        r.late = false;
        if let Some(s) = p.states.get(&r.id) {
            r.state = s.clone();
        }
        resources.push(r);
    }
    let mut roots_wanted: BTreeSet<u32> = BTreeSet::new();
    let mut heaps_wanted: BTreeSet<u32> = BTreeSet::new();
    let mut signatures = Vec::new();
    for c in &p.commands {
        match c {
            Cmd::RootSignature { root, .. } => _ = roots_wanted.insert(*root),
            Cmd::Heaps { heaps } => heaps_wanted.extend(heaps),
            Cmd::Table { heap, .. } => _ = heaps_wanted.insert(*heap),
            Cmd::Indirect { signature, .. } => {
                if let Some(s) = frame.signatures.iter().find(|s| s.id == *signature) {
                    roots_wanted.insert(s.root);
                    signatures.push(s.clone());
                }
            }
            _ => {}
        }
    }
    let Some(pipeline) = frame.pipelines.iter().find(|x| x.id == p.pso) else {
        bail!("the pipeline {} is not in the capture", p.pso);
    };
    let mut blobs = Vec::new();
    let mut parts = Vec::new();
    for part in &pipeline.parts {
        match part {
            wire::Part::Root { root } => {
                roots_wanted.insert(*root);
                parts.push(part.clone());
            }
            wire::Part::Code { kind, blob } => {
                let n = blobs.iter().position(|b| b == blob).unwrap_or_else(|| {
                    blobs.push(*blob);
                    blobs.len() - 1
                });
                parts.push(wire::Part::Code { kind: *kind, blob: n as u32 });
            }
            other => parts.push(other.clone()),
        }
    }
    let codes: Vec<wire::Code> = blobs
        .iter()
        .map(|b| frame.codes.get(*b as usize).cloned().with_context(|| format!("shader blob {b}")))
        .collect::<Result<_>>()?;
    let mut notes = frame.notes.clone();
    notes.push(format!("one command of a capture: {}", p.what));
    notes.extend(p.notes.iter().cloned());
    notes.extend(p.commands.iter().map(|c| format!("command: {c:?}")));
    let one = Frame {
        adapter: frame.adapter.clone(),
        vendor: frame.vendor,
        device: frame.device,
        notes,
        heaps: Vec::new(),
        resources,
        roots: frame.roots.iter().filter(|(id, _)| roots_wanted.contains(id)).cloned().collect(),
        codes,
        pipelines: vec![wire::Pipeline { id: pipeline.id, parts, name: pipeline.name.clone() }],
        signatures,
        descriptor_heaps: heaps_at(frame, &heaps_wanted, p.submit, p),
        query_heaps: Vec::new(),
        lists: vec![wire::List { kind: 0, commands: wire::Blob(p.commands.iter().fold(Vec::new(), |mut out, c| {
            c.put(&mut out);
            out
        })) }],
        submits: vec![wire::Submit { frame: 0, lists: vec![0], deltas: Vec::new(), views: Vec::new() }],
        contents: Vec::new(),
        presents: Vec::new(),
    };
    Ok((one, blobs))
}

/// The heaps the command binds, as lines.
fn frame_heaps(frame: &Frame, p: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    for c in &p.commands {
        if let Cmd::Heaps { heaps } = c {
            for id in heaps {
                if let Some(h) = frame.descriptor_heaps.iter().find(|h| h.id == *id) {
                    out.push(format!("heap {} kind {} count {} flags {:#x}", h.id, h.kind, h.count, h.flags));
                }
            }
        }
    }
    out
}

/// What was read: where it lies in the file it is written to.
struct Taken {
    res: u32,
    first: u64,
    len: u64,
    bytes: Vec<u8>,
}

/// Writes pieces one after the other, zeros as such.
struct Pieces {
    file: File,
    at: u64,
}

impl Pieces {
    fn new(path: &Path) -> Result<Pieces> {
        Ok(Pieces { file: File::create(path)?, at: 0 })
    }

    fn add(&mut self, t: &Taken, count: u32) -> Result<Content> {
        use std::io::Write as _;
        let file = if t.bytes.iter().all(|&b| b == 0) {
            ZERO
        } else {
            self.file.write_all(&t.bytes)?;
            self.at += t.bytes.len() as u64;
            self.at - t.bytes.len() as u64
        };
        Ok(Content { res: t.res, first: t.first, count, len: t.len, file })
    }
}

impl Player {
    /// The bytes of a range of a buffer, as it is now.
    fn read_range(&mut self, id: u32, from: u64, len: u64) -> Result<Option<Vec<u8>>> {
        let Some(o) = self.objects.get(&id) else {
            return Ok(None);
        };
        let res = o.res.clone();
        let (back, data) = gpu::buffer(&self.device, D3D12_HEAP_TYPE_READBACK, len, D3D12_RESOURCE_FLAG_NONE)?;
        self.worker.run(|list| {
            // SAFETY: an open list; live buffers.
            unsafe { list.CopyBufferRegion(&back, 0, &res, from, len) }
        })?;
        // SAFETY: the buffer's mapping; the copy into it has run.
        Ok(Some(unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec()))
    }

    /// What the resources hold now, of the parts `of` names.
    fn read_parts(&mut self, of: &BTreeMap<u32, Items>) -> Result<Vec<Taken>> {
        let mut out = Vec::new();
        for (&id, items) in of {
            if !self.objects.contains_key(&id) {
                continue;
            }
            match items {
                Items::Bytes(ranges) => {
                    for &(from, to) in ranges {
                        if let Some(bytes) = self.read_range(id, from, to - from)? {
                            out.push(Taken { res: id, first: from, len: to - from, bytes });
                        }
                    }
                }
                Items::Subs(subs) => {
                    let multisampled = self
                        .objects
                        .get(&id)
                        .is_some_and(|o| self.frame.resources[o.index].desc.samples[0] > 1);
                    if multisampled {
                        continue;
                    }
                    for &sub in subs {
                        if let Some(bytes) = self.contents_of(id, sub)? {
                            out.push(Taken { res: id, first: u64::from(sub), len: bytes.len() as u64, bytes });
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// The options of a run that ends at command `at` (`before`: just
    /// before it).
    fn run_to(&mut self, o: &Options, at: (u32, usize), before: bool) -> Result<()> {
        let until = if !before {
            at
        } else if at.1 > 0 {
            (at.0, at.1 - 1)
        } else if at.0 > 0 {
            (at.0 - 1, usize::MAX - 1)
        } else {
            bail!("the first command of the first list: nothing runs before it");
        };
        let o = Options { until: Some(until), loops: 1, compare: false, restore: true, ..o.clone() };
        let mut made = self.prepare(&o)?;
        self.once(&o, &mut made)?;
        Ok(())
    }

    /// What of the saved inputs the resources do not hold after loading.
    fn check_inputs(&mut self, folder: &Path) -> Result<Vec<String>> {
        let file = File::open(folder.join("contents.bin"))?;
        let all = self.frame.contents.clone();
        let mut out = Vec::new();
        let mut bad = 0;
        for c in &all {
            let Some(at) = self.objects.get(&c.res).map(|o| o.index) else { continue };
            let r = self.frame.resources[at].clone();
            let mut saved = vec![0u8; c.len as usize];
            if c.file != ZERO {
                read_at(&file, &mut saved, c.file)?;
            }
            let held = if is_buffer(&r) {
                self.read_range(c.res, c.first, c.len)?
            } else {
                self.contents_of(c.res, c.first as u32)?
            };
            if held.as_deref() != Some(&saved[..]) {
                bad += 1;
                if out.len() < 10 {
                    out.push(format!("input #{} '{}' {:#x} is not as saved after loading", c.res, r.name, c.first));
                }
            }
        }
        out.push(format!("inputs checked: {} of {} are not as saved", bad, all.len()));
        Ok(out)
    }

    /// Saves one command as a capture of its own.
    pub fn extract(&mut self, o: &Options, x: &Extract, say: &mut dyn FnMut(String)) -> Result<()> {
        let began = Instant::now();
        if let Some(slots) = x.picked.as_ref().and_then(|p| p.get(&x.at)) {
            say(format!("--picked: its shaders took {} heap slots", slots.len()));
        }
        let p = plan(&self.frame, x.at, x, x.picked.as_ref())?;
        say(p.what.clone());
        let bytes: u64 = p.reads.values().map(Items::bytes).sum();
        let subs: usize = p.reads.values().map(|i| if let Items::Subs(s) = i { s.len() } else { 0 }).sum();
        say(format!(
            "it names {} resources: {} subresources of textures and {} bytes of buffers to keep, {} written; {} accesses only if the shader picks the view",
            p.keep.len(),
            subs,
            bytes,
            p.writes.len(),
            p.reach
        ));
        let mut size = bytes;
        for (id, items) in &p.reads {
            if let (Items::Subs(s), Some(r)) = (items, self.frame.resources.iter().find(|r| r.id == *id)) {
                let (_, total) = gpu::footprints(&self.device, &gpu::to_desc(&r.desc), 0, 1);
                size += total * s.len() as u64;
            }
        }
        if size > x.most {
            let mut big: Vec<(u64, u32)> = p.reads.iter().map(|(id, i)| (i.bytes(), *id)).collect();
            big.sort_unstable_by(|a, b| b.cmp(a));
            bail!(
                "its inputs are about {} MB, more than the {} MB allowed; the largest buffers: {:?}",
                size >> 20,
                x.most >> 20,
                &big[..big.len().min(5)]
            );
        }
        // The card up to the command: the inputs.
        self.run_to(o, x.at, true)?;
        let mut before = self.read_parts(&p.reads)?;
        let named = |id: u32| {
            self.frame.resources.iter().find(|r| r.id == id).map_or(String::new(), |r| format!("#{id} '{}'", r.name))
        };
        let mut inputs = Vec::new();
        for t in &before {
            let zero = if t.bytes.iter().all(|&b| b == 0) { ", all zero" } else { "" };
            let what = if matches!(p.reads.get(&t.res), Some(Items::Bytes(_))) { "bytes from" } else { "subresource" };
            inputs.push(format!("input {} {what} {:#x}: {} bytes{zero}", named(t.res), t.first, t.len));
        }
        // Through the command: what it wrote.
        self.run_to(o, x.at, false)?;
        let after = self.read_parts(&p.writes)?;
        // Inputs it only reads must be what they were (a replay differs from
        // itself where places are given out by atomics).
        let pure: BTreeMap<u32, Items> = p
            .reads
            .iter()
            .filter(|(id, _)| !p.writes.contains_key(id))
            .map(|(id, i)| (*id, i.clone()))
            .collect();
        let again = self.read_parts(&pure)?;
        let moved_ones: Vec<String> = again
            .iter()
            .filter(|t| !before.iter().any(|b| b.res == t.res && b.first == t.first && b.bytes == t.bytes))
            .map(|t| format!("#{} from {:#x}", t.res, t.first))
            .collect();
        let moved = moved_ones.len();
        // The outputs belong to the second run: its pure inputs replace the first run's.
        for t in &again {
            if let Some(b) = before.iter_mut().find(|b| b.res == t.res && b.first == t.first) {
                b.bytes.clone_from(&t.bytes);
            }
        }
        let (mut frame, blobs) = reduced(&self.frame, &p)?;
        std::fs::create_dir_all(&x.folder)?;
        let mut contents = Pieces::new(&x.folder.join("contents.bin"))?;
        for t in &before {
            let count = u32::from(!matches!(p.reads.get(&t.res), Some(Items::Bytes(_))));
            frame.contents.push(contents.add(t, count)?);
        }
        let mut expected = Pieces::new(&x.folder.join("expected.bin"))?;
        let mut outputs = Vec::new();
        for t in &after {
            let count = u32::from(!matches!(p.writes.get(&t.res), Some(Items::Bytes(_))));
            outputs.push(expected.add(t, count)?);
        }
        // The shaders, in a file of their own.
        let from = File::open(self.folder.join("shaders.bin"))?;
        let mut shaders = Pieces::new(&x.folder.join("shaders.bin"))?;
        for (code, _) in frame.codes.iter_mut().zip(&blobs) {
            let mut bytes = vec![0; code.len as usize];
            read_at(&from, &mut bytes, code.at)?;
            let at = shaders.at;
            shaders.add(&Taken { res: 0, first: 0, len: code.len, bytes }, 0)?;
            // (An all-zero shader is not a shader: the bytes are written anyway.)
            code.at = at;
        }
        File::create(x.folder.join("deltas.bin"))?;
        // The console containers of its shaders, where the capture has them:
        // `--values` translates them again and finds them here, not in the
        // title's files.
        let kept = self.folder.with_file_name("containers");
        for pipeline in &frame.pipelines {
            for part in &pipeline.parts {
                if let wire::Part::Code { blob, .. } = part
                    && let Some(hash) = title_hash(pipeline, *blob)
                    && let Ok(bytes) = std::fs::read(kept.join(format!("{hash}.cdxil")))
                {
                    std::fs::create_dir_all(x.folder.join("containers"))?;
                    std::fs::write(x.folder.join("containers").join(format!("{hash}.cdxil")), bytes)?;
                }
            }
        }
        let mut notes = frame.notes.clone();
        notes.extend(inputs.iter().cloned());
        notes.extend(p.lines.iter().map(|l| format!("access: {l}")));
        if moved > 0 {
            notes.push(format!(
                "{moved} of the inputs the command only reads were not the same after the run through it (the replay is not deterministic there, places given out by atomics): the saved ones are those of the run through, the outputs belong to them"
            ));
            notes.push(format!("not the same: {}", moved_ones.iter().take(20).cloned().collect::<Vec<_>>().join(", ")));
        }
        frame.notes = notes.clone();
        frame.write(&x.folder.join("frame.bin"))?;
        std::fs::write(x.folder.join("notes.txt"), notes.join("\n"))?;
        wire::Sim {
            what: p.what.clone(),
            source: self.folder.display().to_string(),
            pso: p.pso,
            outputs: outputs.clone(),
        }
        .write(&x.folder.join("sim.bin"))?;
        let of = |n: &str| std::fs::metadata(x.folder.join(n)).map_or(0, |m| m.len());
        inputs.iter().for_each(|l| say(l.clone()));
        for c in p.commands.iter().filter_map(|c| if let Cmd::RootSignature { root, .. } = c { Some(*root) } else { None }) {
            if let Some((_, b)) = self.frame.roots.iter().find(|r| r.0 == c) {
                say(format!("root signature {c}: {:?}", query::root_params(&b.0)));
            }
        }
        for h in &frame_heaps(&self.frame, &p) {
            say(h.clone());
        }
        p.lines.iter().take(60).for_each(|l| say(format!("access: {l}")));
        say(format!(
            "saved to {}: frame.bin {} KB, contents.bin {} KB, expected.bin {} KB, shaders.bin {} KB; {} inputs, {} outputs ({:.1} s)",
            x.folder.display(),
            of("frame.bin") >> 10,
            of("contents.bin") >> 10,
            of("expected.bin") >> 10,
            of("shaders.bin") >> 10,
            before.len(),
            outputs.len(),
            began.elapsed().as_secs_f64()
        ));
        if moved > 0 {
            say(format!("{moved} inputs differ between the two runs (see notes.txt)"));
        }
        Ok(())
    }
}

/// How one output differs from the recorded one.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub what: String,
    /// Of what: texels or bytes.
    pub unit: &'static str,
    pub total: u64,
    pub differ: u64,
    pub greatest: f64,
    pub psnr: Option<f64>,
    /// The first places that differ, with both values.
    pub first: Vec<String>,
    /// Where the difference is greatest.
    pub worst: Option<String>,
}

impl Outcome {
    pub fn line(&self) -> String {
        let psnr = self.psnr.map_or(String::new(), |p| {
            if p.is_infinite() { ", PSNR inf".to_owned() } else { format!(", PSNR {p:.1} dB") }
        });
        format!(
            "{}: {} of {} {} differ, greatest difference {:.6}{psnr}",
            self.what, self.differ, self.total, self.unit, self.greatest
        )
    }
}

/// Whether two numbers are equal within `tolerance` of the larger size (at
/// least 1); a number and another that is not one are not.
fn near(a: f32, b: f32, tolerance: f64) -> bool {
    if a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()) {
        return true;
    }
    if !a.is_finite() || !b.is_finite() {
        return false;
    }
    let (a, b) = (f64::from(a), f64::from(b));
    (a - b).abs() <= tolerance * a.abs().max(b.abs()).max(1.0)
}

/// Bytes per block and texels per block side of the block formats.
pub(super) fn block(format: i32) -> Option<(u32, usize)> {
    Some(match format {
        70..=72 | 79..=81 => (4, 8),
        73..=78 | 82..=84 | 94..=99 => (4, 16),
        _ => return None,
    })
}

/// A texture's subresource (`f`: its layout) as recorded and as it came out.
fn compare_texture(
    what: String,
    format: i32,
    f: &D3D12_SUBRESOURCE_FOOTPRINT,
    expected: &[u8],
    got: &[u8],
    c: &Check,
) -> Outcome {
    let (w, h, d, pitch) = (f.Width as usize, f.Height as usize, f.Depth as usize, f.RowPitch as usize);
    let mut out = Outcome { what, unit: "texels", ..Default::default() };
    let rows = h * d;
    let (texel_size, row_bytes, unit) = match (texel_bytes(format), block(format)) {
        (Some(b), _) => (b, w * b, "texels"),
        (None, Some((side, bytes))) => (bytes, (w.div_ceil(side as usize)) * bytes, "blocks"),
        _ => (1, pitch, "bytes"),
    };
    let rows = if unit == "blocks" { h.div_ceil(4) * d } else { rows };
    out.unit = unit;
    out.total = (rows * (row_bytes / texel_size)) as u64;
    let numeric = texel_bytes(format).is_some();
    let (mut sum, mut peak) = (0f64, 1f64);
    for y in 0..rows {
        let at = y * pitch;
        let (Some(a), Some(b)) = (expected.get(at..at + row_bytes), got.get(at..at + row_bytes)) else {
            out.differ += (row_bytes / texel_size) as u64;
            continue;
        };
        if a == b {
            continue;
        }
        for (x, (ta, tb)) in a.chunks_exact(texel_size).zip(b.chunks_exact(texel_size)).enumerate() {
            if ta == tb {
                continue;
            }
            let (diff, worst) = if numeric {
                let (va, vb) = (texel(format, ta), texel(format, tb));
                let mut worst = 0f64;
                let mut bad = false;
                for k in 0..4 {
                    let (x, y) = (f64::from(va[k]), f64::from(vb[k]));
                    peak = peak.max(x.abs().min(1e30));
                    if !near(va[k], vb[k], c.tolerance) {
                        bad = true;
                    }
                    let e = if x.is_nan() && y.is_nan() { 0.0 } else { (x - y).abs() };
                    let e = if e.is_nan() { f64::INFINITY } else { e };
                    worst = worst.max(e);
                    sum += if e.is_finite() { e * e } else { 1e60 };
                }
                (bad, worst)
            } else {
                let worst = ta.iter().zip(tb).map(|(p, q)| f64::from(p.abs_diff(*q))).fold(0f64, f64::max);
                sum += worst * worst;
                (true, worst)
            };
            if worst > out.greatest || out.worst.is_none() {
                let (px, py, pz) = (x, y % h.max(1), y / h.max(1));
                let show = |t: &[u8]| {
                    if numeric { format!("{:.6?}", texel(format, t)) } else { format!("{t:02x?}") }
                };
                out.worst = Some(format!("({px},{py},{pz}) expected {} got {}", show(ta), show(tb)));
            }
            out.greatest = out.greatest.max(worst);
            if diff {
                out.differ += 1;
                if out.first.len() < c.show {
                    let (px, py, pz) = (x, y % h.max(1), y / h.max(1));
                    let show = |t: &[u8]| {
                        if numeric { format!("{:.6?}", texel(format, t)) } else { format!("{t:02x?}") }
                    };
                    out.first.push(format!("({px},{py},{pz}) expected {} got {}", show(ta), show(tb)));
                }
            }
        }
    }
    if numeric {
        let n = (out.total * 4).max(1) as f64;
        out.psnr = Some(if sum == 0.0 { f64::INFINITY } else { 10.0 * (peak * peak / (sum / n)).log10() });
    }
    out
}

/// A range of a buffer as recorded and as it came out.
fn compare_bytes(what: String, from: u64, expected: &[u8], got: &[u8], c: &Check) -> Outcome {
    let mut out = Outcome { what, unit: "bytes", total: expected.len() as u64, ..Default::default() };
    let mut words = 0u64;
    let n = expected.len().min(got.len());
    let mut at = 0;
    while at + 4 <= n {
        let (a, b) = (&expected[at..at + 4], &got[at..at + 4]);
        if a != b {
            let (wa, wb) = (u32::from_le_bytes([a[0], a[1], a[2], a[3]]), u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            // A word that holds a (normal) number is equal to one within the tolerance.
            let normal = |w: u32| (1..255).contains(&(w >> 23 & 255));
            let same = c.tolerance > 0.0 && normal(wa) && normal(wb) && near(f32::from_bits(wa), f32::from_bits(wb), c.tolerance);
            if !same {
                words += 1;
                out.differ += a.iter().zip(b).filter(|(p, q)| p != q).count() as u64;
                out.greatest = out.greatest.max(a.iter().zip(b).map(|(p, q)| f64::from(p.abs_diff(*q))).fold(0f64, f64::max));
                if out.first.len() < c.show {
                    let number = |w: u32| if normal(w) { format!(" ({})", f32::from_bits(w)) } else { String::new() };
                    out.first.push(format!(
                        "byte {:#x}: expected {wa:#010x}{} got {wb:#010x}{}",
                        from + at as u64,
                        number(wa),
                        number(wb)
                    ));
                }
            }
        }
        at += 4;
    }
    for i in at..n {
        if expected[i] != got[i] {
            out.differ += 1;
            out.greatest = out.greatest.max(f64::from(expected[i].abs_diff(got[i])));
        }
    }
    out.differ += expected.len().abs_diff(got.len()) as u64;
    if words > 0 {
        out.what = format!("{} ({words} words)", out.what);
    }
    out
}

/// A simulation's outcome.
#[derive(Clone, Debug, Default)]
pub struct Simulated {
    pub what: String,
    pub outputs: Vec<Outcome>,
    pub notes: Vec<String>,
    /// How long the command took to run, including the wait for it (ms).
    pub run_ms: f64,
    /// The card's own time of each run (ms, timestamps around its list):
    /// the checked run, then the repeats ([`Check::repeat`]).
    pub card_ms: Vec<f64>,
    pub load_s: f64,
}

impl Simulated {
    /// Whether every output is as recorded (within the tolerance).
    pub fn same(&self) -> bool {
        self.outputs.iter().all(|o| o.differ == 0)
    }

    pub fn text(&self) -> String {
        let mut out = format!("{}\n", self.what);
        for n in &self.notes {
            out.push_str(&format!("  note: {n}\n"));
        }
        for o in &self.outputs {
            out.push_str(&format!("{} {}\n", if o.differ == 0 { "  same:" } else { "  DIFFERENT:" }, o.line()));
            for f in &o.first {
                out.push_str(&format!("      {f}\n"));
            }
            if let Some(w) = &o.worst {
                out.push_str(&format!("      greatest difference at {w}\n"));
            }
        }
        out.push_str(&format!(
            "{} outputs, {} differ; loaded in {:.1} s, the command ran in {:.2} ms\n",
            self.outputs.len(),
            self.outputs.iter().filter(|o| o.differ > 0).count(),
            self.load_s,
            self.run_ms
        ));
        if let [first, rest @ ..] = &self.card_ms[..] {
            out.push_str(&format!("  on the card: {first:.3} ms"));
            if !rest.is_empty() {
                let mut sorted = rest.to_vec();
                sorted.sort_by(f64::total_cmp);
                out.push_str(&format!(
                    "; {} runs after it: median {:.3} ms, fastest {:.3} ms",
                    sorted.len(),
                    sorted[sorted.len() / 2],
                    sorted[0]
                ));
            }
            out.push('\n');
        }
        out
    }
}

/// Runs the one command of a one-command capture and compares what it wrote
/// with the recorded outputs.
pub fn simulate(folder: &Path, o: &Options, c: &Check) -> Result<Simulated> {
    let began = Instant::now();
    let sim = wire::Sim::read(&folder.join(if c.baseline { "baseline-sim.bin" } else { "sim.bin" }))
        .with_context(|| format!("{}: not a one-command capture (victory replay --extract makes one)", folder.display()))?;
    let o = Options { loops: 1, compare: false, ..o.clone() };
    let mut player = Player::load(folder, &o)?;
    let load_s = began.elapsed().as_secs_f64();
    let mut report = Simulated { what: sim.what.clone(), load_s, ..Default::default() };
    if c.inputs {
        report.notes.extend(player.check_inputs(folder)?);
    }
    let mut made = player.prepare(&o)?;
    let started = Instant::now();
    player.once(&o, &mut made)?;
    let run_ms = started.elapsed().as_secs_f64() * 1e3;
    let messages = player.info.as_ref().map(debug_messages).unwrap_or_default();
    let file = File::open(folder.join(if c.baseline { "baseline.bin" } else { "expected.bin" }))?;
    let mut made_out = if c.make_baseline { Some((Pieces::new(&folder.join("baseline.bin"))?, Vec::new())) } else { None };
    report.run_ms = run_ms;
    report.notes.extend(messages);
    report.notes.extend(player.notes.iter().filter(|n| !n.starts_with("recorder:") && !n.starts_with("loaded in")).cloned());
    if let Some(dir) = &o.shaders {
        report.notes.push(format!("shaders from {} where it has them", dir.display()));
    }
    for out in &sim.outputs {
        let Some(at) = player.objects.get(&out.res).map(|x| x.index) else {
            report.outputs.push(Outcome {
                what: format!("#{}: not made", out.res),
                unit: "bytes",
                total: out.len,
                differ: out.len,
                ..Default::default()
            });
            continue;
        };
        let r = player.frame.resources[at].clone();
        let mut expected = vec![0u8; out.len as usize];
        if out.file != ZERO {
            read_at(&file, &mut expected, out.file)?;
        }
        let name = format!("#{} '{}'", r.id, r.name);
        let outcome = if is_buffer(&r) {
            let got = player.read_range(r.id, out.first, out.len)?.unwrap_or_default();
            if let Some((p, outs)) = made_out.as_mut() {
                let mut bytes = got.clone();
                bytes.resize(out.len as usize, 0);
                outs.push(p.add(&Taken { res: r.id, first: out.first, len: out.len, bytes }, out.count)?);
            }
            compare_bytes(format!("{name} bytes {:#x}..{:#x}", out.first, out.first + out.len), out.first, &expected, &got, c)
        } else {
            let sub = out.first as u32;
            let got = player.contents_of(r.id, sub)?.unwrap_or_default();
            if let Some((p, outs)) = made_out.as_mut() {
                let mut bytes = got.clone();
                bytes.resize(out.len as usize, 0);
                outs.push(p.add(&Taken { res: r.id, first: out.first, len: out.len, bytes }, out.count)?);
            }
            let (f, _) = gpu::footprints(&player.device, &gpu::to_desc(&r.desc), sub, 1);
            let f = f[0].Footprint;
            let format = if matches!(f.Format.0, 39 | 53 | 60) { f.Format.0 } else { r.desc.format };
            compare_texture(format!("{name} {}x{} f{format} subresource {sub}", f.Width, f.Height), format, &f, &expected, &got, c)
        };
        report.outputs.push(outcome);
    }
    if let Some((_, outs)) = made_out {
        wire::Sim { outputs: outs, ..sim.clone() }.write(&folder.join("baseline-sim.bin"))?;
        report.notes.push("baseline saved: baseline.bin, baseline-sim.bin".into());
    }
    for _ in 0..c.repeat {
        player.once(&o, &mut made)?;
    }
    report.card_ms = made.1.frame_ms.clone();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pso() -> Cmd {
        Cmd::Pipeline { pso: 1 }
    }

    #[test]
    fn the_state_before_a_command_is_what_stands() {
        let cmds = vec![
            Cmd::Heaps { heaps: vec![1] },
            Cmd::RootSignature { graphics: false, root: 5 },
            pso(),
            Cmd::Constants { graphics: false, param: 0, offset: 0, values: vec![1, 2] },
            Cmd::Table { graphics: false, param: 2, heap: 1, slot: 4 },
            Cmd::Barriers { all: vec![] },
            // Replaced by the next one.
            Cmd::Constants { graphics: false, param: 0, offset: 0, values: vec![3, 4] },
            Cmd::Dispatch { groups: [1, 1, 1] },
        ];
        let kept = state_before(&cmds, 7);
        assert_eq!(kept.len(), 5, "{kept:?}");
        assert!(matches!(&kept[4], Cmd::Constants { values, .. } if values == &[3, 4]));
        // A root signature drops what was bound with the one before; one of
        // the other kind does not.
        let cmds = vec![
            Cmd::RootSignature { graphics: false, root: 5 },
            Cmd::Table { graphics: false, param: 0, heap: 1, slot: 0 },
            Cmd::Table { graphics: true, param: 0, heap: 1, slot: 0 },
            Cmd::RootSignature { graphics: false, root: 6 },
            Cmd::Dispatch { groups: [1, 1, 1] },
        ];
        let kept = state_before(&cmds, 4);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(matches!(kept[0], Cmd::Table { graphics: true, .. }));
        assert!(matches!(kept[1], Cmd::RootSignature { root: 6, .. }));
    }

    #[test]
    fn ranges_are_merged() {
        assert_eq!(merged(vec![(8, 16), (0, 4), (4, 6), (20, 20), (12, 30)]), vec![(0, 6), (8, 30)]);
    }

    #[test]
    fn numbers_are_near_by_size() {
        assert!(near(1.0, 1.0004, 1e-3));
        assert!(!near(1.0, 1.01, 1e-3));
        assert!(near(1000.0, 1000.5, 1e-3));
        assert!(near(f32::NAN, f32::NAN, 0.0));
        assert!(!near(f32::INFINITY, 1.0, 1.0));
    }

    #[test]
    fn bytes_are_compared_as_words() {
        let c = Check::default();
        let a: Vec<u8> = (0..16u32).flat_map(|i| i.to_le_bytes()).collect();
        let mut b = a.clone();
        b[8] = 9;
        let out = compare_bytes("x".into(), 0x100, &a, &b, &c);
        assert_eq!((out.differ, out.total), (1, 64));
        assert!(out.first[0].contains("byte 0x108"), "{:?}", out.first);
        assert_eq!(compare_bytes("x".into(), 0, &a, &a, &c).differ, 0);
        // Numbers that are close are the same with a tolerance, integers never.
        let f = |v: f32| v.to_le_bytes().to_vec();
        let tol = Check { tolerance: 1e-3, show: 4, ..Check::default() };
        assert_eq!(compare_bytes("f".into(), 0, &f(1.0), &f(1.0001), &tol).differ, 0);
        assert!(compare_bytes("f".into(), 0, &f(1.0), &f(1.0001), &c).differ > 0);
        assert_eq!(compare_bytes("i".into(), 0, &1u32.to_le_bytes(), &2u32.to_le_bytes(), &tol).differ, 1);
    }

    #[test]
    fn textures_are_compared_by_texel() {
        let f = D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT(28), Width: 2, Height: 2, Depth: 1, RowPitch: 256 };
        let mut a = vec![0u8; 512];
        a[0..4].copy_from_slice(&[10, 20, 30, 255]);
        let mut b = a.clone();
        let c = Check::default();
        let same = compare_texture("t".into(), 28, &f, &a, &b, &c);
        assert_eq!((same.differ, same.total), (0, 4));
        assert_eq!(same.psnr, Some(f64::INFINITY));
        b[256 + 4] = 255;
        let out = compare_texture("t".into(), 28, &f, &a, &b, &c);
        assert_eq!(out.differ, 1);
        assert!(out.first[0].starts_with("(1,1,0)"), "{:?}", out.first);
        assert!(out.psnr.is_some_and(|p| p.is_finite() && p < 40.0));
        // The padding between rows is not looked at.
        b[256 + 4] = 0;
        b[100] = 7;
        assert_eq!(compare_texture("t".into(), 28, &f, &a, &b, &c).differ, 0);
    }
}
