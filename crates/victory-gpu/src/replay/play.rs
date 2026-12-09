//! The replayer: makes a captured frame's objects again, puts their
//! contents back, and runs the frame as often as asked, with its time on
//! the card and experiments on it (`super::edit`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use super::edit::{self, Clamp, RESULTS};
use crate::pipeline::host::COUNTED;
use super::gpu::{self, Seen, Worker};
use super::snap::read_sub;
use super::tweak::{self, Tweaks};
use super::states::{
    self, COMMON, COPY_DEST, COPY_SOURCE, DEPTH_WRITE, RENDER_TARGET, RESOLVE_DEST, States,
    UNORDERED_ACCESS,
};
use super::wire::{
    self, ALL, Barrier, Cmd, Content, Delta, Frame, Loc, MISSING, NONE, Place, Slot, Va, ZERO, slot,
};

mod card;
mod compare;
pub mod diverge;
pub mod look;
mod merge;
pub mod missing;
pub mod picked;
pub mod values;
pub mod pixel;
pub mod query;
mod rebase;
mod restored;
pub mod sim;
mod upcopies;

/// The name of the argument clamp's pipeline, by which its passes are
/// recognised.
pub const CLAMP: &str = "victory: argument clamp";
/// The name of the pipeline that compares and hashes card buffers.
pub const COMPARE: &str = "victory: card compare";
/// The name of the batched card compare/hash pipeline.
pub const COMPARE_BATCH: &str = "victory: card compare batch";

/// An upload buffer contents come back through.
const STAGING: u64 = 256 << 20;

/// Where buffers the CPU saw lie in a replay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Buffers {
    /// Where they lay.
    #[default]
    AsRecorded,
    /// All in the card's memory.
    Card,
    /// All in the PC's memory, the card's own buffers too.
    Pc,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub loops: u32,
    /// Put back, before each run, what the run before changed.
    pub restore: bool,
    /// Time every command, not only lists.
    pub detailed: bool,
    /// Shaders listed.
    pub top: usize,
    /// Where the picture goes (default: `replay.png` in the capture).
    pub image: Option<PathBuf>,
    pub buffers: Buffers,
    /// Of those, only the ones all of these match ([`chosen`]).
    pub only_buffers: Vec<String>,
    pub no_barriers: bool,
    pub merge_barriers: bool,
    pub skip_clamps: bool,
    pub skip_hash_passes: bool,
    pub one_submit: bool,
    /// Copies of what the CPU wrote leave alone what the card wrote in this
    /// run (`merge`), in a capture whose deltas hold the card's results too
    /// (one without `card.bin`).
    pub merge: bool,
    /// A full wait after every command that works.
    pub wait_all: bool,
    /// Each list sent on its own, and waited for.
    pub wait_lists: bool,
    /// Milliseconds the sender waits after each submission, as a title does
    /// that prepares the next one meanwhile: the card stands idle.
    pub pace: f64,
    /// A present to a small window after each loop, for frame capture tools.
    pub present: bool,
    /// Run only these lists (by their place in the frame).
    pub only: Option<(u32, u32)>,
    /// The last command that runs (list, command); after it only barriers.
    pub until: Option<(u32, usize)>,
    /// Skip what runs a pipeline whose name or shader hash has one of
    /// these in it.
    pub skip_shaders: Vec<String>,
    /// These submissions (by number) run their barriers alone: what they draw,
    /// dispatch or copy is left out.
    pub skip_submissions: Vec<u32>,
    /// Shaders taken from this folder where it has them: `<hash>.dxil`, by
    /// the hash the runtime names the title's shader by (ours: by their own).
    pub shaders: Option<PathBuf>,
    /// With `compare`: the folder the shaders of the second are from.
    pub shaders_b: Option<PathBuf>,
    /// Every root signature gets the read-marks bitmap's root view where it
    /// lacks one, and the bitmap is bound there as each is set: for shaders
    /// translated to mark all their heap reads (`--picked`, `--values`).
    pub marks: bool,
    /// Run the frame unchanged first, and compare.
    pub compare: bool,
    /// The debug layer, if it is installed.
    pub debug: bool,
    /// The system's breadcrumbs after every command, as
    /// `VICTORY_D3D12_DRED=light` has them.
    pub breadcrumbs: bool,
    /// Pipeline state, root signatures and sampler descriptors changed where
    /// they are made (`--pso`, `--root`, `--sampler`).
    pub tweaks: Tweaks,
    /// With `compare`: what each texture the frame writes holds after each
    /// run, as a difference.
    pub diff_targets: bool,
    /// Root arguments set for some draws or dispatches alone (`--arg`).
    pub args: Vec<edit::ArgEdit>,
    /// The software adapter (WARP) instead of the card.
    pub warp: bool,
    /// Our passes' dispatches that would reach outside their buffers
    /// ([`missing::outside`]) run as recorded, not with no groups.
    pub keep_outside: bool,
    /// Also the committed textures nothing of the frame names
    /// ([`missing::unnamed_textures`]); by default they are not made.
    pub all_resources: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            loops: 5,
            restore: true,
            detailed: false,
            top: 20,
            image: None,
            buffers: Buffers::AsRecorded,
            only_buffers: Vec::new(),
            no_barriers: false,
            merge_barriers: false,
            skip_clamps: false,
            skip_hash_passes: false,
            one_submit: false,
            merge: true,
            wait_all: false,
            wait_lists: false,
            pace: 0.0,
            present: false,
            only: None,
            until: None,
            skip_shaders: Vec::new(),
            skip_submissions: Vec::new(),
            shaders: None,
            shaders_b: None,
            marks: false,
            compare: false,
            debug: false,
            breadcrumbs: false,
            tweaks: Tweaks::default(),
            diff_targets: false,
            args: Vec::new(),
            warp: false,
            keep_outside: false,
            all_resources: false,
        }
    }
}

impl Options {
    /// Whether the frame is played otherwise than recorded (experiments).
    pub fn edited(&self) -> bool {
        self.no_barriers
            || self.merge_barriers
            || self.skip_clamps
            || self.skip_hash_passes
            || self.one_submit
            || self.wait_all
            || self.wait_lists
            || self.only.is_some()
            || !self.skip_shaders.is_empty()
            || !self.skip_submissions.is_empty()
            || !self.tweaks.is_empty()
            || !self.args.is_empty()
    }

    /// The same without the experiments.
    fn plain(&self) -> Options {
        Options {
            no_barriers: false,
            merge_barriers: false,
            skip_clamps: false,
            skip_hash_passes: false,
            one_submit: false,
            wait_all: false,
            wait_lists: false,
            only: None,
            skip_shaders: Vec::new(),
            skip_submissions: Vec::new(),
            tweaks: Tweaks::default(),
            args: Vec::new(),
            ..self.clone()
        }
    }
}

/// Upper bounds (microseconds) of [`Report::spread`]'s bands: which part of
/// the card's time is many short commands, which a few long ones.
const SPREAD: [f64; 7] = [5.0, 10.0, 20.0, 50.0, 200.0, 1000.0, f64::INFINITY];

/// A small window each loop is presented to (`Options::present`): frame
/// capture tools (Nsight Graphics, PIX) cut frames at presents, and the
/// replay has none of its own.
struct Presenter(IDXGISwapChain1);

impl Presenter {
    fn new(queue: &ID3D12CommandQueue) -> Result<Presenter> {
        const SIDE: u32 = 256;
        let hwnd = crate::host::window(SIDE, SIDE).context("a window to present to")?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: SIDE,
            Height: SIDE,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        // SAFETY: a factory, and a swap chain on our queue for our window.
        let chain = unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            factory.CreateSwapChainForHwnd(queue, hwnd, &desc, None, None)?
        };
        Ok(Presenter(chain))
    }

    fn present(&self) {
        // SAFETY: our swap chain; its buffers are never drawn to.
        let _ = unsafe { self.0.Present(0, DXGI_PRESENT(0)) };
    }
}

/// How a run went.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// Per loop: from the first list's start to the last one's end, in ms.
    pub frame_ms: Vec<f64>,
    /// Per loop: how long the lists of submissions ran.
    pub busy_ms: Vec<f64>,
    /// Per loop: copies of ours that stand for what the CPU wrote.
    pub delta_ms: Vec<f64>,
    /// Of the last loop, by submission: lists, ms.
    pub submits: Vec<(usize, f64)>,
    /// With detailed timing: ms (median of the loops) and count by category.
    pub categories: Vec<(String, f64, u32)>,
    /// With detailed timing: ms, count and name of the costliest pipelines.
    pub shaders: Vec<(f64, u32, String)>,
    /// With detailed timing, of the last loop: commands by their own time
    /// ([`SPREAD`] bounds), as ms and count in each.
    pub spread: Vec<(f64, u32)>,
    /// Against the presented picture: dB (infinite: the same), and whether
    /// its bytes are the same.
    pub picture: Option<(f64, bool)>,
    /// Of each loop's picture: dB against the presented one, and its hash.
    pub pictures: Vec<(f64, String)>,
    /// Things to know: from the capture and the replay.
    pub notes: Vec<String>,
}

impl Report {
    pub fn median_ms(&self) -> f64 {
        median(&self.frame_ms)
    }

    /// The report as text.
    pub fn text(&self, what: &str) -> String {
        let mut t = String::new();
        let ms = |v: &[f64]| {
            v.iter()
                .map(|x| format!("{x:.2}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let _ = writeln!(
            t,
            "{what}: {:.2} ms on the card (median of {})",
            self.median_ms(),
            self.frame_ms.len()
        );
        let _ = writeln!(t, "  loops, ms: {}", ms(&self.frame_ms));
        let (busy, delta) = (median(&self.busy_ms), median(&self.delta_ms));
        let idle = (self.median_ms() - busy - delta).max(0.0);
        let _ = writeln!(
            t,
            "  submissions busy {busy:.2} ms, copies standing for CPU writes {delta:.2} ms, between submissions {idle:.2} ms"
        );
        let _ = writeln!(t, "  by submission (lists: ms): {}", {
            self.submits
                .iter()
                .enumerate()
                .map(|(i, (n, ms))| format!("{i} ({n}): {ms:.2}"))
                .collect::<Vec<_>>()
                .join(", ")
        });
        if !self.categories.is_empty() {
            let _ = writeln!(t, "  by kind of command, ms (commands):");
            for (name, ms, n) in &self.categories {
                let _ = writeln!(t, "    {ms:8.2}  {n:6}  {name}");
            }
        }
        if !self.spread.is_empty() {
            let _ = writeln!(t, "  commands by their own time, ms (commands):");
            let mut low = 0.0;
            for (&high, &(ms, n)) in SPREAD.iter().zip(&self.spread) {
                let _ = writeln!(t, "    {low:>6} to {high:<6} us: {ms:8.2}  {n:6}");
                low = high;
            }
        }
        if !self.shaders.is_empty() {
            let _ = writeln!(t, "  costliest pipelines, ms (commands):");
            for (ms, n, name) in &self.shaders {
                let _ = writeln!(t, "    {ms:8.2}  {n:6}  {name}");
            }
        }
        match self.picture {
            Some((_, true)) => _ = writeln!(t, "  picture: the same bytes as presented"),
            Some((db, false)) => {
                _ = writeln!(
                    t,
                    "  picture: differs from the presented one, PSNR {db:.1} dB"
                )
            }
            None => {}
        }
        if self.pictures.len() > 1 {
            let all: Vec<String> = self
                .pictures
                .iter()
                .map(|(db, hash)| format!("{db:.1} dB {}", &hash[..8]))
                .collect();
            let kinds: HashSet<&String> = self.pictures.iter().map(|p| &p.1).collect();
            let _ = writeln!(
                t,
                "  pictures of the loops: {} different: {}",
                kinds.len(),
                all.join(", ")
            );
        }
        for n in &self.notes {
            let _ = writeln!(t, "  note: {n}");
        }
        t
    }
}

/// Whether `--only-buffers` means a buffer: all of `only` match it.
/// `name=<text in its name>`, `min=<bytes>`, `max=<bytes>`,
/// `seen=<how the CPU saw it>`, `id=<a>..<b>`, `written` (the recorded card
/// wrote it: `written` holds those); with `!` in front: that does not.
fn chosen(r: &wire::Resource, only: &[String], written: &HashSet<u32>) -> bool {
    only.iter().all(|f| {
        let (no, f) = match f.strip_prefix('!') {
            Some(f) => (true, f),
            None => (false, f.as_str()),
        };
        let (key, value) = match f {
            "written" => ("written", ""),
            f => f.split_once('=').unwrap_or(("name", f)),
        };
        let number = value.parse().unwrap_or(0u64);
        let is = match key {
            "min" => r.desc.width >= number,
            "max" => r.desc.width <= number,
            "seen" => {
                matches!(&r.place, Place::Committed { props, .. } if format!("{:?}", gpu::seen(props)).eq_ignore_ascii_case(value))
            }
            "written" => written.contains(&r.id),
            "id" => value.split_once("..").is_some_and(|(a, b)| {
                (a.parse().unwrap_or(0)..b.parse().unwrap_or(u32::MAX)).contains(&r.id)
            }),
            _ => r.name.contains(value),
        };
        is != no
    })
}

/// A heap's flags for the replay: one only buffers are placed in says so,
/// whatever it was made with. A heap opened over existing memory names no
/// kind, and on resource heap tier 1 a heap that may hold all kinds is
/// refused; holding only buffers is allowed on every tier.
fn heap_flags(flags: i32, buffers_only: bool) -> i32 {
    let kinds = D3D12_HEAP_FLAG_DENY_BUFFERS.0
        | D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES.0
        | D3D12_HEAP_FLAG_DENY_NON_RT_DS_TEXTURES.0;
    if buffers_only && flags & kinds == 0 {
        flags | D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES.0 | D3D12_HEAP_FLAG_DENY_NON_RT_DS_TEXTURES.0
    } else {
        flags
    }
}

/// The CPU's writes of each submission, split into those that stand at the
/// frame's start (the first submission's, and, in memory the card cannot
/// write (`upload`), those whose pages no other submission writes) and,
/// for each submission, the rest.
///
/// A write of a page that other submissions write too comes at its own
/// time (a pooled upload buffer the host gives to one texture's detiling,
/// then to another's): put in early, a later texture's tables stood under
/// an earlier one's (whose writes, exact to the word, leave out what did
/// not change), or stayed in a run not restored first (`--no-restore`),
/// and the detiling read past the buffer's end and hung the card.
fn split_deltas(per_submit: Vec<Vec<Delta>>, upload: &HashSet<u32>) -> (Vec<Delta>, Vec<Vec<Delta>>) {
    fn pages(d: &Delta) -> impl Iterator<Item = (u32, u64)> + use<> {
        let res = d.res;
        (d.at / 4096..(d.at + d.len).div_ceil(4096)).map(move |p| (res, p))
    }
    // The first and last submission that write each page of such memory.
    let mut writers: HashMap<(u32, u64), (usize, usize)> = HashMap::new();
    for (i, all) in per_submit.iter().enumerate() {
        for d in all.iter().filter(|d| upload.contains(&d.res)) {
            for p in pages(d) {
                writers.entry(p).and_modify(|w| w.1 = i).or_insert((i, i));
            }
        }
    }
    let mut all = per_submit.into_iter().enumerate();
    let mut first = all.next().map(|(_, d)| d).unwrap_or_default();
    let mut rest: Vec<Vec<Delta>> = vec![Vec::new()];
    for (i, deltas) in all {
        let (early, late): (Vec<Delta>, Vec<Delta>) = deltas.into_iter().partition(|d| {
            upload.contains(&d.res) && pages(d).all(|p| writers.get(&p) == Some(&(i, i)))
        });
        first.extend(early);
        rest.push(late);
    }
    (first, rest)
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

/// The folder of a capture: `folder`, or the last `capture-<n>` in it that
/// is complete.
pub fn find(folder: &Path) -> Result<PathBuf> {
    if folder.join("frame.bin").exists() {
        return Ok(folder.to_owned());
    }
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in std::fs::read_dir(folder)
        .with_context(|| format!("{}", folder.display()))?
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(n) = name.strip_prefix("capture-").and_then(|n| n.parse().ok()) else {
            continue;
        };
        if entry.path().join("frame.bin").exists() && best.as_ref().is_none_or(|b| b.0 < n) {
            best = Some((n, entry.path()));
        }
    }
    best.map(|b| b.1)
        .ok_or_else(|| anyhow!("no capture (frame.bin) in {}", folder.display()))
}

/// The stage and hash by which the runtime names each of the title's shaders
/// in a capture.
pub fn title_shaders(folder: &Path) -> Result<std::collections::BTreeSet<(String, String)>> {
    let frame = Frame::read(&find(folder)?.join("frame.bin"))?;
    let mut all = std::collections::BTreeSet::new();
    for p in &frame.pipelines {
        for part in &p.parts {
            if let wire::Part::Code { blob, .. } = part
                && let Some(hash) = title_hash(p, *blob)
            {
                let at = p.name.find(hash).unwrap_or(0);
                let stage = p.name[..at].trim_end().rsplit(['[', ' ']).next().unwrap_or("");
                all.insert((stage.to_owned(), hash.to_owned()));
            }
        }
    }
    Ok(all)
}

/// The most compute root-constant dwords (offset plus count) set before a
/// dispatch of each pipeline, by pipeline: what the dispatch's program
/// reads (the runtime sets a program's whole user data before its
/// dispatches).
fn constants_reach(frame: &Frame) -> Result<HashMap<u32, u32>> {
    let mut lists = Vec::new();
    for l in &frame.lists {
        lists.push(Cmd::all(&l.commands.0)?);
    }
    Ok(reach_of(lists.iter().map(Vec::as_slice)))
}

/// [`constants_reach`] over lists of commands: a dispatch takes the reach
/// of the constants set since the dispatch before it in its list (none set:
/// it adds nothing).
fn reach_of<'a>(lists: impl Iterator<Item = &'a [Cmd]>) -> HashMap<u32, u32> {
    let mut reach = HashMap::new();
    for cmds in lists {
        let (mut bound, mut set) = (None, 0u32);
        for c in cmds {
            match c {
                Cmd::Pipeline { pso } => bound = Some(*pso),
                Cmd::Constants { graphics: false, offset, values, .. } => {
                    set = set.max(offset + values.len() as u32);
                }
                Cmd::Dispatch { .. } | Cmd::Indirect { .. } => {
                    if let Some(pso) = bound.filter(|_| set > 0) {
                        let r = reach.entry(pso).or_insert(0);
                        *r = set.max(*r);
                    }
                    set = 0;
                }
                _ => {}
            }
        }
    }
    reach
}

/// The hash by which the runtime names the title's shader that code blob
/// `blob` of pipeline `p` is the translation of.
fn title_hash(p: &wire::Pipeline, blob: u32) -> Option<&str> {
    let kind = p.parts.iter().find_map(|part| match part {
        wire::Part::Code { kind, blob: b } if *b == blob => Some(*kind),
        _ => None,
    })?;
    let stage = match D3D12_PIPELINE_STATE_SUBOBJECT_TYPE(kind) {
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS => "vertex ",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS => "pixel ",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS => "mesh ",
        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CS => "compute ",
        _ => return None,
    };
    let at = p.name.find(stage)? + stage.len();
    p.name.get(at..at + 16)
}

/// Writes the DXIL of the pipelines whose name has `text` in it to `shaders`
/// in the capture, and the pipelines' descriptions; what was written.
pub fn dump(folder: &Path, text: &str) -> Result<Vec<String>> {
    let folder = find(folder)?;
    let frame = Frame::read(&folder.join("frame.bin"))?;
    let file = File::open(folder.join("shaders.bin"))?;
    let to = folder.join("shaders");
    std::fs::create_dir_all(&to)?;
    let mut out = Vec::new();
    for p in frame.pipelines.iter().filter(|p| p.name.contains(text)) {
        let mut line = format!("pipeline {} {}:", p.id, p.name);
        for part in &p.parts {
            match part {
                wire::Part::Code { kind, blob } => {
                    let c = &frame.codes[*blob as usize];
                    let mut bytes = vec![0; c.len as usize];
                    read_at(&file, &mut bytes, c.at)?;
                    let name: String = c.hash[..8].iter().map(|b| format!("{b:02x}")).collect();
                    std::fs::write(to.join(format!("{name}.dxil")), bytes)?;
                    let _ = write!(line, " {kind}={name}.dxil");
                }
                wire::Part::Root { root } => {
                    if let Some((_, blob)) = frame.roots.iter().find(|r| r.0 == *root) {
                        std::fs::write(to.join(format!("root-{root}.bin")), &blob.0)?;
                    }
                    let _ = write!(line, " root-{root}.bin");
                }
                other => {
                    let _ = write!(line, " {other:?}");
                }
            }
        }
        out.push(line);
    }
    Ok(out)
}

/// Writes, one line each, the commands of lists (by their place in the
/// frame), and before them the frame's buffers: `--listing`.
pub fn listing(folder: &Path, lists: (u32, u32), line: &mut dyn FnMut(&str)) -> Result<()> {
    let frame = Frame::read(&find(folder)?.join("frame.bin"))?;
    let pipelines: HashMap<u32, &str> =
        frame.pipelines.iter().map(|p| (p.id, p.name.as_str())).collect();
    for r in &frame.resources {
        if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
            let place = match &r.place {
                Place::Committed { props, .. } => format!("{:?}", gpu::seen(props)),
                other => format!("{other:?}"),
            };
            line(&format!("buffer {} {} bytes, {place}: {}", r.id, r.desc.width, r.name));
        } else {
            let d = &r.desc;
            line(&format!(
                "texture {} {}x{}x{} mips {} f{}: {}",
                r.id, d.width, d.height, d.depth, d.mips, d.format, r.name
            ));
        }
    }
    let mut place = 0;
    for (i, s) in frame.submits.iter().enumerate() {
        for &l in s.lists.iter().filter(|&&l| l != MISSING) {
            let here = place;
            place += 1;
            if here < lists.0 || here > lists.1 {
                continue;
            }
            line(&format!("list {here} of submission {i}, kind {}", frame.lists[l as usize].kind));
            for (n, c) in Cmd::all(&frame.lists[l as usize].commands.0)?.iter().enumerate() {
                match c {
                    Cmd::Pipeline { pso } => {
                        line(&format!("{n} Pipeline {pso} {}", pipelines.get(pso).copied().unwrap_or_default()));
                    }
                    c => line(&format!("{n} {c:?}")),
                }
            }
        }
    }
    Ok(())
}

/// Loads a capture and runs it: the whole of `victory replay`. The reports,
/// with what each is of.
pub fn replay(folder: &Path, options: &Options) -> Result<Vec<(String, Report)>> {
    let mut player = Player::load(folder, options)?;
    let mut out = Vec::new();
    if options.compare && (options.edited() || options.shaders_b.is_some()) {
        // Turn by turn: what else the machine does falls on both.
        let image = Some(player.folder.join("replay-unchanged.png"));
        let plain = Options {
            image,
            ..options.plain()
        };
        let a = player.prepare(&plain)?;
        // The lists of the first hold its objects by name alone: kept.
        let kept = player.again(options)?;
        let mut b = player.prepare(options)?;
        let (mut stamps_a, mut stamps_b) = (Vec::new(), Vec::new());
        let loops = options.loops.max(1);
        let dir = player.folder.join("diff-a");
        let (mut a, mut saved, mut lines) = (Some(a), None, Vec::new());
        let mut first = None;
        for k in 0..loops {
            let Some(mut run) = a.take() else { bail!("the first run is gone") };
            stamps_a.push(player.once(&plain, &mut run)?);
            if k + 1 == loops {
                // Its picture is what the memory holds now: reported before the
                // second run overwrites it.
                if options.diff_targets {
                    saved = Some(player.save_targets(&dir)?);
                }
                first = Some(player.finish(&plain, run, &stamps_a)?);
            } else {
                a = Some(run);
            }
            stamps_b.push(player.once(options, &mut b)?);
            if let Some(saved) = saved.as_ref().filter(|_| k + 1 == loops) {
                lines = player.diff_against(saved, options.top)?;
            }
        }
        if let Some(r) = first.take() {
            out.push(("unchanged".into(), r));
        }
        let mut with = player.finish(options, b, &stamps_b)?;
        with.notes.extend(lines);
        let _ = std::fs::remove_dir_all(&dir);
        out.push(("with the experiments".into(), with));
        drop(kept);
        return Ok(out);
    }
    let what = if options.edited() {
        "with the experiments"
    } else {
        "unchanged"
    };
    out.push((what.into(), player.run(options)?));
    Ok(out)
}

struct Object {
    res: ID3D12Resource,
    va: u64,
    /// In the capture's `resources`.
    index: usize,
    subs: u32,
}

/// One version of a shader-visible descriptor heap.
struct Version {
    heap: ID3D12DescriptorHeap,
    gpu: u64,
}

/// A heap whose versions would not fit as heaps of their own (a card has
/// room for about a million views in shader-visible heaps, and one that is
/// out of room may be lost rather than fail the creation): one heap, the
/// changes of each version written into it between submissions once the
/// card is idle, as the title's host did.
struct Rewrite {
    visible: ID3D12DescriptorHeap,
    /// The slots as at the frame's start.
    base: ID3D12DescriptorHeap,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    step: usize,
    count: u32,
    /// For each version with changes: the version, its views, their slots.
    changes: Vec<(usize, ID3D12DescriptorHeap, Vec<u32>)>,
}

/// The pipeline library a capture's pipelines are kept in after a load.
const PIPELINE_CACHE: &str = "pipelines.cache";

/// The same with the read marks' view added to their root signatures
/// ([`Options::marks`]).
const MARKED_PIPELINE_CACHE: &str = "pipelines-marked.cache";

/// A pipeline library read from its file, and saved again if pipelines were
/// added to it.
struct Kept {
    file: PathBuf,
    /// The bytes it was made from, which must outlive it.
    _blob: Vec<u8>,
    library: Option<ID3D12PipelineLibrary1>,
    had: bool,
    /// Whether a pipeline was stored since the library was last written (the
    /// lock of [`super::pso::Library`]).
    stored: std::sync::RwLock<bool>,
    /// Whether the library was written.
    wrote: std::sync::atomic::AtomicBool,
}

impl Kept {
    fn open(device: &ID3D12Device, file: PathBuf) -> Result<Kept> {
        let blob = std::fs::read(&file).unwrap_or_default();
        let device1: ID3D12Device1 = device.cast()?;
        // SAFETY: `blob` is kept with the library and outlives it (`Drop
        // for Kept`); an empty one makes an empty library.
        let library = unsafe {
            device1
                .CreatePipelineLibrary(&blob)
                .or_else(|_| device1.CreatePipelineLibrary(&[]))
                .ok()
        };
        Ok(Kept {
            file,
            had: !blob.is_empty(),
            _blob: blob,
            library,
            stored: std::sync::RwLock::new(false),
            wrote: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Writes the library to its file if pipelines were added since it was
    /// last written. No pipeline is stored meanwhile, nor is it written by
    /// another thread (the lock is held).
    fn save(&self) {
        let Some(library) = self.library.as_ref() else {
            return;
        };
        let mut stored = self.stored.write().unwrap_or_else(|e| e.into_inner());
        if !*stored {
            return;
        }
        *stored = false;
        // SAFETY: a buffer of the size the library asks for.
        let bytes = unsafe {
            let mut bytes = vec![0u8; library.GetSerializedSize()];
            library.Serialize(&mut bytes).map(|()| bytes)
        };
        let saved = bytes.map_err(anyhow::Error::from).and_then(|bytes| {
            let part = self.file.with_extension("part");
            std::fs::write(&part, bytes)?;
            std::fs::rename(&part, &self.file)?;
            Ok(())
        });
        drop(stored);
        match saved {
            Ok(()) => self.wrote.store(true, Ordering::Relaxed),
            Err(e) => tracing::warn!("{} was not saved: {e}", self.file.display()),
        }
    }

    /// What to note once the pipelines are made.
    fn note(&self) -> Option<String> {
        let file = self.file.display();
        match (self.wrote.load(Ordering::Relaxed), self.had) {
            (false, _) => None,
            (true, true) => Some(format!("pipelines not in {file} were added to it")),
            (true, false) => Some(format!("pipelines kept in {file} for the next load")),
        }
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        // Before the bytes it was made from.
        self.library = None;
    }
}

/// Slots of a heap's versions, all together, that are made as heaps of
/// their own; past it the heap is rewritten (`Rewrite`).
const VIEW_ROOM: u64 = 1 << 20;
/// The same for sampler heaps (2048 samplers in shader-visible heaps).
const SAMPLER_ROOM: u64 = 2048;

pub struct Player {
    pub folder: PathBuf,
    frame: Frame,
    device: ID3D12Device,
    worker: Worker,
    info: Option<ID3D12InfoQueue>,
    frequency: f64,
    objects: HashMap<u32, Object>,
    _heaps: HashMap<u32, ID3D12Heap>,
    roots: HashMap<u32, ID3D12RootSignature>,
    /// With [`Options::marks`]: each root signature's parameter of the
    /// bitmap's root view (given one where it had none).
    mark_params: HashMap<u32, u32>,
    marks: bool,
    /// With [`Options::marks`]: the read-marks bitmap of the capture.
    marks_bitmap: Option<u32>,
    pipelines: HashMap<u32, ID3D12PipelineState>,
    signatures: HashMap<u32, ID3D12CommandSignature>,
    queries: HashMap<u32, ID3D12QueryHeap>,
    /// Descriptor heaps by id, in their versions; each submission's version.
    descriptors: HashMap<u32, (Vec<Version>, u64)>,
    rewrites: Vec<Rewrite>,
    /// The version the rewritten heaps hold.
    applied: usize,
    version_of: Vec<usize>,
    /// Render target and depth views by what they are of.
    targets: HashMap<Slot, D3D12_CPU_DESCRIPTOR_HANDLE>,
    _target_heaps: Vec<ID3D12DescriptorHeap>,
    /// Copies of what the frame changes, as at its start.
    masters: Vec<(u32, ID3D12Resource)>,
    /// What the frame changes that has no copy: put back from the capture's
    /// files (`contents.bin`, and the CPU's writes that stand at the
    /// frame's start) each time.
    reload: Vec<u32>,
    /// The CPU's writes put in at the frame's start: (write, bytes, place
    /// in `deltas.bin`).
    first_deltas: Vec<(Delta, u64, u64)>,
    /// What the CPU wrote between submissions, and for each submission
    /// where in it.
    deltas: Option<ID3D12Resource>,
    delta_parts: Vec<Vec<(Delta, u64)>>,
    /// States at the start of the frame and after it.
    start: HashMap<u32, Vec<u32>>,
    end: HashMap<u32, Vec<u32>>,
    /// For `Options::merge`.
    merger: Option<merge::Merger>,
    merging: bool,
    /// Resources the card may write in the frame.
    card_writes: HashSet<u32>,
    /// What the card wrote to memory the CPU sees in each submission of the
    /// recorded run (`card.bin`); with it the deltas are the CPU's alone.
    card: Option<wire::CardWrites>,
    /// The results of clamp passes ([`RESULTS`]).
    results: Option<ID3D12Resource>,
    /// Other buffers of ours that commands name.
    extra: HashMap<u32, ID3D12Resource>,
    commands: Vec<Vec<Cmd>>,
    /// Resources in the states of the start (not those of the end).
    fresh: bool,
    /// States as the last run left them (`diverge`).
    at: States,
    /// The state experiments the objects were made with.
    tweaks: Tweaks,
    /// Of each `--pso` edit for some draws alone (by its place in
    /// `tweaks.pso`): the edited copy of each pipeline it names.
    copies: HashMap<usize, HashMap<u32, u32>>,
    notes: Vec<String>,
}

/// The ids of pipelines made as edited copies (`--pso ...@<list>:...`) start
/// here: above the capture's, below [`COPY_TO`].
const COPIES: u32 = 1 << 30;

/// What a command of a list is timed as.
/// A timestamp's query, its command's kind, the pipeline it runs (or
/// [`NONE`]) and the command's number in its list.
type Stamp = (usize, &'static str, u32, u32);

/// With a stamp of a copy to a texture: this bit and the texture's number
/// stand for the pipeline's.
const COPY_TO: u32 = 1 << 31;

/// A list made from commands, with what its timestamps are of.
struct Built {
    _allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// The query of its start; its end is the one before the next list's.
    first: u32,
    last: u32,
    stamps: Vec<Stamp>,
}

impl Player {
    pub fn load(folder: &Path, options: &Options) -> Result<Player> {
        let folder = find(folder)?;
        let began = Instant::now();
        let frame = Frame::read(&folder.join("frame.bin"))?;
        let (device, info) = make_device(&frame, options.debug, options.breadcrumbs, options.warp)?;
        // SAFETY: plain creation and queries.
        let (queue, frequency) = unsafe {
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?;
            let frequency = queue.GetTimestampFrequency()? as f64;
            (queue, frequency)
        };
        let commands: Vec<Vec<Cmd>> = frame
            .lists
            .iter()
            .map(|l| Cmd::all(&l.commands.0))
            .collect::<std::result::Result<_, _>>()?;
        let mut player = Player {
            folder,
            worker: Worker::new(&device, &queue)?,
            device,
            info,
            frequency,
            objects: HashMap::new(),
            _heaps: HashMap::new(),
            roots: HashMap::new(),
            mark_params: HashMap::new(),
            marks: options.marks,
            marks_bitmap: None,
            pipelines: HashMap::new(),
            signatures: HashMap::new(),
            queries: HashMap::new(),
            descriptors: HashMap::new(),
            rewrites: Vec::new(),
            applied: 0,
            version_of: Vec::new(),
            targets: HashMap::new(),
            _target_heaps: Vec::new(),
            masters: Vec::new(),
            reload: Vec::new(),
            first_deltas: Vec::new(),
            deltas: None,
            delta_parts: Vec::new(),
            start: HashMap::new(),
            end: HashMap::new(),
            merger: None,
            merging: false,
            card_writes: HashSet::new(),
            card: None,
            results: None,
            extra: HashMap::new(),
            commands,
            fresh: true,
            at: States::default(),
            tweaks: Tweaks::default(),
            copies: HashMap::new(),
            notes: frame
                .notes
                .iter()
                .map(|n| format!("recorder: {n}"))
                .collect(),
            frame,
        };
        player.check()?;
        player.card = wire::CardWrites::read(&player.folder.join("card.bin"))?;
        if let Some(card) = &mut player.card {
            player.notes.push(
                "the CPU's changes are kept apart from the card's (card.bin): put as recorded, without the merge"
                    .into(),
            );
            let moved = missing::take_cpu_writes(&mut player.frame, card)?;
            if moved > 0 {
                player.notes.push(format!(
                    "{moved:#x} bytes card.bin put down to the card it cannot have written (memory it cannot write, a submission of barriers alone, or pages no command of the submission may write): CPU writes made while a submission ran, put in before that submission"
                ));
            }
        }
        let mut steps: Vec<(&str, std::time::Duration)> = Vec::new();
        let mut step = |what: &'static str, at: &mut Instant| {
            steps.push((what, at.elapsed()));
            *at = Instant::now();
        };
        let mut at = Instant::now();
        let r = player.make_resources(options.buffers, &options.only_buffers, options.all_resources);
        player.loading(r, "making the resources")?;
        step("resources", &mut at);
        // (A comparison starts with the objects as recorded.)
        if !options.compare {
            player.tweaks = options.tweaks.clone();
        }
        let tweaks = player.tweaks.clone();
        if options.marks {
            player.marks_bitmap = player
                .frame
                .resources
                .iter()
                .find(|r| r.name == crate::shadow::VIEW_MARKS_NAME)
                .map(|r| r.id);
            // (A one-command capture has none: `--values` runs on it, and
            // `--picked` says so itself.)
        }
        let r = player.make_pipelines(options.shaders.as_deref(), &tweaks);
        player.loading(r, "making the pipelines")?;
        step("pipelines", &mut at);
        let r = player.make_descriptors(false);
        player.loading(r, "making the descriptors")?;
        step("descriptors", &mut at);
        if let Err(e) = player.load_contents() {
            // (The report that lists them is never reached.)
            if let Some(q) = &player.info {
                debug_messages(q).iter().for_each(|m| eprintln!("{m}"));
            }
            return player.loading(Err(e), "loading the contents");
        }
        step("contents", &mut at);
        let r = player.make_masters(options.buffers, options.restore);
        player.loading(r, "making the copies to restore from")?;
        step("copies to restore from", &mut at);
        let steps: Vec<String> = steps
            .iter()
            .map(|(w, d)| format!("{w} {:.1} s", d.as_secs_f64()))
            .collect();
        if let Some([budget, used, pc]) = player.memory() {
            let over = if used + 256 > budget {
                ": over the budget, so the system moves memory to the PC's and the times are not the card's"
            } else {
                ""
            };
            player.notes.push(format!(
                "{used} MB of the card's memory used, budget {budget} MB; {pc} MB of the PC's{over}"
            ));
        }
        player.notes.push(format!(
            "loaded in {:.1} s: {}",
            began.elapsed().as_secs_f64(),
            steps.join(", ")
        ));
        Ok(player)
    }

    /// A loading step's outcome, with what the card reports if it was lost.
    fn loading<T>(&self, r: Result<T>, what: &str) -> Result<T> {
        r.map_err(|e| {
            // SAFETY: a plain query of a live device.
            let lost = unsafe { self.device.GetDeviceRemovedReason() }.is_err();
            let report = if lost { self.lost_report() } else { String::new() };
            if let Some(q) = &self.info {
                debug_messages(q).iter().for_each(|m| eprintln!("{m}"));
            }
            e.context(format!("{what}{report}"))
        })
    }

    fn note(&mut self, n: String) {
        tracing::warn!("{n}");
        self.notes.push(n);
    }

    /// Says what of the frame is not there.
    fn check(&mut self) -> Result<()> {
        let missing = self
            .frame
            .submits
            .iter()
            .flat_map(|s| &s.lists)
            .filter(|&&l| l == MISSING)
            .count();
        if missing > 0 {
            self.note(format!(
                "{missing} lists of the frame were not recorded: the frame is incomplete"
            ));
        }
        if self.frame.submits.is_empty() {
            bail!("the capture has no submission");
        }
        let unknown = self
            .commands
            .iter()
            .flatten()
            .filter(|c| {
                matches!(
                    c,
                    Cmd::RootView {
                        va: Va::Unknown { .. },
                        ..
                    }
                )
            })
            .count();
        if unknown > 0 {
            self.note(format!(
                "{unknown} root views name memory in no known buffer: they are null in the replay"
            ));
        }
        Ok(())
    }

    fn resource(&self, id: u32) -> Option<&ID3D12Resource> {
        if id == RESULTS {
            return self.results.as_ref();
        }
        self.objects
            .get(&id)
            .map(|o| &o.res)
            .or_else(|| self.extra.get(&id))
    }

    fn va(&self, va: &Va) -> u64 {
        match va {
            Va::At { res, offset } => match self.objects.get(res) {
                Some(o) => o.va + offset,
                // A buffer of the replay's own (`extra`).
                // SAFETY: a live resource.
                None => self.extra.get(res).map_or(0, |b| unsafe { b.GetGPUVirtualAddress() } + offset),
            },
            _ => 0,
        }
    }

    fn make_resources(&mut self, buffers: Buffers, only: &[String], all: bool) -> Result<()> {
        // A heap of memory the CPU sees becomes one the card may write too:
        // what the CPU wrote is put back by the card.
        let props = |p: &wire::HeapProps, buffer: bool| -> D3D12_HEAP_PROPERTIES {
            let pc = |page| D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: page,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            };
            let card = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            // (Another vendor's card, `VICTORY_REPLAY_VENDOR`: a card with no memory of its
            // own has no pool L1, so custom heaps there become plain ones.)
            let made = gpu::to_props(p);
            if std::env::var_os("VICTORY_REPLAY_VENDOR").is_some()
                && made.Type == D3D12_HEAP_TYPE_CUSTOM
                && made.MemoryPoolPreference == D3D12_MEMORY_POOL_L1
            {
                return card;
            }
            match (gpu::seen(p), buffers) {
                (Seen::ReadBack, _) => gpu::to_props(p),
                (_, Buffers::Card) if buffer => card,
                (Seen::No, Buffers::Pc) if buffer => pc(D3D12_CPU_PAGE_PROPERTY_WRITE_BACK),
                (Seen::Combined, _) if p.kind > D3D12_HEAP_TYPE_CUSTOM.0 => card,
                (Seen::Combined, _) => pc(D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE),
                _ => gpu::to_props(p),
            }
        };
        // Flags a replay has no use for: sharing, display, not zeroed; shader atomics (0x400), which
        // only heaps shared across adapters take (one opened over existing memory has it, and a
        // custom heap made with it is refused); and not resident (0x800), which the host layer makes
        // its bigger resources with and then makes resident: here nothing would, and the first copy
        // into one hung the card (a timeout, device removed).
        const DROP: i32 = 0x1 | 0x8 | 0x20 | 0x400 | 0x800 | 0x1000;
        let used_by_buffers_only: HashSet<u32> = {
            let mut textures = HashSet::new();
            for r in &self.frame.resources {
                if let Place::Placed { heap, .. } = r.place
                    && r.desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER.0
                {
                    textures.insert(heap);
                }
            }
            self.frame
                .heaps
                .iter()
                .map(|h| h.id)
                .filter(|id| !textures.contains(id))
                .collect()
        };
        // `VICTORY_REPLAY_KEEP=<file>` with `VICTORY_REPLAY_LEAN=1`: only the resources the
        // file lists are made at all (a few commands on another vendor's card).
        let mut moves: BTreeMap<String, (u32, u64)> = BTreeMap::new();
        let lean: Option<HashSet<u32>> = std::env::var("VICTORY_REPLAY_LEAN")
            .is_ok_and(|v| v.trim() == "1")
            .then(|| std::env::var_os("VICTORY_REPLAY_KEEP"))
            .flatten()
            .and_then(|f| {
                let text = std::fs::read_to_string(f).ok()?;
                Some(text.split(|c: char| !c.is_ascii_digit()).filter_map(|w| w.parse().ok()).collect())
            });
        // (and only the heaps they lie in)
        let lean_heaps: Option<HashSet<u32>> = lean.as_ref().map(|k| {
            self.frame
                .resources
                .iter()
                .filter(|r| k.contains(&r.id))
                .filter_map(|r| match r.place {
                    Place::Placed { heap, .. } => Some(heap),
                    _ => None,
                })
                .collect()
        });
        // What the recorded run's card wrote (`card.bin`): `--only-buffers written`.
        let written: HashSet<u32> = self.card.iter().flat_map(|c| &c.submits).flatten().map(|d| d.res).collect();
        // With `--only-buffers`, a heap of buffers alone moves with a buffer
        // placed in it that is chosen (a title memory section opened in
        // place, the title's buffers over it moving with it).
        let chosen_heaps: HashSet<u32> = self
            .frame
            .resources
            .iter()
            .filter(|r| !only.is_empty() && r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0)
            .filter_map(|r| match r.place {
                Place::Placed { heap, .. } if chosen(r, only, &written) => Some(heap),
                _ => None,
            })
            .collect();
        for h in &self.frame.heaps {
            if lean_heaps.as_ref().is_some_and(|k| !k.contains(&h.id)) {
                continue;
            }
            let moved = used_by_buffers_only.contains(&h.id) && (only.is_empty() || chosen_heaps.contains(&h.id));
            if moved && !only.is_empty() {
                let m = moves.entry("heap".to_owned()).or_insert((0u32, 0u64));
                *m = (m.0 + 1, m.1 + h.size);
            }
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: h.size,
                Properties: props(&h.props, moved),
                Alignment: h.alignment,
                Flags: D3D12_HEAP_FLAGS(heap_flags(h.flags & !DROP, used_by_buffers_only.contains(&h.id))),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation.
            unsafe { self.device.CreateHeap(&desc, &mut heap) }
                .with_context(|| {
                    format!(
                        "heap {}: {} bytes, alignment {}, flags {:#x} (recorded {:#x}), properties {:?} (recorded {:?})",
                        h.id,
                        desc.SizeInBytes,
                        desc.Alignment,
                        desc.Flags.0,
                        h.flags,
                        desc.Properties,
                        h.props
                    )
                })?;
            self._heaps.extend(heap.map(|heap| (h.id, heap)));
        }
        // What nothing of the frame names takes the card's memory for
        // nothing (a live run need not have had it resident).
        let unnamed: HashSet<u32> = if all || lean.is_some() {
            HashSet::new()
        } else {
            let (ids, bytes) = missing::unnamed_textures(&self.frame)?;
            if !ids.is_empty() {
                self.notes.push(format!(
                    "{} committed textures (~{} MB) nothing of the frame names are not made (--all-resources makes them)",
                    ids.len(),
                    bytes >> 20
                ));
            }
            ids.into_iter().collect()
        };
        let mut failed = 0;
        // The buffers moved, named when few are, so a choice can be narrowed.
        let mut moved_names: Vec<String> = Vec::new();
        for (index, r) in self.frame.resources.iter().enumerate() {
            if lean.as_ref().is_some_and(|k| !k.contains(&r.id)) || unnamed.contains(&r.id) {
                continue;
            }
            let is_buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
            let moved = is_buffer && chosen(r, only, &written);
            if moved && let Place::Committed { props, .. } = &r.place {
                let seen = gpu::seen(props);
                let m = moves.entry(format!("{seen:?}")).or_insert((0u32, 0u64));
                *m = (m.0 + 1, m.1 + r.desc.width);
                moved_names.push(format!("id {} {} bytes {:?}", r.id, r.desc.width, r.name));
            }
            let desc = gpu::to_desc(&r.desc);
            let mut made: Option<ID3D12Resource> = None;
            let clear: Option<D3D12_CLEAR_VALUE> = r.clear.map(|c| {
                // SAFETY: 20 bytes that were a clear value.
                unsafe { std::mem::transmute::<[u32; 5], D3D12_CLEAR_VALUE>(c) }
            });
            let clear = clear.as_ref().map(|c| c as *const _);
            // A reserved texture's tiled layout is made with the driver's own.
            let mut desc = desc;
            // Heaps are made without sharing across adapters (`DROP`), so
            // what lay in such a heap is made without it too.
            desc.Flags &= !D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER;
            if !matches!(r.place, Place::Placed { .. }) && desc.Layout == D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE {
                desc.Layout = D3D12_TEXTURE_LAYOUT_UNKNOWN;
            }
            // SAFETY: plain creation from a description the host took.
            let result = unsafe {
                match &r.place {
                    Place::Placed { heap, offset } => match self._heaps.get(heap) {
                        Some(h) => self.device.CreatePlacedResource(
                            h,
                            *offset,
                            &desc,
                            D3D12_RESOURCE_STATE_COMMON,
                            clear,
                            &mut made,
                        ),
                        None => Err(windows::core::Error::empty()),
                    },
                    Place::Committed { props: p, flags } if !r.castable.is_empty() => {
                        // Views in formats of other families need the list.
                        let formats: Vec<DXGI_FORMAT> =
                            r.castable.iter().map(|&f| DXGI_FORMAT(f)).collect();
                        let desc1 = D3D12_RESOURCE_DESC1 {
                            Dimension: desc.Dimension,
                            Alignment: desc.Alignment,
                            Width: desc.Width,
                            Height: desc.Height,
                            DepthOrArraySize: desc.DepthOrArraySize,
                            MipLevels: desc.MipLevels,
                            Format: desc.Format,
                            SampleDesc: desc.SampleDesc,
                            Layout: desc.Layout,
                            Flags: desc.Flags,
                            ..Default::default()
                        };
                        match self.device.cast::<ID3D12Device10>() {
                            Ok(device) => device.CreateCommittedResource3(
                                &props(p, moved),
                                D3D12_HEAP_FLAGS(flags & !DROP),
                                &desc1,
                                D3D12_BARRIER_LAYOUT_COMMON,
                                clear,
                                None,
                                Some(&formats),
                                &mut made,
                            ),
                            Err(e) => Err(e),
                        }
                    }
                    Place::Committed { props: p, flags } => {
                        let p = props(p, moved);
                        let state = if p.Type == D3D12_HEAP_TYPE_READBACK {
                            D3D12_RESOURCE_STATE_COPY_DEST
                        } else {
                            D3D12_RESOURCE_STATE_COMMON
                        };
                        self.device.CreateCommittedResource(
                            &p,
                            D3D12_HEAP_FLAGS(flags & !DROP),
                            &desc,
                            state,
                            clear,
                            &mut made,
                        )
                    }
                    Place::BackBuffer {} => {
                        let p = D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_DEFAULT,
                            ..Default::default()
                        };
                        self.device.CreateCommittedResource(
                            &p,
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COMMON,
                            None,
                            &mut made,
                        )
                    }
                }
            };
            match (result, made) {
                (Ok(()), Some(res)) => {
                    let va = if is_buffer {
                        // SAFETY: a live resource.
                        unsafe { res.GetGPUVirtualAddress() }
                    } else {
                        0
                    };
                    self.objects.insert(
                        r.id,
                        Object {
                            res,
                            va,
                            index,
                            subs: gpu::subresources(&r.desc),
                        },
                    );
                }
                (e, _) => {
                    if failed == 0 {
                        tracing::warn!("resource {} not made: {e:?}: {r:?}", r.id);
                    }
                    failed += 1;
                }
            }
            if !is_buffer {
                self.start.insert(r.id, r.state.clone());
            }
        }
        if failed > 0 {
            self.note(format!("{failed} resources could not be made again"));
        }
        if buffers != Buffers::AsRecorded {
            self.notes.push(format!(
                "--buffers is of, by how the CPU saw them (buffers, bytes): {moves:?}"
            ));
            if moved_names.len() <= 16 {
                self.notes.push(format!("--buffers moved: {}", moved_names.join("; ")));
            }
        }
        Ok(())
    }

    /// Whether a selector names the root signature `id`: by its number, or by
    /// a pipeline of it.
    fn root_selected(&self, select: &tweak::Select, id: u32) -> bool {
        match select {
            tweak::Select::All => true,
            tweak::Select::Id(i) => *i == id,
            tweak::Select::Text(_) => self.frame.pipelines.iter().any(|p| {
                p.parts.iter().any(|x| matches!(x, wire::Part::Root { root } if *root == id))
                    && select.matches_pipeline(p.id, &p.name, &self.hashes(p))
            }),
        }
    }

    fn make_pipelines(&mut self, shaders: Option<&Path>, tweaks: &Tweaks) -> Result<()> {
        let fresh = self.roots.is_empty();
        let mut root_hits = vec![0u32; tweaks.root.len()];
        for (id, blob) in &self.frame.roots {
            if self.roots.contains_key(id) {
                // (Made for another set of shaders: the root signatures are the same.)
                continue;
            }
            let mut bytes = std::borrow::Cow::Borrowed(&blob.0[..]);
            for (k, e) in tweaks.root.iter().enumerate() {
                if self.root_selected(&e.select, *id) {
                    let edited = tweak::edit_root_blob(&bytes, e)
                        .map_err(|x| anyhow!("--root {}: root signature {id}: {x}", e.text))?;
                    bytes = std::borrow::Cow::Owned(edited);
                    root_hits[k] += 1;
                }
            }
            if self.marks {
                let added = tweak::add_root_uav(&bytes, victory_shader::emit::VIEW_WRITES, victory_shader::emit::MEMORY_SPACE)
                    .map_err(|x| anyhow!("root signature {id}, the marks' view: {x}"))?;
                // (A root signature that has the view already, as the host
                // makes them, is bound by the title only where its own
                // shaders mark: the bitmap is bound there too.)
                let (edited, param) = added;
                if let Some(edited) = edited {
                    bytes = std::borrow::Cow::Owned(edited);
                }
                self.mark_params.insert(*id, param);
            }
            // SAFETY: a blob the host took.
            let made: windows::core::Result<ID3D12RootSignature> = unsafe { self.device.CreateRootSignature(0, &bytes) };
            match made {
                Ok(root) => {
                    self.roots.insert(*id, root);
                }
                // (Another vendor's card than the one recorded on may refuse one: what
                // uses it is then not made.)
                Err(e) => tracing::warn!("root signature {id} not made ({} bytes): {e}", blob.0.len()),
            }
        }
        if fresh {
            for (e, hits) in tweaks.root.iter().zip(&root_hits) {
                if *hits == 0 {
                    bail!("--root {}: no root signature of the capture is named by that", e.text);
                }
                self.notes.push(format!("--root {}: {hits} root signatures changed", e.text));
            }
        }
        for s in &self.frame.signatures {
            if self.signatures.contains_key(&s.id) {
                continue;
            }
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: s.stride,
                NumArgumentDescs: s.args.len() as u32,
                pArgumentDescs: s.args.as_ptr().cast(),
                NodeMask: 0,
            };
            let mut made: Option<ID3D12CommandSignature> = None;
            // SAFETY: a description the host took.
            unsafe {
                self.device
                    .CreateCommandSignature(&desc, self.roots.get(&s.root), &mut made)?
            };
            self.signatures.extend(made.map(|m| (s.id, m)));
        }
        for q in &self.frame.query_heaps {
            if self.queries.contains_key(&q.id) {
                continue;
            }
            let desc = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE(q.kind),
                Count: q.count,
                NodeMask: 0,
            };
            let mut made: Option<ID3D12QueryHeap> = None;
            // SAFETY: plain creation.
            unsafe { self.device.CreateQueryHeap(&desc, &mut made)? };
            self.queries.extend(made.map(|m| (q.id, m)));
        }
        // Pipeline state changed by `--pso`: the parts the pipelines are made from.
        let mut edited: HashMap<u32, Vec<wire::Part>> = HashMap::new();
        // Those for some draws alone come after: copies of the pipelines as
        // the others leave them.
        let order: Vec<usize> = (0..tweaks.pso.len())
            .filter(|&k| tweaks.pso[k].at.is_none())
            .chain((0..tweaks.pso.len()).filter(|&k| tweaks.pso[k].at.is_some()))
            .collect();
        let mut copied: Vec<(u32, u32, Vec<wire::Part>)> = Vec::new();
        self.copies.clear();
        for e in order.iter().map(|&k| (k, &tweaks.pso[k])) {
            let (k, e) = e;
            let (mut done, mut skipped) = (0u32, 0u32);
            let mut changes: BTreeMap<String, u32> = BTreeMap::new();
            let mut why = String::new();
            for p in &self.frame.pipelines {
                if !e.select.matches_pipeline(p.id, &p.name, &self.hashes(p)) {
                    continue;
                }
                let base = edited.get(&p.id).map_or(&p.parts[..], |v| &v[..]);
                match e.apply(base) {
                    Ok((parts, c)) => {
                        done += 1;
                        for c in c {
                            *changes.entry(c).or_default() += 1;
                        }
                        if e.at.is_some() {
                            let id = COPIES + copied.len() as u32;
                            self.copies.entry(k).or_default().insert(p.id, id);
                            copied.push((id, p.id, parts));
                        } else {
                            edited.insert(p.id, parts);
                        }
                    }
                    Err(w) => {
                        skipped += 1;
                        why = w;
                    }
                }
            }
            if done == 0 {
                let w = if skipped > 0 { format!(" ({skipped} named, none editable: {why})") } else { String::new() };
                bail!("--pso {}: no pipeline of the capture is edited by that{w}", e.text);
            }
            let list: Vec<String> = changes.iter().take(6).map(|(c, n)| format!("{c} x{n}")).collect();
            self.notes.push(format!(
                "--pso {}: {done} pipelines edited, {skipped} not ({}); changes: {}",
                e.text,
                if skipped > 0 { &why } else { "-" },
                if list.is_empty() { "none: it was set so already".to_owned() } else { list.join(", ") }
            ));
        }
        let edited = &edited;
        // What is made: the capture's pipelines, then the edited copies.
        let todo: Vec<(u32, &wire::Pipeline, &[wire::Part])> = self
            .frame
            .pipelines
            .iter()
            .map(|p| (p.id, p, edited.get(&p.id).map_or(&p.parts[..], |v| &v[..])))
            .chain(copied.iter().filter_map(|(id, of, parts)| {
                let p = self.frame.pipelines.iter().find(|p| p.id == *of)?;
                Some((*id, p, &parts[..]))
            }))
            .collect();
        let todo = &todo;
        let file = File::open(self.folder.join("shaders.bin"))?;
        let device: ID3D12Device2 = self.device.cast()?;
        // The pipelines as the driver made them, kept beside the capture:
        // made from it in seconds the next time (on the same driver; with
        // the marks' view, in a library of their own). Those with a shader
        // of a folder given are kept in that folder's own library when the
        // folder is complete (`done` in it: its shaders do not change), else
        // made each time.
        let recorded_kept = Kept::open(&self.device, self.folder.join(if self.marks { MARKED_PIPELINE_CACHE } else { PIPELINE_CACHE }))?;
        let given_kept = match shaders {
            Some(dir) if dir.join("done").exists() => Some(Kept::open(&self.device, dir.join(PIPELINE_CACHE))?),
            _ => None,
        };
        let (recorded_kept, given_kept) = (&recorded_kept, given_kept.as_ref());
        // The file of a folder's shader for a pipeline's blob, if it has one:
        // `counted`, the program's form for dispatches counted in threads.
        let given = |p: &wire::Pipeline, i: u32, counted: bool| -> Option<PathBuf> {
            let dir = shaders?;
            let own = || self.frame.codes.get(i as usize).map(|c| c.hash[..8].iter().map(|b| format!("{b:02x}")).collect());
            let hash = title_hash(p, i).map(str::to_owned).or_else(own)?;
            let form = if counted { ".counted" } else { "" };
            Some(dir.join(format!("{hash}{form}.dxil"))).filter(|f| f.exists())
        };
        // The forms a pipeline tries, in order. A capture whose names say
        // which pipelines are counted ([`COUNTED`]) gives each its own. In
        // one made before they did, a program's counted form reads the
        // thread totals from user-data dword `at` on (`<hash>.counted.at`
        // beside it), and its dispatches set the root constants up to past
        // them: a pipeline whose dispatches set the totals' dwords too is
        // counted, one that sets fewer is plain (its user data may be padded
        // past `at`, and the root of either may take both forms). Without
        // those, both are tried, counted first.
        let says = self.frame.pipelines.iter().any(|p| p.name.ends_with(COUNTED));
        let reach = match shaders {
            Some(_) if !says => constants_reach(&self.frame)?,
            _ => HashMap::new(),
        };
        let at = |p: &wire::Pipeline| -> Option<u32> {
            let blob = p.parts.iter().find_map(|part| match part {
                wire::Part::Code { blob, .. } => Some(*blob),
                _ => None,
            })?;
            let file = shaders?.join(format!("{}.counted.at", title_hash(p, blob)?));
            std::fs::read_to_string(file).ok()?.trim().parse().ok()
        };
        let forms = |p: &wire::Pipeline| -> &[bool] {
            match (says, p.name.ends_with(COUNTED)) {
                (false, _) => match (at(p), reach.get(&p.id)) {
                    (Some(at), Some(&set)) => if set >= at + victory_shader::emit::THREAD_TOTALS { &[true] } else { &[false] },
                    _ => &[true, false],
                },
                (true, counted) => if counted { &[true] } else { &[false] },
            }
        };
        let next = AtomicUsize::new(0);
        type Made = std::result::Result<ID3D12PipelineState, String>;
        let made: std::sync::Mutex<Vec<(u32, Made)>> = std::sync::Mutex::default();
        let began = Instant::now();
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let (frame, roots) = (&self.frame, &self.roots);
        let (swapped, kept) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let times = super::pso::Times::default();
        let times = &times;
        let written = std::sync::Mutex::new(Instant::now());
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while let Some(&(id, p, parts)) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let recorded = |i: u32| {
                            let c = frame.codes.get(i as usize)?;
                            let mut bytes = vec![0; c.len as usize];
                            read_at(&file, &mut bytes, c.at).ok()?;
                            Some(bytes)
                        };
                        let root = |id: u32| roots.get(&id).cloned();
                        let name = windows::core::HSTRING::from(format!("pipeline {id}"));
                        let mut swaps = false;
                        let mut m = Err(String::new());
                        for &counted in forms(p) {
                            if !parts.iter().any(|part| matches!(part, wire::Part::Code { blob, .. } if given(p, *blob, counted).is_some())) {
                                continue;
                            }
                            swaps = true;
                            let library = given_kept.and_then(|k| Some((k.library.as_ref()?, &name, &k.stored, times)));
                            m = super::pso::make(&device, parts, root, |i| {
                                given(p, i, counted).and_then(|f| std::fs::read(f).ok()).or_else(|| recorded(i))
                            }, library);
                            if m.is_ok() {
                                break;
                            }
                        }
                        if !swaps {
                            let library = recorded_kept.library.as_ref().map(|l| (l, &name, &recorded_kept.stored, times));
                            m = super::pso::make(&device, parts, root, recorded, library);
                        } else if m.is_err() {
                            // Not for the root signature or the other stage recorded.
                            kept.fetch_add(1, Ordering::Relaxed);
                            if let Err(why) = &m {
                                tracing::warn!("pipeline {id} {} made as recorded: the folder's shaders refused ({why})", p.name);
                            }
                            m = super::pso::make(&device, parts, root, recorded, None);
                        } else if swaps {
                            swapped.fetch_add(1, Ordering::Relaxed);
                        }
                        let mut all = made.lock().unwrap_or_else(|e| e.into_inner());
                        all.push((id, m));
                        let mut last = written.lock().unwrap_or_else(|e| e.into_inner());
                        if last.elapsed().as_secs() >= 30 {
                            *last = Instant::now();
                            tracing::info!("pipelines: {} of {} ({})", all.len(), todo.len(), times.text());
                            // What is made so far is kept, for a load that
                            // is stopped before the end.
                            drop((all, last));
                            for k in std::iter::once(recorded_kept).chain(given_kept) {
                                k.save();
                            }
                        }
                    }
                });
            }
        });
        let note = format!("pipelines on {threads} threads in {:.1} s: {}", began.elapsed().as_secs_f64(), times.text());
        tracing::info!("{note}");
        self.notes.push(note);
        for k in std::iter::once(recorded_kept).chain(given_kept) {
            k.save();
            if let Some(note) = k.note() {
                self.notes.push(note);
            }
        }
        let mut refused = Vec::new();
        for (id, m) in made.into_inner().unwrap_or_else(|e| e.into_inner()) {
            match m {
                Ok(p) => drop(self.pipelines.insert(id, p)),
                Err(e) => refused.push((id, e)),
            }
        }
        if shaders.is_some() {
            let n = format!(
                "{} of {} pipelines made with shaders of the folder given, {} refused with them (as recorded)",
                swapped.into_inner(),
                self.frame.pipelines.len(),
                kept.into_inner()
            );
            self.note(n);
        }
        if let Some((id, e)) = refused.first() {
            let n = format!(
                "{} pipelines could not be made again, first {}: {e}",
                refused.len(),
                self.pipeline_name(*id)
            );
            self.note(n);
        }
        Ok(())
    }

    /// A pipeline's name for reports: what the host layer called it and the
    /// hashes of its shaders.
    fn pipeline_name(&self, id: u32) -> String {
        let Some(p) = self.frame.pipelines.iter().find(|p| p.id == id) else {
            return format!("pipeline {id}");
        };
        let code: Vec<String> = self.hashes(p);
        format!(
            "{} (DXIL {})",
            if p.name.is_empty() {
                "unnamed"
            } else {
                &p.name
            },
            code.join(" ")
        )
    }

    fn hashes(&self, p: &wire::Pipeline) -> Vec<String> {
        p.parts
            .iter()
            .filter_map(|part| match part {
                wire::Part::Code { blob, .. } => {
                    let c = self.frame.codes.get(*blob as usize)?;
                    Some(c.hash[..8].iter().map(|b| format!("{b:02x}")).collect())
                }
                _ => None,
            })
            .collect()
    }

    /// Makes a view; one of a resource that is not there is null.
    ///
    /// # Safety
    /// `at` is a slot of a heap of the view's type.
    unsafe fn view(&self, s: &Slot, at: D3D12_CPU_DESCRIPTOR_HANDLE, sampler: bool) {
        let gone = s.res != NONE && !self.objects.contains_key(&s.res);
        let res = self.objects.get(&s.res).map(|o| &o.res);
        let counter = self.objects.get(&s.counter).map(|o| &o.res);
        // The descriptions lie in the slot unaligned.
        // SAFETY: the slot's description is of its kind; the resources live.
        unsafe {
            match (s.kind, s.described != 0 && !gone) {
                (slot::CBV, described) => {
                    let mut d: D3D12_CONSTANT_BUFFER_VIEW_DESC = Default::default();
                    if described && let Some(o) = self.objects.get(&s.res) {
                        d = s
                            .desc
                            .as_ptr()
                            .cast::<D3D12_CONSTANT_BUFFER_VIEW_DESC>()
                            .read_unaligned();
                        d.BufferLocation = o.va + s.address();
                    }
                    self.device.CreateConstantBufferView(Some(&d), at);
                }
                (slot::SRV, true) => {
                    let d = s
                        .desc
                        .as_ptr()
                        .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
                        .read_unaligned();
                    self.device.CreateShaderResourceView(res, Some(&d), at);
                }
                (slot::SRV, false) if res.is_some() => {
                    self.device.CreateShaderResourceView(res, None, at)
                }
                (slot::UAV, true) => {
                    let d = s
                        .desc
                        .as_ptr()
                        .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
                        .read_unaligned();
                    self.device
                        .CreateUnorderedAccessView(res, counter, Some(&d), at);
                }
                (slot::UAV, false) if res.is_some() => {
                    self.device
                        .CreateUnorderedAccessView(res, None::<&ID3D12Resource>, None, at)
                }
                (slot::SAMPLER, true) => {
                    let d = s
                        .desc
                        .as_ptr()
                        .cast::<D3D12_SAMPLER_DESC>()
                        .read_unaligned();
                    self.device.CreateSampler(&d, at);
                }
                _ if sampler => {
                    let d = D3D12_SAMPLER_DESC {
                        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        ..Default::default()
                    };
                    self.device.CreateSampler(&d, at);
                }
                (slot::UAV, _) => {
                    let d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: DXGI_FORMAT(41),
                        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                        ..Default::default()
                    };
                    self.device.CreateUnorderedAccessView(
                        None::<&ID3D12Resource>,
                        None::<&ID3D12Resource>,
                        Some(&d),
                        at,
                    );
                }
                _ => {
                    let d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT(41),
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        ..Default::default()
                    };
                    self.device
                        .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&d), at);
                }
            }
        }
    }

    /// The objects of the second run of a comparison: pipelines and root
    /// signatures made again with the second shader folder and the state
    /// experiments, sampler heaps with the sampler experiments. The first
    /// run's, which its lists name, are given back to keep alive.
    fn again(&mut self, o: &Options) -> Result<Box<dyn std::any::Any>> {
        let remake = o.shaders_b.is_some() || !o.tweaks.pso.is_empty() || !o.tweaks.root.is_empty();
        let mut kept: (HashMap<u32, ID3D12PipelineState>, HashMap<u32, ID3D12RootSignature>, HashMap<u32, ID3D12CommandSignature>, Vec<(Vec<Version>, u64)>) = Default::default();
        self.tweaks = o.tweaks.clone();
        if remake {
            kept.0 = std::mem::take(&mut self.pipelines);
            kept.1 = std::mem::take(&mut self.roots);
            kept.2 = std::mem::take(&mut self.signatures);
            let shaders = o.shaders_b.as_deref().or(o.shaders.as_deref());
            self.make_pipelines(shaders, &o.tweaks)?;
        }
        if !o.tweaks.sampler.is_empty() {
            kept.3 = self.make_descriptors(true)?;
            let n: usize = o.tweaks.sampler.iter().map(|e| e.sets.len()).sum();
            self.notes.push(format!("--sampler: {n} changes to the sampler descriptors"));
        }
        Ok(Box::new(kept))
    }

    /// A sampler slot as the experiments leave it.
    fn sampled_as(&self, s: &Slot, index: u32) -> Slot {
        let mut s = *s;
        if s.kind == slot::SAMPLER && s.described != 0 {
            self.tweaks.sampler_slot(index, &mut s.desc);
        }
        s
    }

    /// Makes the descriptor heaps (with `only_samplers`: again, the sampler
    /// ones, with the experiments' changes) and the views of targets. The
    /// versions of heaps it replaced.
    fn make_descriptors(&mut self, only_samplers: bool) -> Result<Vec<(Vec<Version>, u64)>> {
        let mut replaced_heaps = Vec::new();
        if only_samplers {
            self.version_of.clear();
        }
        // A submission whose views replace ones that were in use gets a
        // version of the heaps of its own: lists are sent without waiting,
        // so a heap cannot be written between them.
        let mut now: HashMap<(u32, u32), Slot> = HashMap::new();
        let replaced: HashSet<(u32, u32)> = self
            .frame
            .submits
            .iter()
            .flat_map(|s| s.views.iter().map(|v| (v.0, v.1)))
            .collect();
        for h in &self.frame.descriptor_heaps {
            for (id, i) in replaced.iter().filter(|k| k.0 == h.id) {
                let k = h.runs.partition_point(|run| run.0 <= *i);
                if let Some((first, n, s)) = k.checked_sub(1).and_then(|k| h.runs.get(k))
                    && i - first < *n
                {
                    now.insert((*id, *i), *s);
                }
            }
        }
        // What each version changes against the one before.
        let mut versions: Vec<Vec<(u32, u32, Slot)>> = vec![Vec::new()];
        let mut touched: HashSet<(u32, u32)> = HashSet::new();
        for s in &self.frame.submits {
            let live =
                |old: Option<&Slot>| old.is_some_and(|o| o.kind == slot::SAMPLER || o.res != NONE);
            let news: Vec<&(u32, u32, Slot)> = s
                .views
                .iter()
                .filter(|(h, i, v)| now.get(&(*h, *i)) != Some(v))
                .collect();
            if news
                .iter()
                .any(|(h, i, _)| live(now.get(&(*h, *i))) || touched.contains(&(*h, *i)))
            {
                versions.push(Vec::new());
                touched.clear();
            }
            for (h, i, v) in news {
                now.insert((*h, *i), *v);
                touched.insert((*h, *i));
                if let Some(last) = versions.last_mut() {
                    last.push((*h, *i, *v));
                }
            }
            self.version_of.push(versions.len() - 1);
        }
        let mut made = if only_samplers { std::mem::take(&mut self.descriptors) } else { HashMap::new() };
        let mut rewrites = Vec::new();
        let mut full = 0;
        for h in &self.frame.descriptor_heaps {
            let sampler = h.kind == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER.0;
            if only_samplers && !sampler {
                continue;
            }
            let kind = D3D12_DESCRIPTOR_HEAP_TYPE(h.kind);
            let make = |flags| -> windows::core::Result<ID3D12DescriptorHeap> {
                let d = D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: h.count,
                    Flags: flags,
                    NodeMask: 0,
                };
                // SAFETY: plain creation.
                unsafe { self.device.CreateDescriptorHeap(&d) }
            };
            let cpu = make(D3D12_DESCRIPTOR_HEAP_FLAG_NONE)?;
            // SAFETY: slots of the heap just made; threads write other ones.
            unsafe {
                let step = self.device.GetDescriptorHandleIncrementSize(kind) as usize;
                let start = cpu.GetCPUDescriptorHandleForHeapStart();
                let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: start.ptr + i as usize * step,
                };
                self.view(&Slot::EMPTY, start, sampler);
                let mut filled = 1;
                while filled < h.count {
                    let n = filled.min(h.count - filled).min(1 << 16);
                    // Sources and destinations do not overlap.
                    self.device
                        .CopyDescriptorsSimple(n, at(filled), start, kind);
                    filled += n;
                }
                for (first, n, s) in &h.runs {
                    if sampler && !self.tweaks.sampler.is_empty() {
                        // Each slot as the experiments leave it.
                        for i in 0..*n {
                            self.view(&self.sampled_as(s, first + i), at(first + i), sampler);
                        }
                        continue;
                    }
                    self.view(s, at(*first), sampler);
                    for i in 1..*n {
                        self.device
                            .CopyDescriptorsSimple(1, at(first + i), at(*first), kind);
                    }
                }
                let later = versions
                    .iter()
                    .skip(1)
                    .filter(|c| c.iter().any(|x| x.0 == h.id))
                    .count() as u64;
                let room = if sampler { SAMPLER_ROOM } else { VIEW_ROOM };
                if later > 0 && u64::from(h.count) * (later + 1) > room {
                    let changes_of = |c: &Vec<(u32, u32, Slot)>| -> Vec<(u32, Slot)> {
                        c.iter()
                            .filter(|x| x.0 == h.id && x.1 < h.count)
                            .map(|x| (x.1, x.2))
                            .collect()
                    };
                    if let Some(first) = versions.first() {
                        for (i, s) in changes_of(first) {
                            self.view(&s, at(i), sampler);
                        }
                    }
                    let visible = make(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE)?;
                    self.device.CopyDescriptorsSimple(
                        h.count,
                        visible.GetCPUDescriptorHandleForHeapStart(),
                        start,
                        kind,
                    );
                    let gpu = visible.GetGPUDescriptorHandleForHeapStart().ptr;
                    let mut changes = Vec::new();
                    for (k, c) in versions.iter().enumerate().skip(1) {
                        let mine = changes_of(c);
                        if mine.is_empty() {
                            continue;
                        }
                        let staged: ID3D12DescriptorHeap =
                            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                                Type: kind,
                                NumDescriptors: mine.len() as u32,
                                ..Default::default()
                            })?;
                        let from = staged.GetCPUDescriptorHandleForHeapStart();
                        for (j, (_, s)) in mine.iter().enumerate() {
                            let to = D3D12_CPU_DESCRIPTOR_HANDLE {
                                ptr: from.ptr + j * step,
                            };
                            self.view(s, to, sampler);
                        }
                        changes.push((k, staged, mine.iter().map(|m| m.0).collect()));
                    }
                    let all = (0..versions.len())
                        .map(|_| Version {
                            heap: visible.clone(),
                            gpu,
                        })
                        .collect();
                    replaced_heaps.extend(made.insert(h.id, (all, step as u64)));
                    rewrites.push(Rewrite {
                        visible,
                        base: cpu,
                        kind,
                        step,
                        count: h.count,
                        changes,
                    });
                    continue;
                }
                let mut all = Vec::new();
                for changes in &versions {
                    let mine: Vec<&(u32, u32, Slot)> =
                        changes.iter().filter(|(id, _, _)| *id == h.id).collect();
                    for (_, i, s) in &mine {
                        if *i < h.count {
                            self.view(&self.sampled_as(s, *i), at(*i), sampler);
                        }
                    }
                    if mine.is_empty()
                        && let Some(Version { heap, gpu }) = all.last()
                    {
                        let same = Version {
                            heap: ID3D12DescriptorHeap::clone(heap),
                            gpu: *gpu,
                        };
                        all.push(same);
                        continue;
                    }
                    let heap = match make(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE) {
                        Ok(heap) => heap,
                        // Room for no more of them: the changes go into the
                        // last one, and lists before see them too.
                        Err(_) if !all.is_empty() => {
                            full += 1;
                            let Some(Version { heap, gpu }) = all.last() else {
                                break;
                            };
                            let same = Version {
                                heap: ID3D12DescriptorHeap::clone(heap),
                                gpu: *gpu,
                            };
                            self.device.CopyDescriptorsSimple(
                                h.count,
                                same.heap.GetCPUDescriptorHandleForHeapStart(),
                                start,
                                kind,
                            );
                            all.push(same);
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    self.device.CopyDescriptorsSimple(
                        h.count,
                        heap.GetCPUDescriptorHandleForHeapStart(),
                        start,
                        kind,
                    );
                    let gpu = heap.GetGPUDescriptorHandleForHeapStart().ptr;
                    all.push(Version { heap, gpu });
                }
                replaced_heaps.extend(made.insert(h.id, (all, step as u64)));
            }
        }
        self.descriptors = made;
        if only_samplers {
            // The sampler heaps were made again: their rewrites are the new
            // ones; the other kinds keep theirs. Every rewritten heap is put
            // back to the frame's start before the next send (the version
            // applied is unknown).
            self.rewrites.retain(|r| r.kind != D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
            self.rewrites.extend(rewrites);
            self.applied = usize::MAX;
            return Ok(replaced_heaps);
        }
        if !rewrites.is_empty() {
            self.notes.push(format!(
                "{} descriptor heaps are rewritten between submissions (their versions would not \
                 fit): the card is idle before each change",
                rewrites.len()
            ));
        }
        self.rewrites = rewrites;
        self.applied = 0;
        if versions.len() > 1 {
            self.notes.push(format!(
                "{} versions of the descriptor heaps (views replaced during the frame)",
                versions.len()
            ));
        }
        if full > 0 {
            self.note(format!(
                "{full} versions of descriptor heaps had no room: earlier lists see later views"
            ));
        }
        // Render target and depth views.
        let mut views: [HashSet<Slot>; 2] = Default::default();
        for c in self.commands.iter().flatten() {
            match c {
                Cmd::Targets { colors, depth } => {
                    views[0].extend(colors);
                    views[1].extend(depth);
                }
                Cmd::ClearTarget { view, .. } => _ = views[0].insert(*view),
                Cmd::ClearDepth { view, .. } => _ = views[1].insert(*view),
                _ => {}
            }
        }
        // The views unordered access clears take at a CPU handle.
        let clears: HashSet<Slot> = self
            .commands
            .iter()
            .flatten()
            .filter_map(|c| match c {
                Cmd::ClearUav { view, .. } => Some(*view),
                _ => None,
            })
            .collect();
        if !clears.is_empty() {
            let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
            // SAFETY: plain creation; slots of the heap just made.
            unsafe {
                let heap: ID3D12DescriptorHeap =
                    self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: clears.len() as u32,
                        ..Default::default()
                    })?;
                let step = self.device.GetDescriptorHandleIncrementSize(kind) as usize;
                let mut at = heap.GetCPUDescriptorHandleForHeapStart();
                for s in &clears {
                    self.view(s, at, false);
                    self.targets.insert(*s, at);
                    at.ptr += step;
                }
                self._target_heaps.push(heap);
            }
        }
        for (i, all) in views.iter().enumerate() {
            if all.is_empty() {
                continue;
            }
            let kind = [
                D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
            ][i];
            let d = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: all.len() as u32,
                ..Default::default()
            };
            // SAFETY: plain creation; slots of the heap just made.
            unsafe {
                let heap: ID3D12DescriptorHeap = self.device.CreateDescriptorHeap(&d)?;
                let step = self.device.GetDescriptorHandleIncrementSize(kind) as usize;
                let mut at = heap.GetCPUDescriptorHandleForHeapStart();
                for s in all {
                    let res = self.objects.get(&s.res).map(|o| &o.res);
                    if i == 0 {
                        let d = s
                            .desc
                            .as_ptr()
                            .cast::<D3D12_RENDER_TARGET_VIEW_DESC>()
                            .read_unaligned();
                        // Without either there is nothing to make a view of.
                        let null = D3D12_RENDER_TARGET_VIEW_DESC {
                            Format: DXGI_FORMAT(28),
                            ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                            ..Default::default()
                        };
                        let d = if s.described != 0 {
                            Some(&d as *const _)
                        } else if res.is_none() {
                            Some(&null as *const _)
                        } else {
                            None
                        };
                        self.device.CreateRenderTargetView(res, d, at);
                    } else {
                        let d = s
                            .desc
                            .as_ptr()
                            .cast::<D3D12_DEPTH_STENCIL_VIEW_DESC>()
                            .read_unaligned();
                        let null = D3D12_DEPTH_STENCIL_VIEW_DESC {
                            Format: DXGI_FORMAT(40),
                            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                            ..Default::default()
                        };
                        let d = if s.described != 0 {
                            Some(&d as *const _)
                        } else if res.is_none() {
                            Some(&null as *const _)
                        } else {
                            None
                        };
                        self.device.CreateDepthStencilView(res, d, at);
                    }
                    self.targets.insert(*s, at);
                    at.ptr += step;
                }
                self._target_heaps.push(heap);
            }
        }
        Ok(replaced_heaps)
    }

    /// Reads parts of files into upload memory and has `copy` record what
    /// is done with each.
    /// In place of a part's place in the file ([`ZERO`] is another): bytes of 0xff.
    const WHITE: u64 = u64::MAX - 1;

    fn upload<T: Sync>(
        &mut self,
        parts: &[(T, u64, u64)],
        file: &File,
        mut copy: impl FnMut(&Player, &ID3D12GraphicsCommandList, &[(&T, u64, u64)], &ID3D12Resource),
    ) -> Result<()> {
        // Batches of parts with their place in the buffer.
        let mut batches: Vec<Vec<(usize, u64)>> = vec![Vec::new()];
        let (mut at, mut most) = (0u64, 0u64);
        // (`VICTORY_REPLAY_STEPS`: each part alone and waited for.)
        let stepped = std::env::var_os("VICTORY_REPLAY_STEPS").is_some();
        for (i, (_, len, _)) in parts.iter().enumerate() {
            at = at.next_multiple_of(512);
            if (at + len > STAGING || stepped) && at > 0 {
                batches.push(Vec::new());
                at = 0;
            }
            if let Some(b) = batches.last_mut() {
                b.push((i, at));
            }
            at += len;
            most = most.max(at);
        }
        if parts.is_empty() {
            return Ok(());
        }
        let mut stagings: Vec<(ID3D12Resource, usize, u64)> = Vec::new();
        for _ in 0..batches.len().min(2) {
            let (b, data) = gpu::buffer(
                &self.device,
                D3D12_HEAP_TYPE_UPLOAD,
                most,
                D3D12_RESOURCE_FLAG_NONE,
            )?;
            stagings.push((b, data as usize, 0));
        }
        for (n, batch) in batches.iter().enumerate() {
            let k = n % stagings.len();
            self.worker.wait(stagings[k].2)?;
            let map = stagings[k].1;
            let next = AtomicUsize::new(0);
            let failed: std::sync::Mutex<Option<std::io::Error>> = std::sync::Mutex::default();
            std::thread::scope(|scope| {
                for _ in 0..8.min(batch.len()) {
                    scope.spawn(|| {
                        while let Some(&(i, at)) = batch.get(next.fetch_add(1, Ordering::Relaxed)) {
                            let (_, len, from) = &parts[i];
                            // SAFETY: this part's own bytes of the mapping.
                            let to = unsafe {
                                std::slice::from_raw_parts_mut(
                                    (map + at as usize) as *mut u8,
                                    *len as usize,
                                )
                            };
                            if *from == ZERO {
                                to.fill(0);
                            } else if *from == Self::WHITE {
                                to.fill(0xff);
                            } else if let Err(e) = read_at(file, to, *from) {
                                failed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get_or_insert(e);
                            }
                        }
                    });
                }
            });
            if let Some(e) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
                return Err(e).context("the capture's contents");
            }
            let list: Vec<(&T, u64, u64)> = batch
                .iter()
                .map(|&(i, at)| (&parts[i].0, parts[i].1, at))
                .collect();
            let buffer = stagings[k].0.clone();
            // The worker is another part of the player than `copy` uses.
            let other = Worker::new(&self.device, &self.worker.queue)?;
            let mut worker = std::mem::replace(&mut self.worker, other);
            let sent = worker.send(|l| copy(self, l, &list, &buffer));
            self.worker = worker;
            stagings[k].2 = sent?;
            if stepped {
                self.worker.idle().with_context(|| format!("upload batch {n}"))?;
            }
        }
        self.worker.idle()?;
        Ok(())
    }

    /// Records the copies of `parts` of the capture's contents (each with
    /// its bytes and its place in `staging`) into their resources, which
    /// are in the copy destination state.
    fn copy_contents(
        player: &Player,
        list: &ID3D12GraphicsCommandList,
        parts: &[(&Content, u64, u64)],
        staging: &ID3D12Resource,
    ) {
        for (c, len, at) in parts {
            let Some(o) = player.objects.get(&c.res) else {
                continue;
            };
            let r = &player.frame.resources[o.index];
            if std::env::var_os("VICTORY_REPLAY_STEPS").is_some() {
                tracing::info!("contents of {} ({}): first {} count {} bytes {}", r.id, r.name, c.first, c.count, len);
            }
            // SAFETY: an open list; live resources.
            unsafe {
                if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
                    list.CopyBufferRegion(&o.res, c.first, staging, *at, *len);
                    continue;
                }
                let (all, _) = gpu::footprints(
                    &player.device,
                    &gpu::to_desc(&r.desc),
                    c.first as u32,
                    c.count,
                );
                for (i, mut f) in all.into_iter().enumerate() {
                    f.Offset += at;
                    let to = gpu::sub_location(&o.res, c.first as u32 + i as u32);
                    list.CopyTextureRegion(&to, 0, 0, 0, &gpu::placed_location(staging, f), None);
                }
            }
        }
    }

    fn load_contents(&mut self) -> Result<()> {
        // `VICTORY_REPLAY_WHERE=<res>,...`: where in `contents.bin` and `deltas.bin` the bytes of
        // these resources lie (to change a value of the captured frame in a copy of its files).
        if let Ok(v) = std::env::var("VICTORY_REPLAY_WHERE") {
            let wanted: HashSet<u32> = v.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            for r in self.frame.resources.iter().filter(|r| wanted.contains(&r.id)) {
                println!("where {} is {:?} made_in {} late {} idle {} subs {}", r.id, r.place, r.made_in, r.late, r.idle, r.state.len());
            }
            if v.trim() == "all" {
                let mut kinds: std::collections::BTreeMap<String, (u32, u32, u32, u32)> = Default::default();
                for r in &self.frame.resources {
                    let k = format!("{:?}", r.place).split([' ', '{']).next().unwrap_or("").to_owned();
                    let e = kinds.entry(k).or_default();
                    if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 { e.0 += 1 } else { e.1 += 1 }
                    e.2 = if e.2 == 0 { r.id } else { e.2.min(r.id) };
                    e.3 = e.3.max(r.id);
                }
                let late: Vec<&super::wire::Resource> = self.frame.resources.iter().filter(|r| r.late).collect();
                println!(
                    "where all late: {} resources made during the frame ({} textures), ids {:?}",
                    late.len(),
                    late.iter().filter(|r| r.desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER.0).count(),
                    late.iter().take(40).map(|r| (r.id, r.made_in)).collect::<Vec<_>>()
                );
                for (k, (b, t, lo, hi)) in kinds {
                    println!("where all {k}: {b} buffers, {t} textures, ids {lo}..{hi}");
                }
            }
            for c in self.frame.contents.iter().filter(|c| wanted.contains(&c.res)) {
                println!("where {} contents first {} count {} len {} file {}", c.res, c.first, c.count, c.len, c.file);
            }
            for (i, s) in self.frame.submits.iter().enumerate() {
                for d in s.deltas.iter().filter(|d| wanted.contains(&d.res)) {
                    println!("where {} delta submission {i} at {} len {} file {}", d.res, d.at, d.len, d.file);
                }
            }
        }
        // Idle aliases first: a change of their state may write memory the
        // one in use holds.
        let known: HashSet<u32> = self.frame.contents.iter().map(|c| c.res).collect();
        let mut early = Vec::new();
        let mut into = Vec::new();
        for r in &self.frame.resources {
            let (Some(o), Some(state)) = (self.objects.get(&r.id), self.start.get(&r.id)) else {
                continue;
            };
            let loaded = !r.idle && known.contains(&r.id);
            gpu::moves(
                &o.res,
                &[COMMON],
                if loaded { &[COPY_DEST] } else { state },
                if loaded { &mut into } else { &mut early },
            );
        }
        // `VICTORY_REPLAY_KEEP=<file>`: contents only of the resources whose numbers the
        // file lists (what a few commands read, from `--flow`): the others stay as made.
        let keep: Option<HashSet<u32>> = std::env::var_os("VICTORY_REPLAY_KEEP").and_then(|f| {
            let text = std::fs::read_to_string(f).ok()?;
            Some(text.split(|c: char| !c.is_ascii_digit()).filter_map(|w| w.parse().ok()).collect())
        });
        // `VICTORY_REPLAY_WHITE=<file>`: the resources whose numbers the file lists hold bytes of
        // 0xff in place of their contents (which texture does a draw that comes out black read?
        // The one that lights it up when white).
        let white: Option<HashSet<u32>> = std::env::var_os("VICTORY_REPLAY_WHITE").and_then(|f| {
            let text = std::fs::read_to_string(f).ok()?;
            Some(text.split(|c: char| !c.is_ascii_digit()).filter_map(|w| w.parse().ok()).collect())
        });
        let textures: Vec<(Content, u64, u64)> = self
            .frame
            .contents
            .iter()
            .filter(|c| self.objects.contains_key(&c.res))
            .filter(|c| keep.as_ref().is_none_or(|k| k.contains(&c.res)))
            .map(|c| (c.clone(), c.len, if white.as_ref().is_some_and(|w| w.contains(&c.res)) { Self::WHITE } else { c.file }))
            .collect();
        let missing = self.frame.contents.len() - textures.len();
        // `VICTORY_REPLAY_STEPS=<n>`: the state changes in lists of n, each waited for and
        // counted in the log (to find the one another vendor's card stops at).
        if let Some(n) = std::env::var("VICTORY_REPLAY_STEPS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0) {
            for (k, all) in early.chunks(n).enumerate() {
                // SAFETY: an open list; live resources.
                self.worker.run(|list| unsafe { list.ResourceBarrier(all) }).with_context(|| format!("state changes of idle resources, step {k} of {n}"))?;
            }
            // SAFETY: as above.
            self.worker.run(|list| unsafe { list.ResourceBarrier(&[alias()]) }).context("the alias barrier")?;
            for (k, all) in into.chunks(n).enumerate() {
                // SAFETY: as above.
                self.worker.run(|list| unsafe { list.ResourceBarrier(all) }).with_context(|| format!("state changes of loaded resources, step {k} of {n}"))?;
            }
            tracing::info!("state changes done: {} idle, {} loaded", early.len(), into.len());
        } else {
            self.worker.run(|list| {
                // SAFETY: an open list; live resources.
                unsafe {
                    for all in early.chunks(1000) {
                        list.ResourceBarrier(all);
                    }
                    list.ResourceBarrier(&[alias()]);
                    for all in into.chunks(1000) {
                        list.ResourceBarrier(all);
                    }
                }
            })?;
        }
        let file = File::open(self.folder.join("contents.bin"))?;
        self.upload(&textures, &file, Self::copy_contents)?;
        // To the states of the frame's start.
        let mut back = Vec::new();
        for r in &self.frame.resources {
            let (Some(o), Some(state)) = (self.objects.get(&r.id), self.start.get(&r.id)) else {
                continue;
            };
            if !r.idle && known.contains(&r.id) {
                gpu::moves(&o.res, &[COPY_DEST], state, &mut back);
            }
        }
        self.worker.run(|list| {
            for all in back.chunks(1000) {
                // SAFETY: an open list; live resources.
                unsafe { list.ResourceBarrier(all) };
            }
        })?;
        if missing > 0 {
            self.note(format!(
                "contents of {missing} parts of resources that could not be made are left out"
            ));
        }
        // What the CPU had put into the memory both see by the first
        // submission: part of the start of the frame.
        let file = File::open(self.folder.join("deltas.bin"))?;
        let named = self.named_buffers();
        let of = |s: &wire::Submit| {
            s.deltas
                .iter()
                .filter(|d| named.contains(&d.res))
                .cloned()
                .collect::<Vec<Delta>>()
        };
        // In memory the card cannot write, bytes looked at first when a
        // later submission read them can stand there from the start.
        let upload: HashSet<u32> = self
            .frame
            .resources
            .iter()
            .filter(|r| matches!(&r.place, Place::Committed { props, .. } if props.kind == D3D12_HEAP_TYPE_UPLOAD.0))
            .map(|r| r.id)
            .collect();
        let (first, rest) = split_deltas(self.frame.submits.iter().map(of).collect(), &upload);
        let first: Vec<(Delta, u64, u64)> = first
            .into_iter()
            .map(|d| (d.clone(), d.len, d.file))
            .collect();
        self.first_deltas = first.clone();
        self.upload(&first, &file, |player, list, parts, staging| {
            for (d, len, at) in parts {
                if let Some(o) = player.objects.get(&d.res) {
                    // SAFETY: an open list; live buffers.
                    unsafe { list.CopyBufferRegion(&o.res, d.at, staging, *at, *len) };
                }
            }
        })?;
        // The later ones wait in a buffer of their own.
        let mut later: Vec<((u64, Delta), u64, u64)> = Vec::new();
        let mut total = 0u64;
        self.delta_parts = vec![Vec::new(); self.frame.submits.len()];
        for (i, all) in rest.into_iter().enumerate() {
            for d in all {
                later.push(((total, d.clone()), d.len, d.file));
                total += d.len;
                self.delta_parts[i].push((d, total - later.last().map_or(0, |l| l.1)));
            }
        }
        if total > 0 {
            let (buffer, _) = gpu::buffer(
                &self.device,
                D3D12_HEAP_TYPE_DEFAULT,
                total,
                D3D12_RESOURCE_FLAG_NONE,
            )?;
            self.deltas = Some(buffer.clone());
            self.upload(&later, &file, |_, list, parts, staging| {
                for ((to, _), len, at) in parts {
                    // SAFETY: an open list; live buffers.
                    unsafe { list.CopyBufferRegion(&buffer, *to, staging, *at, *len) };
                }
            })?;
        }
        Ok(())
    }

    /// The buffers the frame names, in commands or descriptors: what the CPU
    /// writes to others (buffers it has results fetched to) is of no use.
    fn named_buffers(&self) -> HashSet<u32> {
        let mut named = HashSet::new();
        let mut va = |va: &Va| {
            if let Va::At { res, .. } = va {
                named.insert(*res);
            }
        };
        for c in self.commands.iter().flatten() {
            match c {
                Cmd::RootView { va: v, .. } => va(v),
                Cmd::IndexBuffer {
                    view: Some((v, _, _)),
                } => va(v),
                Cmd::VertexBuffers {
                    views: Some(all), ..
                } => all.iter().for_each(|(v, _, _)| va(v)),
                Cmd::WriteImmediate { all } => all.iter().for_each(|(v, _, _)| va(v)),
                _ => {}
            }
        }
        for c in self.commands.iter().flatten() {
            match c {
                Cmd::CopyBuffer { dst, src, .. } | Cmd::CopyResource { dst, src } => {
                    named.extend([*dst, *src])
                }
                Cmd::CopyTexture { dst, src, .. } => {
                    for Loc::Sub { res, .. } | Loc::Placed { res, .. } in [dst, src] {
                        named.insert(*res);
                    }
                }
                Cmd::Indirect { args, count, .. } => named.extend([*args, *count]),
                Cmd::ResolveQuery { dst, .. } => _ = named.insert(*dst),
                _ => {}
            }
        }
        for h in &self.frame.descriptor_heaps {
            named.extend(h.runs.iter().flat_map(|(_, _, s)| [s.res, s.counter]));
        }
        for s in &self.frame.submits {
            named.extend(s.views.iter().flat_map(|(_, _, s)| [s.res, s.counter]));
        }
        named
    }

    /// Copies of what the frame changes; and the states it leaves.
    fn make_masters(&mut self, buffers: Buffers, wanted: bool) -> Result<()> {
        let mut states = States::default();
        for r in &self.frame.resources {
            if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
                continue;
            }
            let subs = gpu::subresources(&r.desc);
            let decays = r.desc.flags & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0 != 0;
            states.add(r.id, subs, r.state[0], decays);
            if r.state.len() > 1 {
                for (i, s) in r.state.iter().enumerate() {
                    states.change(&states::Change {
                        res: r.id,
                        sub: i as u32,
                        after: *s,
                        promoted: false,
                        alias: false,
                    });
                }
            }
        }
        // Resources in a state they are written in at some time, or written
        // some other way.
        const WRITE: u32 =
            RENDER_TARGET | UNORDERED_ACCESS | DEPTH_WRITE | COPY_DEST | RESOLVE_DEST;
        let mut written: HashSet<u32> = self
            .frame
            .resources
            .iter()
            .filter(|r| r.state.iter().any(|s| s & WRITE != 0))
            .map(|r| r.id)
            .collect();
        let mut by_cpu: HashSet<u32> = HashSet::new();
        for (i, s) in self.frame.submits.iter().enumerate() {
            for &l in s.lists.iter().filter(|&&l| l != MISSING) {
                for c in &self.commands[l as usize] {
                    let mut changes = Vec::new();
                    states::changes(c, &mut changes);
                    for ch in &changes {
                        states.change(ch);
                    }
                    match c {
                        Cmd::Barriers { all } => {
                            for b in all {
                                if let Barrier::Transition {
                                    res, before, after, ..
                                } = b
                                    && (*before | *after) as u32 & WRITE != 0
                                {
                                    written.insert(*res);
                                }
                            }
                        }
                        Cmd::CopyBuffer { dst, .. }
                        | Cmd::CopyResource { dst, .. }
                        | Cmd::ResolveQuery { dst, .. } => _ = written.insert(*dst),
                        Cmd::CopyTexture {
                            dst: Loc::Sub { res, .. } | Loc::Placed { res, .. },
                            ..
                        } => _ = written.insert(*res),
                        Cmd::Resolve { dst, .. } | Cmd::ResolveRegion { dst, .. } => {
                            _ = written.insert(*dst)
                        }
                        Cmd::RootView {
                            kind: slot::UAV,
                            va: Va::At { res, .. },
                            ..
                        } => _ = written.insert(*res),
                        Cmd::WriteImmediate { all } => {
                            written.extend(all.iter().filter_map(|(va, _, _)| {
                                if let Va::At { res, .. } = va {
                                    Some(*res)
                                } else {
                                    None
                                }
                            }));
                        }
                        _ => {}
                    }
                }
            }
            states.decay();
            if i > 0 {
                by_cpu.extend(self.delta_parts[i].iter().map(|(d, _)| d.res));
            }
        }
        // Buffers any unordered-access view names.
        let is_buffer = |id: u32| {
            self.objects.get(&id).is_some_and(|o| {
                self.frame.resources[o.index].desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0
            })
        };
        let simultaneous = |id: u32| {
            self.objects.get(&id).is_some_and(|o| {
                self.frame.resources[o.index].desc.flags
                    & D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS.0
                    != 0
            })
        };
        let views = self
            .frame
            .descriptor_heaps
            .iter()
            .flat_map(|h| h.runs.iter().map(|(_, _, s)| s));
        let late = self
            .frame
            .submits
            .iter()
            .flat_map(|s| s.views.iter().map(|(_, _, s)| s));
        for s in views.chain(late).filter(|s| s.kind == slot::UAV) {
            for id in [s.res, s.counter] {
                if is_buffer(id) || simultaneous(id) {
                    written.insert(id);
                }
            }
        }
        self.card_writes = written.clone();
        written.extend(by_cpu);
        for id in self.start.keys() {
            self.end
                .insert(*id, states.get(*id).unwrap_or(vec![COMMON]));
        }
        let mut ids: Vec<u32> = written
            .into_iter()
            .filter(|id| {
                self.objects.get(id).is_some_and(|o| {
                    let r = &self.frame.resources[o.index];
                    let back = matches!(&r.place, Place::Committed { props, .. } if gpu::seen(props) == Seen::ReadBack);
                    !r.idle && !back && !matches!(r.place, Place::BackBuffer {})
                })
            })
            .collect();
        ids.sort_unstable();
        // Without restoring they are of no use, and their room may be what
        // the frame itself lacks.
        if !wanted {
            ids.clear();
        }
        let mut total = 0u64;
        let mut in_pc = 0u64;
        // Copies are made while both budgets have room for them; what does
        // not fit is loaded again from the capture's files each time
        // (`reload`): a frame that fills the card leaves no room for copies,
        // and copies past the budgets end with the system refusing memory
        // to the frame itself.
        let (mut card_room, mut pc_room) = self.room().unwrap_or((u64::MAX, u64::MAX));
        const CARD_SPARE: u64 = 512 << 20;
        const PC_SPARE: u64 = 2 << 30;
        let (mut reload_bytes, mut failed) = (0u64, 0u32);
        for id in ids {
            let o = &self.objects[&id];
            let r = &self.frame.resources[o.index];
            let mut desc = gpu::to_desc(&r.desc);
            desc.Alignment = 0;
            // Copies are only copied to and from; a depth format needs its
            // flag.
            if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 {
                desc.Flags = D3D12_RESOURCE_FLAG_NONE;
            }
            // SAFETY: a plain query.
            let size = unsafe { self.device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes;
            let buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
            let in_card = card_room >= size.saturating_add(if buffer { 1 << 30 } else { CARD_SPARE });
            let in_pc_room = buffer && pc_room >= size.saturating_add(PC_SPARE);
            // With all buffers in the card's memory there is no room for
            // their copies as well.
            let pc = buffer && (buffers == Buffers::Card || !in_card);
            if !(in_card || in_pc_room) || (pc && !in_pc_room) {
                reload_bytes += size;
                self.reload.push(id);
                continue;
            }
            let props = if pc {
                D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_CUSTOM,
                    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                    MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                    ..Default::default()
                }
            } else {
                D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                }
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation.
            let result = unsafe {
                self.device.CreateCommittedResource(
                    &props,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut made,
                )
            };
            match (result, made) {
                (Ok(()), Some(m)) => {
                    total += size;
                    if pc {
                        in_pc += size;
                        pc_room = pc_room.saturating_sub(size);
                    } else {
                        card_room = card_room.saturating_sub(size);
                    }
                    self.masters.push((id, m));
                }
                (e, _) => {
                    if failed == 0 {
                        self.note(format!("no copy of resource {id} to restore it from ({e:?})"));
                    }
                    failed += 1;
                    reload_bytes += size;
                    self.reload.push(id);
                }
            }
        }
        if !self.reload.is_empty() {
            self.note(format!(
                "{} resources ({} MB) are restored from the capture's files each time, not from copies (no room for them; {failed} refused)",
                self.reload.len(),
                reload_bytes >> 20
            ));
        }
        tracing::info!(
            resources = self.masters.len(),
            mb = total >> 20,
            in_pc_memory_mb = in_pc >> 20,
            pc_free_mb = free_memory().map_or(0, |f| f.0 >> 20),
            reloaded = self.reload.len(),
            "copies of what the frame changes"
        );
        // Filled now: the resources are as at the frame's start. Masters
        // stay in the copy-source state (buffers decay).
        let (masters, objects, start) = (&self.masters, &self.objects, &self.start);
        for some in masters.chunks(256) {
            let (mut before, mut after) = (Vec::new(), Vec::new());
            for (id, m) in some {
                let Some(state) = start.get(id) else { continue };
                let o = &objects[id];
                let to: Vec<u32> = state
                    .iter()
                    .map(|&s| if s & COPY_SOURCE != 0 { s } else { COPY_SOURCE })
                    .collect();
                gpu::moves(&o.res, state, &to, &mut before);
                gpu::moves(&o.res, &to, state, &mut after);
                before.push(gpu::transition(m, ALL, COMMON, COPY_DEST));
                after.push(gpu::transition(m, ALL, COPY_DEST, COPY_SOURCE));
            }
            self.worker.run(|list| {
                // SAFETY: an open list; live resources of one size.
                unsafe {
                    barriers(list, &before);
                    for (id, m) in some {
                        list.CopyResource(m, &objects[id].res);
                    }
                    barriers(list, &after);
                }
            })?;
        }
        Ok(())
    }

    /// The card's memory budget and use, and the use of the PC's memory, in
    /// MB.
    fn memory(&self) -> Option<[u64; 3]> {
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut pc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let adapter: IDXGIAdapter3 = factory
                .EnumAdapterByLuid(self.device.GetAdapterLuid())
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut pc)
                .ok()?;
        }
        Some([
            own.Budget >> 20,
            own.CurrentUsage >> 20,
            pc.CurrentUsage >> 20,
        ])
    }

    /// What is free of the card's memory budget, and of the PC's memory the
    /// card uses: its budget, but no more than the PC has free now (the
    /// budget does not count what other programs hold; copies past what is
    /// free page, and their first copy can stall for minutes and end with
    /// the device lost).
    fn room(&self) -> Option<(u64, u64)> {
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut pc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let adapter: IDXGIAdapter3 = factory
                .EnumAdapterByLuid(self.device.GetAdapterLuid())
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut pc)
                .ok()?;
        }
        let budget = pc.Budget.saturating_sub(pc.CurrentUsage);
        Some((own.Budget.saturating_sub(own.CurrentUsage), pc_room(budget, free_memory())))
    }

    /// Loads `ids` (in the copy destination state) again as at the frame's
    /// start: their contents from `contents.bin` (a buffer without any was
    /// all zero), then the CPU's writes that stand at the start.
    fn reload_from_files(&mut self, ids: &HashSet<u32>) -> Result<()> {
        let mut parts: Vec<(Content, u64, u64)> = self
            .frame
            .contents
            .iter()
            .filter(|c| ids.contains(&c.res))
            .map(|c| (c.clone(), c.len, c.file))
            .collect();
        let with: HashSet<u32> = parts.iter().map(|p| p.0.res).collect();
        // A committed texture's subresources the capture holds nothing of
        // were as made when the frame started (zero; one made during the
        // frame is made anew in the replay): a run may have written them. A
        // placed one shares its heap's bytes with others, which put it back.
        let mut held: HashMap<u32, HashSet<u32>> = HashMap::new();
        for (c, _, _) in &parts {
            held.entry(c.res).or_default().extend(c.first as u32..c.first as u32 + c.count);
        }
        for &id in ids {
            let Some(o) = self.objects.get(&id) else {
                continue;
            };
            let r = &self.frame.resources[o.index];
            let committed = matches!(r.place, Place::Committed { .. });
            if r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0 || r.idle || !committed {
                continue;
            }
            let desc = gpu::to_desc(&r.desc);
            for sub in (0..o.subs).filter(|s| !held.get(&id).is_some_and(|h| h.contains(s))) {
                let (_, len) = gpu::footprints(&self.device, &desc, sub, 1);
                let c = Content {
                    res: id,
                    first: u64::from(sub),
                    count: 1,
                    len,
                    file: ZERO,
                };
                parts.push((c, len, ZERO));
            }
        }
        for &id in ids.iter().filter(|id| !with.contains(id)) {
            let Some(o) = self.objects.get(&id) else {
                continue;
            };
            let r = &self.frame.resources[o.index];
            if r.desc.dimension != D3D12_RESOURCE_DIMENSION_BUFFER.0 {
                continue;
            }
            let mut first = 0;
            while first < r.desc.width {
                let len = (r.desc.width - first).min(STAGING / 2);
                let c = Content {
                    res: id,
                    first,
                    count: 0,
                    len,
                    file: ZERO,
                };
                parts.push((c, len, ZERO));
                first += len;
            }
        }
        let file = File::open(self.folder.join("contents.bin"))?;
        self.upload(&parts, &file, Self::copy_contents)?;
        let writes: Vec<(Delta, u64, u64)> = self
            .first_deltas
            .iter()
            .filter(|(d, _, _)| ids.contains(&d.res))
            .cloned()
            .collect();
        let file = File::open(self.folder.join("deltas.bin"))?;
        self.upload(&writes, &file, |player, list, parts, staging| {
            for (d, len, at) in parts {
                if let Some(o) = player.objects.get(&d.res) {
                    // SAFETY: an open list; live buffers.
                    unsafe { list.CopyBufferRegion(&o.res, d.at, staging, *at, *len) };
                }
            }
        })
    }

    /// Puts back what a run changed.
    fn restore(&mut self, contents: bool) -> Result<()> {
        if self.fresh {
            return Ok(());
        }
        let restored: HashMap<u32, &ID3D12Resource> = if contents {
            self.masters.iter().map(|(id, m)| (*id, m)).collect()
        } else {
            HashMap::new()
        };
        let reload: HashSet<u32> = if contents {
            self.reload.iter().copied().collect()
        } else {
            HashSet::new()
        };
        let (mut idle, mut into, mut back, mut plain, mut reload_back) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (id, start) in &self.start {
            let Some(o) = self.objects.get(id) else {
                continue;
            };
            let end = self.end.get(id).unwrap_or(start);
            if restored.contains_key(id) || reload.contains(id) {
                gpu::moves(&o.res, end, &[COPY_DEST], &mut into);
                let back = if reload.contains(id) { &mut reload_back } else { &mut back };
                gpu::moves(&o.res, &[COPY_DEST], start, back);
            } else if self.frame.resources[o.index].idle {
                gpu::moves(&o.res, end, start, &mut idle);
            } else {
                gpu::moves(&o.res, end, start, &mut plain);
            }
        }
        let objects = &self.objects;
        self.worker.run(|list| {
            // SAFETY: an open list; live resources, each copied from one of
            // its own description.
            unsafe {
                barriers(list, &idle);
                barriers(list, &[alias()]);
                barriers(list, &plain);
                barriers(list, &into);
                for (id, m) in &restored {
                    list.CopyResource(&objects[id].res, *m);
                }
                if let Some(merger) = &self.merger {
                    for (id, base) in &merger.bases {
                        if let Some((_, m)) = self.masters.iter().find(|m| m.0 == *id) {
                            list.CopyResource(base, m);
                        }
                    }
                }
                barriers(list, &back);
            }
        })?;
        if !reload.is_empty() {
            self.reload_from_files(&reload)?;
            self.worker.run(|list| {
                // SAFETY: an open list; live resources.
                unsafe { barriers(list, &reload_back) };
            })?;
        }
        self.fresh = true;
        Ok(())
    }

    fn pipelines_named(&self, name: &str) -> HashSet<u32> {
        self.frame
            .pipelines
            .iter()
            .filter(|p| p.name == name)
            .map(|p| p.id)
            .collect()
    }

    /// The frame's lists, edited: for each submission, its lists' commands.
    fn edited(
        &mut self,
        o: &Options,
        report: &mut Report,
        clamps: &[Vec<Clamp>],
    ) -> Result<Vec<Vec<Vec<Cmd>>>> {
        let skip: HashSet<u32> = self
            .frame
            .pipelines
            .iter()
            .filter(|p| {
                let hashes = self.hashes(p);
                o.skip_shaders.iter().any(|s| {
                    !s.is_empty()
                        && (p.name.contains(s.as_str())
                            || hashes.iter().any(|h| h.contains(s.as_str())))
                })
            })
            .map(|p| p.id)
            .collect();
        if !o.skip_shaders.is_empty() {
            report
                .notes
                .push(format!("{} pipelines match --skip-shader", skip.len()));
        }
        let mut hash = self.pipelines_named(COMPARE);
        hash.extend(self.pipelines_named(COMPARE_BATCH));
        // Our dispatches that would hang the card run with no groups.
        let mut outside: HashMap<u32, Vec<usize>> = HashMap::new();
        if !o.keep_outside {
            match missing::outside(&self.folder, &self.frame) {
                Ok((all, _)) => {
                    let bad: Vec<_> = all.iter().filter(|b| !b.why.is_empty()).collect();
                    for b in &bad {
                        outside.entry(b.at.0).or_default().push(b.at.1);
                    }
                    if !bad.is_empty() {
                        report.notes.push(format!(
                            "{} dispatches of our passes that would reach outside their buffers run with no groups (`--missing` says why; --keep-outside: as recorded)",
                            bad.len()
                        ));
                    }
                }
                Err(e) => report.notes.push(format!("dispatches of our passes not checked: {e:#}")),
            }
        }
        // Our own buffers' addresses in root constants: the replay's.
        let converters = rebase::converters(&self.frame);
        let mut addresses = rebase::Rebase::default();
        if !converters.is_empty() {
            match rebase::converter_buffers(&self.frame) {
                Ok(buffers) => {
                    let vas: Vec<u64> = buffers.iter().map(|b| self.objects.get(b).map_or(0, |o| o.va)).collect();
                    if vas.contains(&0) {
                        report.notes.push("mesh record converter: its buffers were not made; addresses as recorded".into());
                    } else {
                        addresses.words = crate::mesh::CONVERTER_ADDRESSES.iter().copied().zip(vas).collect();
                        addresses.psos = converters;
                    }
                }
                Err(e) => report.notes.push(format!("mesh record converter: {e}; addresses as recorded")),
            }
        }
        let mut rebased = 0;
        let (mut skipped, mut hashed, mut uavs, mut merged) = (0, 0, 0, 0);
        let mut place = 0;
        let mut out = Vec::new();
        // `VICTORY_REPLAY_SKIP=<list>,<list>`: these lists run their barriers alone, so what
        // they draw keeps the contents it had at the frame's start (or `VICTORY_REPLAY_WHITE`).
        let skip_lists: HashSet<u32> = std::env::var("VICTORY_REPLAY_SKIP").map(|v| v.split(',').filter_map(|n| n.trim().parse().ok()).collect()).unwrap_or_default();
        let mut left_out = 0;
        let mut set_args = 0;
        for (number, s) in self.frame.submits.iter().enumerate() {
            let mut lists = Vec::new();
            let whole = o.skip_submissions.contains(&(number as u32));
            for &l in s.lists.iter().filter(|&&l| l != MISSING) {
                let mut cmds = self.commands[l as usize].clone();
                let here = place;
                place += 1;
                for &n in outside.get(&here).into_iter().flatten() {
                    if let Some(Cmd::Dispatch { groups }) = cmds.get_mut(n) {
                        *groups = [0; 3];
                    }
                }
                rebased += rebase::apply(&mut cmds, &addresses);
                if whole {
                    left_out += 1;
                    lists.push(edit::barriers_only(cmds));
                    continue;
                }
                if skip_lists.contains(&here) || o.only.is_some_and(|(from, to)| here < from || here > to) {
                    lists.push(edit::barriers_only(cmds));
                    continue;
                }
                if let Some((list, command)) = o.until
                    && here >= list
                {
                    let from = if here > list { 0 } else { (command + 1).min(cmds.len()) };
                    let rest = cmds.split_off(from);
                    cmds.extend(edit::barriers_only(rest));
                }
                // Before the edits that leave commands out: they are named by
                // their recorded numbers, which `--until` keeps.
                let mut moved = None;
                let args: Vec<&edit::ArgEdit> = o.args.iter().filter(|e| e.list == here).collect();
                let swaps: Vec<edit::PsoSwap> = o
                    .tweaks
                    .pso
                    .iter()
                    .enumerate()
                    .filter_map(|(k, e)| {
                        let (list, from, to) = e.at?;
                        let to_pso = self.copies.get(&k).filter(|_| list == here)?;
                        Some(edit::PsoSwap { from, to, to_pso })
                    })
                    .collect();
                if !args.is_empty() || !swaps.is_empty() {
                    let (edited, n, map) = edit::set_args(cmds, &args, &swaps)
                        .map_err(|e| anyhow::anyhow!("--arg or --pso ...@ on list {here}: {e}"))?;
                    (cmds, moved) = (edited, Some(map));
                    set_args += n;
                }
                if o.skip_clamps
                    && let Some(c) = clamps.get(here as usize)
                {
                    let c: Vec<Clamp> = c
                        .iter()
                        .map(|c| Clamp { at: moved.as_ref().map_or(c.at, |m| m[c.at]), ..*c })
                        .collect();
                    cmds = edit::skip_clamps(cmds, &c);
                }
                let mut n;
                if !skip.is_empty() {
                    (cmds, n) = edit::skip_pipelines(cmds, &skip);
                    skipped += n;
                }
                if o.skip_hash_passes {
                    (cmds, n) = edit::skip_pipelines(cmds, &hash);
                    hashed += n;
                }
                if o.no_barriers {
                    (cmds, n) = edit::no_uav_barriers(cmds);
                    uavs += n;
                }
                if o.merge_barriers {
                    (cmds, n) = edit::merge_barriers(cmds);
                    merged += n;
                }
                lists.push(cmds);
            }
            out.push(lists);
        }
        if !o.args.is_empty() || o.tweaks.pso.iter().any(|e| e.at.is_some()) {
            report.notes.push(format!(
                "--arg, --pso ...@: {set_args} draws and dispatches got other root arguments or an edited pipeline"
            ));
        }
        if rebased > 0 {
            report
                .notes
                .push(format!("mesh record converter: {rebased} constant commands take the replay's buffer addresses"));
        }
        if !skip.is_empty() {
            report
                .notes
                .push(format!("--skip-shader left out {skipped} commands"));
        }
        if !o.skip_submissions.is_empty() {
            report.notes.push(format!(
                "--skip-submission {:?}: {left_out} lists run their barriers alone",
                o.skip_submissions
            ));
        }
        if o.skip_hash_passes {
            report
                .notes
                .push(format!("--skip-hash-passes left out {hashed} dispatches"));
        }
        if o.no_barriers {
            report.notes.push(format!(
                "--no-barriers left out {uavs} unordered-access barriers"
            ));
        }
        if o.merge_barriers {
            report.notes.push(format!(
                "--merge-barriers joined {merged} barrier calls to ones before them"
            ));
        }
        Ok(out)
    }

    /// The clamp passes of each list of the frame, in order, and their
    /// results in [`RESULTS`] (by a run that keeps them).
    fn clamp_results(&mut self, report: &mut Report) -> Result<Vec<Vec<Clamp>>> {
        let psos = self.pipelines_named(CLAMP);
        let mut next = 0;
        let mut clamps = Vec::new();
        let mut submits = Vec::new();
        for s in &self.frame.submits {
            let mut lists = Vec::new();
            for &l in s.lists.iter().filter(|&&l| l != MISSING) {
                let cmds = self.commands[l as usize].clone();
                let found = edit::find_clamps(&cmds, &psos, &mut next);
                lists.push(edit::keep_clamped(cmds, &found));
                clamps.push(found);
            }
            submits.push(lists);
        }
        let n: usize = clamps.iter().map(Vec::len).sum();
        report.notes.push(format!(
            "--skip-clamps: {n} clamp passes, {} KB of arguments kept from a first run",
            next >> 10
        ));
        if n == 0 {
            // The clamp of `crate::indirect` rewrites the arguments in place
            // (root views 1 and 2); this finds the form that wrote a scratch
            // buffer (root view 3), which no capture of ours has.
            bail!(
                "--skip-clamps: no clamp pass that writes a scratch buffer in this capture (ours clamps the arguments in place): nothing to skip"
            );
        }
        self.results = Some(
            gpu::buffer(
                &self.device,
                D3D12_HEAP_TYPE_DEFAULT,
                next,
                D3D12_RESOURCE_FLAG_NONE,
            )?
            .0,
        );
        let built = self.build(&submits, &Options::default())?;
        self.restore(true)?;
        self.send(&built, &Options::default())?;
        self.fresh = false;
        Ok(clamps)
    }

    /// Makes the lists of all submissions, and before each one's the copies
    /// of what the CPU wrote.
    fn build(&self, submits: &[Vec<Vec<Cmd>>], o: &Options) -> Result<Sends> {
        // Room for the timestamps of every command that has one.
        let count: usize = submits
            .iter()
            .flatten()
            .map(|c| {
                2 + if o.detailed {
                    c.iter()
                        .filter(|c| c.works() || matches!(c, Cmd::Barriers { .. }))
                        .count()
                } else {
                    0
                }
            })
            .sum::<usize>()
            + 2 * submits.len();
        let mut heap: Option<ID3D12QueryHeap> = None;
        let desc = D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
            Count: count.max(1) as u32,
            NodeMask: 0,
        };
        // SAFETY: plain creation.
        unsafe { self.device.CreateQueryHeap(&desc, &mut heap)? };
        let heap = heap.context("no timestamps")?;
        let (back, data) = gpu::buffer(
            &self.device,
            D3D12_HEAP_TYPE_READBACK,
            count.max(1) as u64 * 8,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        // A run that ends early (`until`) takes no later submission's CPU writes: they are
        // of what runs after it.
        let stop = o.until.and_then(|(list, _)| {
            let mut lists = 0;
            self.frame.submits.iter().position(|s| {
                lists += s.lists.iter().filter(|&&l| l != MISSING).count() as u32;
                lists > list
            })
        });
        let mut next = 0u32;
        let mut steps = Vec::new();
        for (i, lists) in submits.iter().enumerate() {
            let parts = self
                .delta_parts
                .get(i)
                .filter(|p| !p.is_empty())
                .filter(|_| stop.is_none_or(|s| i <= s));
            let delta = match (parts, &self.deltas) {
                (Some(parts), Some(from)) => {
                    let open = self.open(&heap, &mut next)?;
                    // SAFETY: an open list; live buffers.
                    unsafe {
                        let mut seen = HashSet::new();
                        let mut after = Vec::new();
                        let mut merges = Vec::new();
                        for (d, at) in parts {
                            let Some(ob) = self.objects.get(&d.res) else {
                                continue;
                            };
                            if self.merging && self.card_writes.contains(&d.res) {
                                merges.push((d.res, d.at, *at, d.len));
                                continue;
                            }
                            open.1.CopyBufferRegion(&ob.res, d.at, from, *at, d.len);
                            if seen.insert(d.res) {
                                // Back to the common state by itself, for
                                // lists in the same submission.
                                after.push(gpu::transition(&ob.res, ALL, COPY_DEST, COMMON));
                            }
                        }
                        barriers(&open.1, &after);
                        if !merges.is_empty() {
                            self.wait_for_all(&open.1);
                            self.merge_all(&open.1, from.GetGPUVirtualAddress(), &merges);
                            self.wait_for_all(&open.1);
                        }
                    }
                    Some(self.close(open, &heap, &mut next, Vec::new())?)
                }
                _ => None,
            };
            let mut built = Vec::new();
            for cmds in lists {
                let open = self.open(&heap, &mut next)?;
                let stamps = self.translate(
                    &open.1,
                    cmds,
                    i,
                    o.detailed.then_some((&heap, &mut next)),
                    o.wait_all,
                );
                built.push(self.close(open, &heap, &mut next, stamps)?);
            }
            steps.push((delta, built));
        }
        // Between submissions that are sent as one: everything waits. A list
        // each: one cannot stand twice in a submission.
        let mut joints = Vec::new();
        if o.one_submit {
            for _ in 0..2 * submits.len() {
                let open = self.plain_list()?;
                // SAFETY: an open list.
                unsafe {
                    self.wait_for_all(&open.1);
                    open.1.Close()?;
                }
                joints.push(open);
            }
        }
        // Named for the breadcrumbs of a lost card (`lost_report`).
        if o.breadcrumbs {
            let mut n = 0;
            for (i, (delta, lists)) in steps.iter().enumerate() {
                let name = |l: &Built, text: String| {
                    // SAFETY: a plain call on a live list.
                    let _ = unsafe { l.list.SetName(&windows::core::HSTRING::from(text)) };
                };
                if let Some(d) = delta {
                    name(d, format!("what the CPU wrote before submission {i}"));
                }
                for l in lists {
                    name(l, format!("list {n}"));
                    n += 1;
                }
            }
        }
        let resolve = {
            let open = self.plain_list()?;
            // SAFETY: an open list; `next` queries were written.
            unsafe {
                open.1.ResolveQueryData(
                    &heap,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    0,
                    next.max(1),
                    &back,
                    0,
                );
                open.1.Close()?;
            }
            open
        };
        Ok(Sends {
            steps,
            joints,
            resolve,
            _heap: heap,
            _back: back,
            data: data as usize,
            count: next,
        })
    }

    /// Records a wait for everything before, with all caches written out.
    ///
    /// # Safety
    /// An open list.
    unsafe fn wait_for_all(&self, list: &ID3D12GraphicsCommandList) {
        // An aliasing barrier on nothing waits for all work before it and
        // writes out every cache (legacy barriers; no capability asked).
        // SAFETY: the caller's.
        unsafe { list.ResourceBarrier(&[alias(), uav_barrier(None)]) };
    }

    fn plain_list(&self) -> Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)> {
        // SAFETY: plain creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                None,
            )?;
            Ok((allocator, list))
        }
    }

    fn open(
        &self,
        heap: &ID3D12QueryHeap,
        next: &mut u32,
    ) -> Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList, u32)> {
        let (allocator, list) = self.plain_list()?;
        // SAFETY: an open list; a query of the heap.
        unsafe { list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, *next) };
        *next += 1;
        Ok((allocator, list, *next - 1))
    }

    fn close(
        &self,
        (allocator, list, first): (ID3D12CommandAllocator, ID3D12GraphicsCommandList, u32),
        heap: &ID3D12QueryHeap,
        next: &mut u32,
        stamps: Vec<Stamp>,
    ) -> Result<Built> {
        // SAFETY: as above.
        unsafe {
            list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, *next);
            list.Close()
                .context("a list of the frame could not be recorded again")?;
        }
        *next += 1;
        Ok(Built {
            _allocator: allocator,
            list,
            first,
            last: *next - 1,
            stamps,
        })
    }

    /// Records commands into a list, in submission `submit`.
    fn translate(
        &self,
        list: &ID3D12GraphicsCommandList,
        cmds: &[Cmd],
        submit: usize,
        mut stamp: Option<(&ID3D12QueryHeap, &mut u32)>,
        wait: bool,
    ) -> Vec<Stamp> {
        let version = self.version_of.get(submit).copied().unwrap_or(0);
        let clamps = self.pipelines_named(CLAMP);
        let mut compares = self.pipelines_named(COMPARE);
        compares.extend(self.pipelines_named(COMPARE_BATCH));
        let mesh: HashSet<u32> = self
            .frame
            .pipelines
            .iter()
            .filter(|p| p.parts.iter().any(|part| matches!(part, wire::Part::Code { kind, .. } if *kind == D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS.0)))
            .map(|p| p.id)
            .collect();
        let dispatches: HashSet<u32> = self
            .frame
            .signatures
            .iter()
            .filter(|s| {
                s.args
                    .iter()
                    .any(|a| a[0] == D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH.0 as u32)
            })
            .map(|s| s.id)
            .collect();
        let mut stamps = Vec::new();
        let mut bound = NONE;
        // What the compute side has bound.
        let mut compute: Vec<Cmd> = Vec::new();
        for (number, c) in cmds.iter().enumerate() {
            if let Cmd::Pipeline { pso } = c {
                bound = *pso;
            }
            let merged = self.merged_copy(c);
            if let Some((from, what)) = merged {
                // SAFETY: an open list; live buffers; what the compute side
                // of it had bound is bound again.
                unsafe {
                    self.wait_for_all(list);
                    self.merge_all(list, from, &[what]);
                    self.wait_for_all(list);
                    for c in &compute {
                        self.command(list, c, version);
                    }
                }
            } else {
                // SAFETY: an open list; the objects are the frame's, alive
                // with the player; commands the host recorded the same way.
                unsafe { self.command(list, c, version) };
            }
            match c {
                Cmd::RootSignature {
                    graphics: false, ..
                } => {
                    compute.retain(|c| matches!(c, Cmd::Pipeline { .. }));
                    compute.push(c.clone());
                }
                Cmd::Pipeline { .. } => {
                    compute.retain(|c| !matches!(c, Cmd::Pipeline { .. }));
                    compute.push(c.clone());
                }
                Cmd::Table {
                    graphics: false, ..
                }
                | Cmd::Constants {
                    graphics: false, ..
                }
                | Cmd::RootView {
                    graphics: false, ..
                } => compute.push(c.clone()),
                _ => {}
            }
            if wait && c.works() {
                // SAFETY: an open list.
                unsafe { self.wait_for_all(list) };
            }
            let timed = c.works() || matches!(c, Cmd::Barriers { .. });
            if timed && let Some((heap, next)) = &mut stamp {
                // SAFETY: as above.
                unsafe { list.EndQuery(*heap, D3D12_QUERY_TYPE_TIMESTAMP, **next) };
                let category = match c {
                    Cmd::Barriers { .. } => "barriers",
                    Cmd::Dispatch { .. } if clamps.contains(&bound) => "argument clamps (ours)",
                    Cmd::Dispatch { .. } if compares.contains(&bound) => {
                        "hash and compare passes (ours)"
                    }
                    Cmd::Dispatch { .. } => "dispatches",
                    Cmd::Indirect { signature, .. } if dispatches.contains(signature) => {
                        "indirect dispatches"
                    }
                    Cmd::Indirect { .. } if mesh.contains(&bound) => "indirect mesh draws",
                    Cmd::Indirect { .. } => "indirect draws",
                    Cmd::Draw { .. } | Cmd::DrawIndexed { .. } | Cmd::DispatchMesh { .. } => {
                        "draws"
                    }
                    Cmd::ClearDepth { .. } | Cmd::ClearTarget { .. } | Cmd::Discard { .. } => {
                        "clears"
                    }
                    Cmd::Resolve { .. } | Cmd::ResolveRegion { .. } => "resolves",
                    _ => self.copy_kind(c),
                };
                let runs = match c {
                    c if c.runs_shaders() => bound,
                    // Copies to textures by what they go to.
                    Cmd::CopyResource { dst, .. }
                    | Cmd::CopyTexture {
                        dst: Loc::Sub { res: dst, .. },
                        ..
                    } => COPY_TO | dst,
                    _ => NONE,
                };
                stamps.push((**next as usize, category, runs, number as u32));
                **next += 1;
            }
        }
        stamps
    }

    /// Which copies a copy is counted with: by the memory it crosses.
    fn copy_kind(&self, c: &Cmd) -> &'static str {
        let pc = |id: u32| {
            self.objects.get(&id).is_some_and(|o| {
                matches!(&self.frame.resources[o.index].place,
                    Place::Committed { props, .. } if gpu::seen(props) != Seen::No)
            })
        };
        let res = |l: &Loc| match l {
            Loc::Sub { res, .. } | Loc::Placed { res, .. } => *res,
        };
        match c {
            Cmd::CopyBuffer { dst, src, .. } => match (pc(*dst), pc(*src)) {
                (false, true) => "copies of buffers, PC to card",
                (true, false) => "copies of buffers, card to PC",
                (true, true) => "copies of buffers, PC to PC",
                (false, false) => "copies of buffers, card to card",
            },
            Cmd::CopyTexture { dst, src, .. } => match (pc(res(dst)), pc(res(src))) {
                (false, true) => "copies of textures, PC to card",
                (true, _) => "copies of textures, to the PC",
                (false, false) => "copies of textures, card to card",
            },
            Cmd::CopyResource { .. } => "copies of whole resources",
            _ => "copies",
        }
    }

    unsafe fn command(&self, l: &ID3D12GraphicsCommandList, c: &Cmd, version: usize) {
        let res = |id: u32| self.resource(id);
        let view = |s: &Slot| self.targets.get(s).copied().unwrap_or_default();
        // SAFETY: the caller's.
        unsafe {
            match c {
                Cmd::Draw {
                    vertices,
                    instances,
                    first,
                    first_instance,
                } => l.DrawInstanced(*vertices, *instances, *first, *first_instance),
                Cmd::DrawIndexed {
                    indices,
                    instances,
                    first,
                    base,
                    first_instance,
                } => {
                    l.DrawIndexedInstanced(*indices, *instances, *first, *base, *first_instance);
                }
                Cmd::Dispatch { groups } => l.Dispatch(groups[0], groups[1], groups[2]),
                Cmd::DispatchMesh { groups } => {
                    if let Ok(l) = l.cast::<ID3D12GraphicsCommandList6>() {
                        l.DispatchMesh(groups[0], groups[1], groups[2]);
                    }
                }
                Cmd::CopyBuffer {
                    dst,
                    dst_at,
                    src,
                    src_at,
                    len,
                } => {
                    if let (Some(dst), Some(src)) = (res(*dst), res(*src)) {
                        l.CopyBufferRegion(dst, *dst_at, src, *src_at, *len);
                    }
                }
                Cmd::CopyTexture { dst, at, src, part } => {
                    let side = |loc: &Loc| match loc {
                        Loc::Sub { res: id, sub } => Some(gpu::sub_location(res(*id)?, *sub)),
                        Loc::Placed {
                            res: id,
                            offset,
                            format,
                            size,
                            pitch,
                        } => {
                            let f = D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT(*format),
                                Width: size[0],
                                Height: size[1],
                                Depth: size[2],
                                RowPitch: *pitch,
                            };
                            Some(gpu::placed_location(
                                res(*id)?,
                                D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                    Offset: *offset,
                                    Footprint: f,
                                },
                            ))
                        }
                    };
                    if let (Some(dst), Some(src)) = (side(dst), side(src)) {
                        let part = part.map(|p| D3D12_BOX {
                            left: p[0],
                            top: p[1],
                            front: p[2],
                            right: p[3],
                            bottom: p[4],
                            back: p[5],
                        });
                        l.CopyTextureRegion(
                            &dst,
                            at[0],
                            at[1],
                            at[2],
                            &src,
                            part.as_ref().map(|p| p as *const _),
                        );
                    }
                }
                Cmd::CopyResource { dst, src } => {
                    if let (Some(dst), Some(src)) = (res(*dst), res(*src)) {
                        l.CopyResource(dst, src);
                    }
                }
                Cmd::Resolve {
                    dst,
                    dst_sub,
                    src,
                    src_sub,
                    format,
                } => {
                    if let (Some(dst), Some(src)) = (res(*dst), res(*src)) {
                        l.ResolveSubresource(dst, *dst_sub, src, *src_sub, DXGI_FORMAT(*format));
                    }
                }
                Cmd::ResolveRegion {
                    dst,
                    dst_sub,
                    at,
                    src,
                    src_sub,
                    part,
                    format,
                    mode,
                } => {
                    if let (Some(dst), Some(src), Ok(l)) =
                        (res(*dst), res(*src), l.cast::<ID3D12GraphicsCommandList1>())
                    {
                        let part = part.map(to_rect);
                        let part = part.as_ref().map(|r| r as *const _);
                        l.ResolveSubresourceRegion(
                            dst,
                            *dst_sub,
                            at[0],
                            at[1],
                            src,
                            *src_sub,
                            part,
                            DXGI_FORMAT(*format),
                            D3D12_RESOLVE_MODE(*mode),
                        );
                    }
                }
                Cmd::Topology { kind } => l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(*kind)),
                Cmd::Viewports { all } => {
                    let all: Vec<D3D12_VIEWPORT> = all
                        .iter()
                        .map(|v| D3D12_VIEWPORT {
                            TopLeftX: v[0],
                            TopLeftY: v[1],
                            Width: v[2],
                            Height: v[3],
                            MinDepth: v[4],
                            MaxDepth: v[5],
                        })
                        .collect();
                    l.RSSetViewports(&all);
                }
                Cmd::Scissors { all } => {
                    l.RSSetScissorRects(&all.iter().map(|r| to_rect(*r)).collect::<Vec<_>>())
                }
                Cmd::BlendFactor { factor } => l.OMSetBlendFactor(factor.as_ref()),
                Cmd::StencilRef { value } => l.OMSetStencilRef(*value),
                Cmd::DepthBounds { min, max } => {
                    if let Ok(l) = l.cast::<ID3D12GraphicsCommandList1>() {
                        l.OMSetDepthBounds(*min, *max);
                    }
                }
                Cmd::Pipeline { pso } => {
                    if let Some(p) = self.pipelines.get(pso) {
                        l.SetPipelineState(p);
                    }
                }
                Cmd::Barriers { all } => {
                    let all: Vec<D3D12_RESOURCE_BARRIER> =
                        all.iter().filter_map(|b| self.barrier(b)).collect();
                    barriers(l, &all);
                }
                Cmd::Heaps { heaps } => {
                    let all: Vec<Option<ID3D12DescriptorHeap>> = heaps
                        .iter()
                        .filter_map(|id| {
                            Some(Some(self.descriptors.get(id)?.0.get(version)?.heap.clone()))
                        })
                        .collect();
                    l.SetDescriptorHeaps(&all);
                }
                Cmd::RootSignature { graphics, root: id } => {
                    let root = self.roots.get(id);
                    if *graphics {
                        l.SetGraphicsRootSignature(root)
                    } else {
                        l.SetComputeRootSignature(root)
                    }
                    // `Options::marks`: the bitmap, bound as the signature is
                    // set (no command is added: the numbers hold).
                    if let Some(&param) = self.mark_params.get(id)
                        && let Some(bitmap) = self.marks_bitmap
                    {
                        let va = self.va(&Va::At { res: bitmap, offset: 0 });
                        if *graphics {
                            l.SetGraphicsRootUnorderedAccessView(param, va);
                        } else {
                            l.SetComputeRootUnorderedAccessView(param, va);
                        }
                    }
                }
                Cmd::Table {
                    graphics,
                    param,
                    heap,
                    slot,
                } => {
                    if let Some((versions, step)) = self.descriptors.get(heap)
                        && let Some(v) = versions.get(version)
                    {
                        let at = D3D12_GPU_DESCRIPTOR_HANDLE {
                            ptr: v.gpu + u64::from(*slot) * step,
                        };
                        if *graphics {
                            l.SetGraphicsRootDescriptorTable(*param, at)
                        } else {
                            l.SetComputeRootDescriptorTable(*param, at)
                        }
                    }
                }
                Cmd::Constants {
                    graphics,
                    param,
                    offset,
                    values,
                } => {
                    let (n, data) = (values.len() as u32, values.as_ptr().cast());
                    if *graphics {
                        l.SetGraphicsRoot32BitConstants(*param, n, data, *offset);
                    } else {
                        l.SetComputeRoot32BitConstants(*param, n, data, *offset);
                    }
                }
                Cmd::RootView {
                    graphics,
                    kind,
                    param,
                    va,
                } => {
                    let va = self.va(va);
                    match (*kind, *graphics) {
                        (slot::CBV, true) => l.SetGraphicsRootConstantBufferView(*param, va),
                        (slot::CBV, false) => l.SetComputeRootConstantBufferView(*param, va),
                        (slot::SRV, true) => l.SetGraphicsRootShaderResourceView(*param, va),
                        (slot::SRV, false) => l.SetComputeRootShaderResourceView(*param, va),
                        (_, true) => l.SetGraphicsRootUnorderedAccessView(*param, va),
                        (_, false) => l.SetComputeRootUnorderedAccessView(*param, va),
                    }
                }
                Cmd::IndexBuffer { view } => {
                    let v = view
                        .as_ref()
                        .map(|(va, size, format)| D3D12_INDEX_BUFFER_VIEW {
                            BufferLocation: self.va(va),
                            SizeInBytes: *size,
                            Format: DXGI_FORMAT(*format),
                        });
                    l.IASetIndexBuffer(v.as_ref().map(|v| v as *const _));
                }
                Cmd::VertexBuffers {
                    start,
                    views,
                    count,
                } => match views {
                    Some(views) => {
                        let all: Vec<D3D12_VERTEX_BUFFER_VIEW> = views
                            .iter()
                            .map(|(va, size, stride)| D3D12_VERTEX_BUFFER_VIEW {
                                BufferLocation: self.va(va),
                                SizeInBytes: *size,
                                StrideInBytes: *stride,
                            })
                            .collect();
                        l.IASetVertexBuffers(*start, Some(&all));
                    }
                    None => l.IASetVertexBuffers(
                        *start,
                        Some(&vec![D3D12_VERTEX_BUFFER_VIEW::default(); *count as usize]),
                    ),
                },
                Cmd::Targets { colors, depth } => {
                    let colors: Vec<D3D12_CPU_DESCRIPTOR_HANDLE> =
                        colors.iter().map(view).collect();
                    let depth = depth.as_ref().map(view);
                    l.OMSetRenderTargets(
                        colors.len() as u32,
                        (!colors.is_empty()).then_some(colors.as_ptr()),
                        false,
                        depth.as_ref().map(|d| d as *const _),
                    );
                }
                Cmd::ClearDepth {
                    view: v,
                    flags,
                    depth,
                    stencil,
                    rects,
                } => {
                    let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                    let rects = (!rects.is_empty()).then_some(&rects[..]);
                    if self.objects.contains_key(&v.res) {
                        l.ClearDepthStencilView(
                            view(v),
                            D3D12_CLEAR_FLAGS(*flags),
                            *depth,
                            *stencil,
                            rects,
                        );
                    }
                }
                Cmd::ClearTarget {
                    view: v,
                    color,
                    rects,
                } => {
                    let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                    let rects = (!rects.is_empty()).then_some(&rects[..]);
                    if self.objects.contains_key(&v.res) {
                        l.ClearRenderTargetView(view(v), color, rects);
                    }
                }
                Cmd::ClearUav {
                    heap,
                    slot,
                    view: v,
                    res: id,
                    values,
                    float,
                    rects,
                } => {
                    let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                    let gpu = self
                        .descriptors
                        .get(heap)
                        .and_then(|(versions, step)| Some((versions.get(version)?, step)))
                        .map(|(v, step)| D3D12_GPU_DESCRIPTOR_HANDLE {
                            ptr: v.gpu + u64::from(*slot) * step,
                        });
                    if let (Some(gpu), Some(r)) = (gpu, res(*id)) {
                        if *float {
                            let values = values.map(f32::from_bits);
                            l.ClearUnorderedAccessViewFloat(gpu, view(v), r, &values, &rects);
                        } else {
                            l.ClearUnorderedAccessViewUint(gpu, view(v), r, values, &rects);
                        }
                    }
                }
                Cmd::Discard {
                    res: id,
                    rects,
                    subs,
                } => {
                    if let Some(r) = res(*id) {
                        let rects: Vec<RECT> = rects.iter().map(|r| to_rect(*r)).collect();
                        let region = subs.map(|s| D3D12_DISCARD_REGION {
                            NumRects: rects.len() as u32,
                            pRects: if rects.is_empty() {
                                std::ptr::null()
                            } else {
                                rects.as_ptr()
                            },
                            FirstSubresource: s[0],
                            NumSubresources: s[1],
                        });
                        l.DiscardResource(r, region.as_ref().map(|r| r as *const _));
                    }
                }
                Cmd::BeginQuery { heap, kind, index } => {
                    if let Some(h) = self.queries.get(heap) {
                        l.BeginQuery(h, D3D12_QUERY_TYPE(*kind), *index);
                    }
                }
                Cmd::EndQuery { heap, kind, index } => {
                    if let Some(h) = self.queries.get(heap) {
                        l.EndQuery(h, D3D12_QUERY_TYPE(*kind), *index);
                    }
                }
                Cmd::ResolveQuery {
                    heap,
                    kind,
                    first,
                    count,
                    dst,
                    at,
                } => {
                    if let (Some(h), Some(dst)) = (self.queries.get(heap), res(*dst)) {
                        l.ResolveQueryData(h, D3D12_QUERY_TYPE(*kind), *first, *count, dst, *at);
                    }
                }
                Cmd::Indirect {
                    signature,
                    most,
                    args,
                    at,
                    count,
                    count_at,
                } => {
                    if let (Some(s), Some(a)) = (self.signatures.get(signature), res(*args)) {
                        l.ExecuteIndirect(s, *most, a, *at, res(*count), *count_at);
                    }
                }
                Cmd::WriteImmediate { all } => {
                    if let Ok(l) = l.cast::<ID3D12GraphicsCommandList2>() {
                        let all: Vec<&(Va, u32, i32)> =
                            all.iter().filter(|(va, _, _)| self.va(va) != 0).collect();
                        let params: Vec<D3D12_WRITEBUFFERIMMEDIATE_PARAMETER> = all
                            .iter()
                            .map(|(va, v, _)| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                                Dest: self.va(va),
                                Value: *v,
                            })
                            .collect();
                        let modes: Vec<D3D12_WRITEBUFFERIMMEDIATE_MODE> = all
                            .iter()
                            .map(|(_, _, m)| D3D12_WRITEBUFFERIMMEDIATE_MODE(*m))
                            .collect();
                        if !params.is_empty() {
                            l.WriteBufferImmediate(
                                params.len() as u32,
                                params.as_ptr(),
                                Some(modes.as_ptr()),
                            );
                        }
                    }
                }
            }
        }
    }

    fn barrier(&self, b: &Barrier) -> Option<D3D12_RESOURCE_BARRIER> {
        Some(match b {
            Barrier::Transition {
                flags,
                res,
                sub,
                before,
                after,
            } => {
                let mut t =
                    gpu::transition(self.resource(*res)?, *sub, *before as u32, *after as u32);
                t.Flags = D3D12_RESOURCE_BARRIER_FLAGS(*flags);
                t
            }
            Barrier::Uav { flags, res } => {
                let mut u = uav_barrier(if *res == NONE {
                    None
                } else {
                    Some(self.resource(*res)?)
                });
                u.Flags = D3D12_RESOURCE_BARRIER_FLAGS(*flags);
                u
            }
            Barrier::Alias {
                flags,
                before,
                after,
            } => {
                let side = |id: &u32| -> std::mem::ManuallyDrop<Option<ID3D12Resource>> {
                    // SAFETY: a borrowed pointer (or none) never released.
                    self.resource(*id)
                        .map_or(std::mem::ManuallyDrop::new(None), |r| unsafe {
                            std::mem::transmute_copy(r)
                        })
                };
                D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                    Flags: D3D12_RESOURCE_BARRIER_FLAGS(*flags),
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                            pResourceBefore: side(before),
                            pResourceAfter: side(after),
                        }),
                    },
                }
            }
        })
    }

    /// With `--breadcrumbs`, after the card was lost: the faulting address
    /// and the resource it lies in, and each list that did not finish
    /// (numbered as `--listing` numbers them) with the command it stopped
    /// at. Empty without breadcrumbs.
    fn lost_report(&self) -> String {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return String::new();
        };
        let mut text = String::new();
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            match dred.GetPageFaultAllocationOutput1() {
                Ok(fault) if fault.PageFaultVA != 0 => {
                    let va = fault.PageFaultVA;
                    let within = self
                        .objects
                        .iter()
                        .filter(|(_, o)| o.va != 0 && o.va <= va)
                        .max_by_key(|(_, o)| o.va)
                        .map(|(id, o)| {
                            let size = self.frame.resources[o.index].desc.width;
                            let inside = if va - o.va < size { "in" } else { "past the end of" };
                            format!("{inside} resource {id} at {:#x} ({size} bytes)", va - o.va)
                        })
                        .unwrap_or_else(|| "below every buffer".into());
                    text.push_str(&format!("\n  page fault at {va:#x}: {within}"));
                }
                Ok(_) => text.push_str("\n  no page fault reported"),
                Err(e) => text.push_str(&format!("\n  no page fault data ({e})")),
            }
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("\n  no breadcrumbs ({e}): run with --breadcrumbs"));
                    return text;
                }
            };
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                node = p.pNext;
                let count = p.BreadcrumbCount;
                let done = if p.pLastBreadcrumbValue.is_null() { 0 } else { *p.pLastBreadcrumbValue };
                if done >= count {
                    continue;
                }
                let list = if p.pCommandListDebugNameW.is_null() {
                    "a list of the replay's own".to_string()
                } else {
                    p.pCommandListDebugNameW.to_string().unwrap_or_default()
                };
                let ops = std::slice::from_raw_parts(p.pCommandHistory, count as usize);
                let at = ops.get(done as usize).map_or("?".into(), |op| format!("{op:?}"));
                // Which draw or dispatch it is, counted as `--listing` counts commands of a kind.
                let same = ops[..done as usize].iter().filter(|op| Some(*op) == ops.get(done as usize)).count();
                text.push_str(&format!(
                    "\n  {list}: stopped at breadcrumb {done} of {count}: {at} (the {}th of its kind)",
                    same + 1
                ));
            }
        }
        text
    }

    /// Sends the frame, waits for it, and reads the timestamps.
    /// The rewritten heaps (`Rewrite`) made as submission `submit` reads
    /// them. The card must not be running what reads them.
    fn views_for(&mut self, submit: usize) -> Result<()> {
        if self.rewrites.is_empty() {
            return Ok(());
        }
        let v = self.version_of.get(submit).copied().unwrap_or(0);
        if v == self.applied {
            return Ok(());
        }
        let back = v < self.applied;
        let since = if back { 0 } else { self.applied };
        // SAFETY: slots of live heaps the card is not reading.
        unsafe {
            for r in &self.rewrites {
                let to = r.visible.GetCPUDescriptorHandleForHeapStart();
                if back {
                    let from = r.base.GetCPUDescriptorHandleForHeapStart();
                    self.device.CopyDescriptorsSimple(r.count, to, from, r.kind);
                }
                for (_, staged, slots) in r.changes.iter().filter(|c| c.0 > since && c.0 <= v) {
                    let from = staged.GetCPUDescriptorHandleForHeapStart();
                    for (j, &i) in slots.iter().enumerate() {
                        self.device.CopyDescriptorsSimple(
                            1,
                            D3D12_CPU_DESCRIPTOR_HANDLE {
                                ptr: to.ptr + i as usize * r.step,
                            },
                            D3D12_CPU_DESCRIPTOR_HANDLE {
                                ptr: from.ptr + j * r.step,
                            },
                            r.kind,
                        );
                    }
                }
            }
        }
        self.applied = v;
        Ok(())
    }

    fn send(&mut self, s: &Sends, o: &Options) -> Result<Vec<u64>> {
        let cast = |l: &ID3D12GraphicsCommandList| l.cast::<ID3D12CommandList>().map(Some);
        let mut submissions: Vec<Vec<Option<ID3D12CommandList>>> = Vec::new();
        // The frame's submission each is part of.
        let mut of: Vec<usize> = Vec::new();
        for (i, (delta, lists)) in s.steps.iter().enumerate() {
            if let Some(d) = delta {
                submissions.push(vec![cast(&d.list)?]);
                of.push(i);
            }
            let mut all = Vec::new();
            for l in lists {
                all.push(cast(&l.list)?);
            }
            if !all.is_empty() {
                submissions.push(all);
                of.push(i);
            }
        }
        if o.one_submit {
            // One submission sees the rewritten heaps as at its start.
            of = vec![0];
            let mut all = Vec::new();
            for (i, lists) in submissions.into_iter().enumerate() {
                if i > 0
                    && let Some(joint) = s.joints.get(i)
                {
                    all.push(cast(&joint.1)?);
                }
                all.extend(lists);
            }
            submissions = vec![all];
        }
        // SAFETY: closed lists whose last run has finished.
        unsafe {
            for (all, &i) in submissions.iter().zip(&of) {
                if !self.rewrites.is_empty()
                    && self.version_of.get(i).copied().unwrap_or(0) != self.applied
                {
                    self.worker.idle()?;
                    self.views_for(i)?;
                }
                if !o.wait_lists {
                    self.worker.queue.ExecuteCommandLists(all);
                    if o.pace > 0.0 {
                        let until = Instant::now() + std::time::Duration::from_secs_f64(o.pace / 1e3);
                        while Instant::now() < until {
                            std::thread::yield_now();
                        }
                    }
                    continue;
                }
                for l in all {
                    self.worker.queue.ExecuteCommandLists(std::slice::from_ref(l));
                    self.worker.idle()?;
                }
            }
            self.worker
                .queue
                .ExecuteCommandLists(&[cast(&s.resolve.1)?]);
        }
        if let Err(e) = self.worker.idle() {
            let report = self.lost_report();
            return Err(anyhow::Error::new(e).context(format!("the card was lost running the frame{report}")));
        }
        // SAFETY: the mapping of `count` resolved timestamps.
        Ok(unsafe { std::slice::from_raw_parts(s.data as *const u64, s.count as usize) }.to_vec())
    }

    /// Runs the frame as the options say.
    pub fn run(&mut self, o: &Options) -> Result<Report> {
        let mut made = self.prepare(o)?;
        let presenter = o.present.then(|| Presenter::new(&self.worker.queue)).transpose()?;
        let mut stamps = Vec::new();
        for _ in 0..o.loops.max(1) {
            stamps.push(self.once(o, &mut made)?);
            if let Some(p) = &presenter {
                p.present();
            }
        }
        self.finish(o, made, &stamps)
    }

    /// The lists for a run as the options say.
    fn prepare(&mut self, o: &Options) -> Result<(Sends, Report)> {
        let mut report = Report {
            notes: self.notes.clone(),
            ..Default::default()
        };
        self.set_merging(self.merges(o))?;
        let clamps = if o.skip_clamps {
            self.clamp_results(&mut report)?
        } else {
            Vec::new()
        };
        let submits = self.edited(o, &mut report, &clamps)?;
        Ok((self.build(&submits, o)?, report))
    }

    /// One run of the frame, noted in the report; its timestamps.
    fn once(&mut self, o: &Options, (built, report): &mut (Sends, Report)) -> Result<Vec<u64>> {
        self.restore(o.restore)?;
        self.fresh = false;
        // A card lost between submissions (a wait inside) is reported as
        // one lost at the end is: page fault and breadcrumbs.
        let stamps = self.send(built, o).map_err(|e| {
            let said = format!("{e:#}").contains("the card was lost");
            // SAFETY: a plain query of a live device.
            if !said && unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                e.context(format!("the card was lost running the frame{}", self.lost_report()))
            } else {
                e
            }
        })?;
        if let Some((db, _, hash, _)) = self.picture_now()? {
            report.pictures.push((db, hash));
        }
        let ms = |a: u32, b: u32| {
            stamps[b as usize].saturating_sub(stamps[a as usize]) as f64 * 1e3 / self.frequency
        };
        let lists: Vec<&Built> = built.steps.iter().flat_map(|(_, l)| l).collect();
        let (Some(first), Some(last)) = (lists.first(), lists.last()) else {
            bail!("no lists to run");
        };
        let delta = built.steps.iter().filter_map(|(d, _)| d.as_ref());
        report.delta_ms.push(
            delta
                .filter(|d| d.first > first.first)
                .map(|d| ms(d.first, d.last))
                .sum(),
        );
        report.frame_ms.push(ms(first.first, last.last));
        let each = |l: &[Built]| match (l.first(), l.last()) {
            (Some(a), Some(b)) => ms(a.first, b.last),
            _ => 0.0,
        };
        report.submits = built
            .steps
            .iter()
            .map(|(_, l)| (l.len(), each(l)))
            .collect();
        report
            .busy_ms
            .push(report.submits.iter().map(|s| s.1).sum());
        Ok(stamps)
    }

    /// The report after the last run.
    fn finish(&mut self, o: &Options, (built, mut report): (Sends, Report), stamps: &[Vec<u64>]) -> Result<Report> {
        if o.detailed {
            self.detail(&built, stamps, o, &mut report);
        }
        if self.merging {
            let notes = self.merge_notes(o.loops)?;
            report.notes.extend(notes);
        }
        self.picture(o, &mut report)?;
        if let Some(q) = &self.info {
            report.notes.extend(debug_messages(q));
        }
        Ok(report)
    }

    /// `command-times.txt` in the capture: each timed command of the last
    /// loop, `<list>:<command>` as in `--listing`, its own time in µs (from
    /// the end of the one before), its kind and pipeline. Which commands of
    /// a pipeline carry its sum.
    fn write_command_times(&self, built: &Sends, stamps: &[u64]) {
        use std::fmt::Write as _;
        let mut out = String::new();
        let lists = built.steps.iter().flat_map(|(_, l)| l);
        for (number, l) in lists.enumerate() {
            let mut before = stamps[l.first as usize];
            for &(at, kind, pso, command) in &l.stamps {
                let us = stamps[at].saturating_sub(before) as f64 * 1e6 / self.frequency;
                before = before.max(stamps[at]);
                let name = if pso == NONE || pso & COPY_TO != 0 {
                    String::new()
                } else {
                    self.pipeline_name(pso)
                };
                let _ = writeln!(out, "{number}:{command} {us:.1} {kind} {name}");
            }
        }
        let path = self.folder.join("command-times.txt");
        if let Err(e) = std::fs::write(&path, out) {
            tracing::warn!("{} could not be written: {e}", path.display());
        }
    }

    /// The time by command: the median of the loops, without the first (which
    /// is slower) where there are others.
    fn detail(&self, built: &Sends, stamps: &[Vec<u64>], o: &Options, report: &mut Report) {
        let mut kinds: BTreeMap<&str, (Vec<f64>, u32)> = BTreeMap::new();
        let mut shaders: HashMap<u32, (Vec<f64>, u32)> = HashMap::new();
        let loops = if stamps.len() > 2 { &stamps[1..] } else { stamps };
        for stamps in loops {
            let mut of_kind: BTreeMap<&str, (f64, u32)> = BTreeMap::new();
            let mut of_shader: HashMap<u32, (f64, u32)> = HashMap::new();
            for l in built.steps.iter().flat_map(|(_, l)| l) {
                let mut before = stamps[l.first as usize];
                for &(at, kind, pso, _) in &l.stamps {
                    let ms = stamps[at].saturating_sub(before) as f64 * 1e3 / self.frequency;
                    before = before.max(stamps[at]);
                    let k = of_kind.entry(kind).or_default();
                    *k = (k.0 + ms, k.1 + 1);
                    if pso != NONE {
                        let s = of_shader.entry(pso).or_default();
                        *s = (s.0 + ms, s.1 + 1);
                    }
                }
            }
            // The last loop's commands by their own time, barriers left out.
            let mut spread = vec![(0.0, 0u32); SPREAD.len()];
            for l in built.steps.iter().flat_map(|(_, l)| l) {
                let mut before = stamps[l.first as usize];
                for &(at, kind, _, _) in &l.stamps {
                    let ms = stamps[at].saturating_sub(before) as f64 * 1e3 / self.frequency;
                    before = before.max(stamps[at]);
                    if kind == "barriers" {
                        continue;
                    }
                    let band = SPREAD.iter().position(|&h| ms * 1e3 < h).unwrap_or(SPREAD.len() - 1);
                    spread[band] = (spread[band].0 + ms, spread[band].1 + 1);
                }
            }
            report.spread = spread;
            for (k, (ms, n)) in of_kind {
                let all = kinds.entry(k).or_default();
                all.0.push(ms);
                all.1 = n;
            }
            for (k, (ms, n)) in of_shader {
                let all = shaders.entry(k).or_default();
                all.0.push(ms);
                all.1 = n;
            }
        }
        if let Some(last) = stamps.last() {
            self.write_command_times(built, last);
        }
        let kinds = kinds.into_iter().map(|(k, (ms, n))| (k, (median(&ms), n)));
        let shaders = shaders.into_iter().map(|(k, (ms, n))| (k, (median(&ms), n)));
        report.categories = kinds
            .into_iter()
            .map(|(k, (ms, n))| (k.to_owned(), ms, n))
            .collect();
        report.categories.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut all: Vec<(f64, u32, u32)> = shaders
            .into_iter()
            .map(|(pso, (ms, n))| (ms, n, pso))
            .collect();
        all.sort_by(|a, b| b.0.total_cmp(&a.0));
        all.truncate(o.top);
        report.shaders = all
            .into_iter()
            .map(|(ms, n, pso)| {
                let name = match self.objects.get(&(pso & !COPY_TO)).filter(|_| pso & COPY_TO != 0) {
                    Some(o) => {
                        let r = &self.frame.resources[o.index];
                        format!("copies to #{} {}", pso & !COPY_TO, r.name)
                    }
                    None => self.pipeline_name(pso),
                };
                (ms, n, name)
            })
            .collect();
    }

    /// The presented picture as it is now: dB against the recorded one,
    /// whether its bytes are the same, its hash, and its pixels.
    fn picture_now(&mut self) -> Result<Option<(f64, bool, String, Vec<u8>)>> {
        let Some(p) = self.frame.presents.last().cloned() else {
            return Ok(None);
        };
        let Some(bytes) = self.contents(p.res)? else {
            return Ok(None);
        };
        let Some(rgb) = gpu::rgb(p.width, p.height, p.pitch, p.format, &bytes) else {
            return Ok(None);
        };
        let mut recorded = vec![0; bytes.len()];
        read_at(
            &File::open(self.folder.join("present.bin"))?,
            &mut recorded,
            p.file,
        )?;
        let was = gpu::rgb(p.width, p.height, p.pitch, p.format, &recorded).unwrap_or_default();
        let hash = blake3::hash(&rgb).to_hex().to_string();
        Ok(Some((
            gpu::psnr(&rgb, &was),
            rows_equal(&p, &bytes, &recorded),
            hash,
            rgb,
        )))
    }

    /// Saves the presented picture and compares it with the recorded one.
    fn picture(&mut self, o: &Options, report: &mut Report) -> Result<()> {
        let Some(p) = self.frame.presents.last().cloned() else {
            report.notes.push("no picture was presented".into());
            return Ok(());
        };
        let Some(bytes) = self.contents(p.res)? else {
            report
                .notes
                .push("the presented texture is not there".into());
            return Ok(());
        };
        let Some(rgb) = gpu::rgb(p.width, p.height, p.pitch, p.format, &bytes) else {
            report
                .notes
                .push("the presented format is not shown".into());
            return Ok(());
        };
        let path = o
            .image
            .clone()
            .unwrap_or_else(|| self.folder.join("replay.png"));
        std::fs::write(&path, crate::capture::png(p.width, p.height, &rgb))?;
        let mut recorded = vec![0; bytes.len()];
        read_at(
            &File::open(self.folder.join("present.bin"))?,
            &mut recorded,
            p.file,
        )?;
        let was = gpu::rgb(p.width, p.height, p.pitch, p.format, &recorded).unwrap_or_default();
        report.picture = Some((gpu::psnr(&rgb, &was), rows_equal(&p, &bytes, &recorded)));
        report.notes.push(format!(
            "picture {} (blake3 {}; recorded {})",
            path.display(),
            &blake3::hash(&rgb).to_hex()[..16],
            &blake3::hash(&was).to_hex()[..16]
        ));
        Ok(())
    }

    /// What a resource holds now (after a run): a buffer's bytes, or a
    /// texture's first subresource in its copyable layout.
    pub fn contents(&mut self, id: u32) -> Result<Option<Vec<u8>>> {
        self.contents_of(id, 0)
    }

    /// As [`Player::contents`], of a texture's subresource `sub`.
    pub fn contents_of(&mut self, id: u32, sub: u32) -> Result<Option<Vec<u8>>> {
        let Some(o) = self.objects.get(&id) else {
            return Ok(None);
        };
        let (res, r, subs) = (o.res.clone(), &self.frame.resources[o.index], o.subs);
        let desc = gpu::to_desc(&r.desc);
        let is_buffer = r.desc.dimension == D3D12_RESOURCE_DIMENSION_BUFFER.0;
        let states = if self.fresh { &self.start } else { &self.end };
        let state = states.get(&id).cloned().unwrap_or(vec![COMMON]);
        let (f, total) = if is_buffer {
            (Vec::new(), r.desc.width)
        } else {
            gpu::footprints(&self.device, &desc, sub, 1)
        };
        let (back, data) = gpu::buffer(
            &self.device,
            D3D12_HEAP_TYPE_READBACK,
            total,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        self.worker.run(|list| {
            if is_buffer {
                // SAFETY: an open list; live buffers.
                unsafe { list.CopyBufferRegion(&back, 0, &res, 0, total) };
            } else if state.len() == 1 || subs == 1 {
                read_sub(list, &res, sub, state[0], &back, f[0]);
            } else {
                let (mut before, mut after) = (Vec::new(), Vec::new());
                gpu::moves(&res, &state, &[COPY_SOURCE], &mut before);
                gpu::moves(&res, &[COPY_SOURCE], &state, &mut after);
                // SAFETY: an open list; live resources.
                unsafe { barriers(list, &before) };
                read_sub(list, &res, sub, COPY_SOURCE, &back, f[0]);
                // SAFETY: as above.
                unsafe { barriers(list, &after) };
            }
        })?;
        // SAFETY: the buffer's mapping; the copy into it has run.
        Ok(Some(
            unsafe { std::slice::from_raw_parts(data, total as usize) }.to_vec(),
        ))
    }

    /// The id of the resource of a name (tests).
    pub fn named(&self, name: &str) -> Option<u32> {
        self.frame
            .resources
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.id)
    }
}

/// Everything to send for a frame.
struct Sends {
    /// For each submission: the copies of what the CPU wrote, its lists.
    steps: Vec<(Option<Built>, Vec<Built>)>,
    joints: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>,
    resolve: (ID3D12CommandAllocator, ID3D12GraphicsCommandList),
    _heap: ID3D12QueryHeap,
    _back: ID3D12Resource,
    data: usize,
    count: u32,
}

fn rows_equal(p: &wire::Present, a: &[u8], b: &[u8]) -> bool {
    let texel = match p.format {
        9..=14 => 8,
        _ => 4,
    };
    (0..p.height as usize).all(|y| {
        let from = y * p.pitch as usize;
        let to = from + p.width as usize * texel;
        a.get(from..to) == b.get(from..to)
    })
}

fn to_rect(r: [i32; 4]) -> RECT {
    RECT {
        left: r[0],
        top: r[1],
        right: r[2],
        bottom: r[3],
    }
}

/// # Safety
/// An open list; barriers of live resources.
unsafe fn barriers(list: &ID3D12GraphicsCommandList, all: &[D3D12_RESOURCE_BARRIER]) {
    for some in all.chunks(1000) {
        // SAFETY: the caller's.
        unsafe { list.ResourceBarrier(some) };
    }
}

fn uav_barrier(res: Option<&ID3D12Resource>) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: a borrowed pointer (or none) never released.
                pResource: res.map_or(std::mem::ManuallyDrop::new(None), |r| unsafe {
                    std::mem::transmute_copy(r)
                }),
            }),
        },
    }
}

/// Any placed resource to any other: waits for all writes.
fn alias() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                pResourceBefore: std::mem::ManuallyDrop::new(None),
                pResourceAfter: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

fn read_at(file: &File, mut to: &mut [u8], mut at: u64) -> std::io::Result<()> {
    while !to.is_empty() {
        let n = file.seek_read(to, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        to = &mut to[n..];
        at += n as u64;
    }
    Ok(())
}

fn make_device(frame: &Frame, debug: bool, breadcrumbs: bool, warp: bool) -> Result<(ID3D12Device, Option<ID3D12InfoQueue>)> {
    // SAFETY: plain creation and queries.
    unsafe {
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| {
                    l.EnableDebugLayer();
                    // Every shader access checked on the card: very slow.
                    if std::env::var_os("VICTORY_REPLAY_GBV").is_some()
                        && let Ok(l) = l.cast::<ID3D12Debug1>()
                    {
                        l.SetEnableGPUBasedValidation(true);
                    }
                }),
                Err(e) => tracing::warn!("no debug layer: {e}"),
            }
        }
        if breadcrumbs {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            D3D12GetDebugInterface(&mut dred)?;
            if let Some(dred) = dred {
                dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
            }
        }
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let mut adapter = None;
        if warp {
            adapter = Some(factory.EnumWarpAdapter::<IDXGIAdapter1>()?);
        }
        for i in 0.. {
            if adapter.is_some() {
                break;
            }
            let Ok(a) = factory.EnumAdapters1(i) else {
                break;
            };
            let d = a.GetDesc1()?;
            // `VICTORY_REPLAY_VENDOR=<hex>`: the first adapter of that vendor instead of
            // the one recorded on (1002: AMD, whose waves can be the console's 64 lanes).
            let wanted = match std::env::var("VICTORY_REPLAY_VENDOR").ok().and_then(|v| u32::from_str_radix(v.trim(), 16).ok()) {
                Some(vendor) => d.VendorId == vendor,
                None => (d.VendorId, d.DeviceId) == (frame.vendor, frame.device),
            };
            if wanted {
                adapter = Some(a);
                break;
            }
        }
        if adapter.is_none() {
            tracing::warn!(
                "the adapter recorded on ({}) is not here: the default one is used",
                frame.adapter
            );
        }
        let mut device: Option<ID3D12Device> = None;
        match &adapter {
            Some(a) => D3D12CreateDevice(a, D3D_FEATURE_LEVEL_12_0, &mut device)?,
            None => D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?,
        }
        let device = device.context("no device")?;
        let info = device.cast::<ID3D12InfoQueue>().ok();
        Ok((device, info))
    }
}

/// The debug layer's errors: how many of each kind, and its first text.
fn debug_messages(q: &ID3D12InfoQueue) -> Vec<String> {
    let mut seen: BTreeMap<i32, (u32, String)> = BTreeMap::new();
    // SAFETY: messages read into buffers of the size asked for.
    unsafe {
        for i in 0..q.GetNumStoredMessages() {
            let mut size = 0;
            if q.GetMessage(i, None, &mut size).is_err() {
                continue;
            }
            let mut buffer = vec![0u64; size.div_ceil(8)];
            let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if q.GetMessage(i, Some(message), &mut size).is_err() {
                continue;
            }
            let m = &*message;
            if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 {
                let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                let text = || {
                    String::from_utf8_lossy(text)
                        .trim_end_matches('\0')
                        .to_owned()
                };
                seen.entry(m.ID.0).or_insert_with(|| (0, text())).0 += 1;
            }
        }
        q.ClearStoredMessages();
    }
    seen.into_iter()
        .map(|(id, (n, text))| format!("debug layer: {n} errors {id}, first: {text}"))
        .collect()
}

/// The PC's free memory now: physical, and what may still be committed.
fn free_memory() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: a plain query into a structure of its size.
    let read = unsafe { GlobalMemoryStatusEx(&mut status) };
    (read != 0).then_some((status.ullAvailPhys, status.ullAvailPageFile))
}

/// The room for copies in the PC's memory: what is free of the card's
/// budget of it, and no more than the free physical memory or commit
/// (`free`, unknown: the budget alone).
fn pc_room(budget: u64, free: Option<(u64, u64)>) -> u64 {
    free.map_or(budget, |(ram, commit)| budget.min(ram).min(commit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pipeline_reaches_the_constants_set_before_its_own_dispatches() {
        let constants = |n: u32| Cmd::Constants { graphics: false, param: 0, offset: 0, values: vec![0; n as usize] };
        let dispatch = || Cmd::Dispatch { groups: [1; 3] };
        let list = vec![
            Cmd::Pipeline { pso: 1 },
            constants(12),
            dispatch(),
            // A plain program after a counted one: it sets fewer.
            Cmd::Pipeline { pso: 2 },
            constants(9),
            dispatch(),
            // Nothing set again: the dispatch adds nothing.
            dispatch(),
            Cmd::Constants { graphics: true, param: 0, offset: 0, values: vec![0; 40] },
            Cmd::Pipeline { pso: 3 },
            dispatch(),
        ];
        let reach = reach_of([&list[..]].into_iter());
        assert_eq!(reach.get(&1), Some(&12));
        assert_eq!(reach.get(&2), Some(&9));
        assert_eq!(reach.get(&3), None, "graphics constants are not a compute program's");
    }

    #[test]
    fn copies_in_the_pc_memory_fit_in_what_is_free() {
        const GB: u64 = 1 << 30;
        assert_eq!(pc_room(16 * GB, Some((3 * GB, 40 * GB))), 3 * GB, "little RAM free");
        assert_eq!(pc_room(16 * GB, Some((30 * GB, 2 * GB))), 2 * GB, "little commit free");
        assert_eq!(pc_room(4 * GB, Some((30 * GB, 40 * GB))), 4 * GB, "the budget");
        assert_eq!(pc_room(4 * GB, None), 4 * GB, "free memory unknown");
    }

    #[test]
    fn writes_stand_at_the_start_only_where_one_submission_writes() {
        let d = |res, at, len| Delta { res, at, len, file: at };
        let upload: HashSet<u32> = [1, 2].into();
        let (first, rest) = split_deltas(
            vec![
                vec![d(1, 0, 16)],
                // 1: a page of its own (stands at the start) and a page
                // submission 3 writes again (a pooled buffer reused).
                vec![d(1, 0x1000, 0x1000), d(2, 0x5000, 64), d(3, 0, 8)],
                vec![],
                vec![d(2, 0x5010, 4), d(2, 0x9000, 4)],
            ],
            &upload,
        );
        assert_eq!(first, vec![d(1, 0, 16), d(1, 0x1000, 0x1000), d(2, 0x9000, 4)]);
        assert_eq!(rest[0], vec![]);
        // Not in memory the card cannot write: stays.
        assert_eq!(rest[1], vec![d(2, 0x5000, 64), d(3, 0, 8)]);
        assert_eq!(rest[3], vec![d(2, 0x5010, 4)]);
    }

    #[test]
    fn captures_are_found() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find(dir.path()).is_err());
        for n in [1, 2, 10, 11] {
            std::fs::create_dir(dir.path().join(format!("capture-{n}"))).unwrap();
        }
        for n in [1, 2, 10] {
            std::fs::write(dir.path().join(format!("capture-{n}/frame.bin")), "").unwrap();
        }
        // The last complete one; itself when named.
        assert_eq!(find(dir.path()).unwrap(), dir.path().join("capture-10"));
        assert_eq!(
            find(&dir.path().join("capture-2")).unwrap(),
            dir.path().join("capture-2")
        );
    }

    #[test]
    fn heaps_of_buffers_say_so() {
        let textures =
            D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES.0 | D3D12_HEAP_FLAG_DENY_NON_RT_DS_TEXTURES.0;
        assert_eq!(heap_flags(0, true), textures);
        assert_eq!(heap_flags(0, false), 0);
        // A kind already named stays as it was.
        let rt = D3D12_HEAP_FLAG_DENY_BUFFERS.0 | D3D12_HEAP_FLAG_DENY_NON_RT_DS_TEXTURES.0;
        assert_eq!(heap_flags(rt, true), rt);
        assert_eq!(heap_flags(textures, true), textures);
    }

    #[test]
    fn reports() {
        assert_eq!(median(&[]), 0.0);
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
        let r = Report {
            frame_ms: vec![10.0, 12.0, 11.0],
            busy_ms: vec![9.0; 3],
            delta_ms: vec![0.5; 3],
            submits: vec![(2, 9.0)],
            picture: Some((40.0, false)),
            ..Default::default()
        };
        let t = r.text("a frame");
        assert!(t.contains("a frame: 11.00 ms"), "{t}");
        assert!(t.contains("between submissions 1.50 ms"), "{t}");
        assert!(t.contains("PSNR 40.0 dB"), "{t}");
        let o = Options {
            skip_clamps: true,
            buffers: Buffers::Card,
            ..Default::default()
        };
        assert!(o.edited() && !o.plain().edited() && o.plain().buffers == Buffers::Card);
    }
}
