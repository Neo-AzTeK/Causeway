//! One frame written down: what its submissions run, what the card's
//! memory held at its start, and what the CPU put into memory both see
//! before each submission.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::gpu::{self, Seen, Worker};
use super::record::{At, Heap, Ours, Recorder, Res, lock, not_recorded_calls, read};
use super::states::{COMMON, COPY_SOURCE, Change, States};
use super::wire::{
    self, ALL, Cmd, Content, Delta, Loc, MISSING, NONE, Place, Slot, Va, ZERO, slot,
};

type Fault = Box<dyn std::error::Error + Send + Sync>;

/// A read-back buffer contents go through, and how many there are.
const STAGING: u64 = 256 << 20;
const STAGINGS: usize = 4;
/// The most of a buffer in one piece.
const PIECE: u64 = 32 << 20;
/// The most one copy list of the card's memory reads (a piece over it goes
/// alone): short lists, so that one never runs long on a card that is
/// already busy for seconds a frame.
const BATCH: u64 = 32 << 20;

/// How long the capture of the card's memory may take before it is given up
/// (`VICTORY_RECORD_LIMIT_S`; unset or 0: no limit). The title's threads
/// stand still while it runs, held time for its watchdog (`pause`), so a
/// limit only bounds how long a run waits for a slow disk.
fn time_limit() -> Option<std::time::Duration> {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let s = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_RECORD_LIMIT_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    });
    (s > 0).then(|| std::time::Duration::from_secs(s))
}
/// Resources whose contents the capture leaves out
/// (`VICTORY_RECORD_LEAVE_OUT=<item>[,<item>]`): an item is a resource's
/// number, or its description as `contents-progress.txt` writes it
/// ([`describe`]), which names it again in another run.
fn left_out(res: &Res) -> bool {
    static ITEMS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let items = ITEMS.get_or_init(|| {
        std::env::var("VICTORY_RECORD_LEAVE_OUT")
            .unwrap_or_default()
            .split(',')
            .map(|i| i.trim().to_string())
            .filter(|i| !i.is_empty())
            .collect()
    });
    !items.is_empty() && {
        let (id, key) = (res.id.to_string(), describe(res));
        items.iter().any(|i| *i == id || *i == key)
    }
}

/// A resource's description, the same in every run of a title:
/// `<dimension>:<width>x<height>x<depth>:f<format>:m<levels>`.
fn describe(res: &Res) -> String {
    let d = &res.desc;
    format!("d{}:{}x{}x{}:f{}:m{}", d.dimension, d.width, d.height, d.depth, d.format, d.mips)
}

/// What the CPU changes is kept in units of.
const PAGE: usize = 4096;
/// What one thread compares at a time.
const CHUNK: usize = 1 << 20;
/// Frames waited, at the most, for one whose lists are all recorded.
const PATIENCE: u64 = 100;
/// How long the look after a submission waits for its work to run, at the
/// least: a queue may wait for a fence the title signals only later.
const CARD_WAIT_MS: u32 = 5000;

/// How long the look after a submission waits for its work to run: past the
/// system's GPU timeout, by which a list has either run or the device is
/// removed (a world list can take seconds), and at least [`CARD_WAIT_MS`].
fn card_wait_ms() -> u32 {
    static MS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let timeout_s = crate::tdr::Tdr::read().delay.unwrap_or(2);
        CARD_WAIT_MS.max(timeout_s.saturating_add(2).saturating_mul(1000))
    })
}

#[derive(Default)]
enum Stage {
    #[default]
    Waiting,
    /// Lists are recorded, since this many presents.
    Armed(u64),
    Capturing(Box<Capture>),
    Done,
}

/// Where the recorder is.
#[derive(Default)]
pub(super) struct Phase {
    presents: u64,
    stage: Stage,
    /// Submissions of this frame so far, and lists among them that were not
    /// recorded.
    submits: u32,
    missing: u32,
}

impl Phase {
    pub(super) fn done(&self) -> bool {
        matches!(self.stage, Stage::Done)
    }
}

/// Lists of these types are recorded: those of the drawing queue and of the
/// compute and copy queues, which the replay sends on its one queue.
pub(super) fn recorded_kind(kind: i32) -> bool {
    [
        D3D12_COMMAND_LIST_TYPE_DIRECT.0,
        D3D12_COMMAND_LIST_TYPE_COMPUTE.0,
        D3D12_COMMAND_LIST_TYPE_COPY.0,
    ]
    .contains(&kind)
}

/// A submission to a queue other than the drawing one, while a frame is
/// captured: told in the notes (a compute or copy queue's lists are in the
/// capture as submissions of their own; their fences are not replayed).
pub(super) fn other_queue(r: &Recorder, kind: i32, lists: u32) {
    if r.watching.load(Ordering::SeqCst) {
        let what = match kind {
            k if k == D3D12_COMMAND_LIST_TYPE_COMPUTE.0 => {
                "lists of a compute queue were recorded as submissions of their own, replayed on the drawing queue"
            }
            k if k == D3D12_COMMAND_LIST_TYPE_COPY.0 => {
                "lists of a copy queue were recorded as submissions of their own, replayed on the drawing queue"
            }
            _ => "lists sent to a queue of another kind are not in the capture",
        };
        r.problem_times(what, u64::from(lists));
    }
}

/// A submission to the drawing queue, made by `go`.
pub(super) fn submit(
    r: &Recorder,
    queue: &ID3D12CommandQueue,
    kind: i32,
    lists: &[*mut std::ffi::c_void],
    go: impl FnOnce(),
) {
    let mut phase = lock(&r.submits);
    type Closed = (Option<Arc<Vec<u8>>>, Arc<Vec<Change>>);
    let closed: Vec<Option<Closed>> = lists
        .iter()
        .map(|&p| r.list(p).and_then(|l| l.closed()))
        .collect();
    phase.submits += 1;
    let whole = |c: &Option<Closed>| c.as_ref().is_some_and(|c| c.0.is_some());
    phase.missing += lists
        .iter()
        .zip(&closed)
        .filter(|(p, c)| !whole(c) && r.knows(**p))
        .count() as u32;
    if let Stage::Capturing(c) = &mut phase.stage {
        let commands: Vec<Option<Arc<Vec<u8>>>> = closed
            .iter()
            .map(|c| c.as_ref().and_then(|c| c.0.clone()))
            .collect();
        let _ours = Ours::new();
        let first = !c.started;
        if first {
            // The title's threads have no names: our own frames of the stack
            // say which path submits.
            let stack = std::backtrace::Backtrace::force_capture().to_string();
            let ours: Vec<&str> = stack
                .lines()
                .map(str::trim)
                .filter(|l| l.contains("victory") && !l.starts_with("at ") && !l.contains("backtrace"))
                .take(12)
                .collect();
            tracing::info!(
                kind,
                thread = ?std::thread::current().id(),
                hold = crate::pause::state(),
                stack = ours.join(" < "),
                "frame recorder: the capture starts at this submission"
            );
        }
        // The recorder's own time is the host's, whoever submits: kept out
        // of the title's long sleeps (`pause`).
        let held = crate::pause::hold();
        if let Err(e) = c.submit(r, queue, kind, &commands) {
            stop(r, &mut phase, &*e);
        }
        if first {
            tracing::info!(
                hold = crate::pause::state(),
                "frame recorder: the card's contents and the first look are taken"
            );
        }
        drop(held);
    }
    go();
    if let Stage::Capturing(c) = &mut phase.stage
        && c.started
    {
        let _ours = Ours::new();
        let _held = crate::pause::hold();
        if let Err(e) = c.after(queue) {
            stop(r, &mut phase, &*e);
        }
    }
    let mut states = lock(&r.states);
    for change in closed.iter().flatten().flat_map(|c| c.1.iter()) {
        states.change(change);
    }
    states.decay();
}

/// The capture failed.
fn stop(r: &Recorder, phase: &mut Phase, e: &(dyn std::error::Error + Send + Sync)) {
    tracing::error!("frame recorder: the capture failed: {e}");
    let _ = std::fs::write(r.folder.join("failed.txt"), e.to_string());
    phase.stage = Stage::Done;
    r.watching.store(false, Ordering::SeqCst);
    r.arm(false);
    let held = std::mem::take(&mut *lock(&r.held));
    drop(held);
}

pub(super) fn present(r: &Recorder, texture: &ID3D12Resource, state: u32) {
    let mut phase = lock(&r.submits);
    phase.presents += 1;
    let presents = phase.presents;
    let (submits, missing) = (
        std::mem::take(&mut phase.submits),
        std::mem::take(&mut phase.missing),
    );
    let mut finished = None;
    match &mut phase.stage {
        Stage::Waiting => {
            let due = match r.settings.at {
                At::Seconds(s) => r.began.elapsed().as_secs_f64() >= s,
                At::Frame(f) => presents >= f,
                At::World(n) => crate::capture::world()
                    .is_some_and(|w| crate::queue::presented() >= w + n),
                At::Trigger => false,
            };
            if due || super::when::has_fired() || r.settings.folder.join("go").exists() {
                tracing::info!(presents, "frame recorder: lists are recorded from now on");
                r.arm(true);
                phase.stage = Stage::Armed(presents);
            }
        }
        Stage::Armed(since) => {
            let waited = presents - *since;
            let whole = submits > 0 && missing == 0;
            if waited >= 2 && (whole || waited > PATIENCE) {
                if !whole {
                    r.problem("no frame was found whose lists were all recorded");
                }
                tracing::info!(
                    presents,
                    waited,
                    "frame recorder: the next frame is captured"
                );
                match Capture::new(r) {
                    Ok(c) => phase.stage = Stage::Capturing(Box::new(c)),
                    Err(e) => stop(r, &mut phase, &*e),
                }
            }
        }
        Stage::Capturing(c) if c.started => {
            let _ours = Ours::new();
            let _held = crate::pause::hold();
            let done = c.present(r, texture, state).and_then(|()| {
                if c.frame < r.settings.frames {
                    return Ok(false);
                }
                c.finish(r)?;
                Ok(true)
            });
            match done {
                Ok(false) => {}
                Ok(true) => {
                    r.watching.store(false, Ordering::SeqCst);
                    r.arm(false);
                    if let Stage::Capturing(c) = std::mem::replace(&mut phase.stage, Stage::Done) {
                        finished = Some((c, std::mem::take(&mut *lock(&r.held))));
                    }
                }
                Err(e) => stop(r, &mut phase, &*e),
            }
        }
        // A frame without a submission: the next one.
        Stage::Capturing(_) | Stage::Done => {}
    }
    drop(phase);
    // What was kept alive goes without a lock held.
    drop(finished);
}

/// What a submission reads of buffers, by id: parts of them (copied from),
/// or all (read some other way); and of those, what it may write (`wrote_*`:
/// UAV root views, copy and resolve destinations, immediate writes).
#[derive(Default)]
struct Reads {
    all: HashSet<u32>,
    parts: HashMap<u32, Vec<(u64, u64)>>,
    wrote_all: HashSet<u32>,
    wrote_parts: HashMap<u32, Vec<(u64, u64)>>,
    /// Bound as UAV root views: written only if shaders run.
    views_wrote: HashSet<u32>,
    /// Whether the submission runs shaders (draws or dispatches).
    works: bool,
}

impl Reads {
    fn note(&mut self, cmds: &[Cmd]) {
        let (all, parts) = (&mut self.all, &mut self.parts);
        let (wrote_all, wrote_parts) = (&mut self.wrote_all, &mut self.wrote_parts);
        let (views_wrote, works) = (&mut self.views_wrote, &mut self.works);
        let mut whole = |va: &Va| {
            if let Va::At { res, .. } = va {
                all.insert(*res);
            }
        };
        let mut wrote = |va: &Va| {
            if let Va::At { res, .. } = va {
                wrote_all.insert(*res);
            }
        };
        for c in cmds {
            match c {
                Cmd::RootView { va, kind, .. } => {
                    whole(va);
                    if *kind == slot::UAV
                        && let Va::At { res, .. } = va
                    {
                        views_wrote.insert(*res);
                    }
                }
                Cmd::Draw { .. }
                | Cmd::DrawIndexed { .. }
                | Cmd::Dispatch { .. }
                | Cmd::DispatchMesh { .. } => *works = true,
                Cmd::IndexBuffer {
                    view: Some((va, _, _)),
                } => whole(va),
                Cmd::VertexBuffers {
                    views: Some(views), ..
                } => views.iter().for_each(|(va, _, _)| whole(va)),
                Cmd::Indirect { args, count, .. } => {
                    *works = true;
                    for res in [*args, *count] {
                        whole(&Va::At { res, offset: 0 });
                    }
                }
                // Destinations too: the look after the submission takes
                // what the card wrote of the parts looked at before it.
                Cmd::CopyResource { src, dst } => {
                    for res in [*src, *dst] {
                        whole(&Va::At { res, offset: 0 });
                    }
                    wrote(&Va::At { res: *dst, offset: 0 });
                }
                Cmd::CopyBuffer {
                    src,
                    src_at,
                    dst,
                    dst_at,
                    len,
                } => {
                    parts.entry(*src).or_default().push((*src_at, src_at + len));
                    parts.entry(*dst).or_default().push((*dst_at, dst_at + len));
                    wrote_parts.entry(*dst).or_default().push((*dst_at, dst_at + len));
                }
                Cmd::ResolveQuery { count, dst, at, .. } => {
                    // At the most: pipeline statistics are 88 bytes each.
                    parts
                        .entry(*dst)
                        .or_default()
                        .push((*at, at + 88 * u64::from(*count)));
                    wrote_parts.entry(*dst).or_default().push((*at, at + 88 * u64::from(*count)));
                }
                Cmd::WriteImmediate { all } => all.iter().for_each(|(va, _, _)| {
                    whole(va);
                    wrote(va);
                }),
                Cmd::ClearUav { res, .. } => {
                    whole(&Va::At { res: *res, offset: 0 });
                    wrote(&Va::At { res: *res, offset: 0 });
                }
                Cmd::CopyTexture {
                    src:
                        Loc::Placed {
                            res,
                            offset,
                            size,
                            pitch,
                            ..
                        },
                    ..
                } => {
                    // At the most: compressed formats have fewer rows.
                    let len = u64::from(*pitch) * u64::from(size[1]) * u64::from(size[2].max(1));
                    parts.entry(*res).or_default().push((*offset, offset + len));
                }
                Cmd::CopyTexture {
                    dst:
                        Loc::Placed {
                            res,
                            offset,
                            size,
                            pitch,
                            ..
                        },
                    ..
                } => {
                    let len = u64::from(*pitch) * u64::from(size[1]) * u64::from(size[2].max(1));
                    parts.entry(*res).or_default().push((*offset, offset + len));
                    wrote_parts.entry(*res).or_default().push((*offset, offset + len));
                }
                _ => {}
            }
        }
    }

    /// The whole pages read of a buffer of `size` bytes; `viewed` by a
    /// descriptor, all of it is.
    fn pages(&self, id: u32, size: usize, viewed: &Viewed) -> Vec<(usize, usize)> {
        pages_of((&self.all, &self.parts), id, size, viewed)
    }

    /// Of [`Reads::pages`], those the submission may write: `writable` is
    /// what UAV descriptors name. Views are written only by shaders: a
    /// submission that runs none writes only its copies, clears, resolves
    /// and immediate writes (what the CPU writes meanwhile is the CPU's).
    fn written_pages(&self, id: u32, size: usize, writable: &Viewed) -> Vec<(usize, usize)> {
        if !self.works {
            return pages_of((&self.wrote_all, &self.wrote_parts), id, size, &Viewed::default());
        }
        let all: HashSet<u32> = self.wrote_all.union(&self.views_wrote).copied().collect();
        pages_of((&all, &self.wrote_parts), id, size, writable)
    }
}

/// The whole pages of a buffer of `size` bytes that `all` or `parts` name,
/// or a view in `viewed`.
fn pages_of(
    (all, parts): (&HashSet<u32>, &HashMap<u32, Vec<(u64, u64)>>),
    id: u32,
    size: usize,
    viewed: &Viewed,
) -> Vec<(usize, usize)> {
    if viewed.whole.contains(&id) || all.contains(&id) {
        return vec![(0, size)];
    }
    let parts = parts.get(&id).into_iter().flatten();
    let views = viewed.parts.get(&id).into_iter().flatten();
    let mut pages: Vec<(usize, usize)> = parts
        .chain(views)
        .map(|&(from, to)| {
            (
                (from.min(size as u64) as usize) / PAGE * PAGE,
                (to.min(size as u64) as usize).next_multiple_of(PAGE).min(size),
            )
        })
        .filter(|(from, to)| from < to)
        .collect();
    pages.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (from, to) in pages {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// What descriptors name of buffers: all of some, parts of others (merged,
/// in order).
#[derive(Default)]
struct Viewed {
    whole: HashSet<u32>,
    parts: HashMap<u32, Vec<(u64, u64)>>,
}

impl Viewed {
    fn add(&mut self, s: &Slot) {
        if s.counter != NONE {
            self.whole.insert(s.counter);
        }
        if s.res == NONE || self.whole.contains(&s.res) {
            return;
        }
        match s.buffer_bytes() {
            Some((from, to)) => {
                let all = self.parts.entry(s.res).or_default();
                // In order of their starts; most views of a buffer repeat
                // one already in.
                let k = all.partition_point(|p| p.0 <= from);
                if k > 0 && all[k - 1].1 >= to {
                    return;
                }
                all.insert(k, (from, to));
                // Merged with the one before and those after it reaches.
                let mut j = k;
                if j > 0 && all[j - 1].1 >= all[j].0 {
                    all[j - 1].1 = all[j - 1].1.max(all[j].1);
                    all.remove(j);
                    j -= 1;
                }
                while j + 1 < all.len() && all[j + 1].0 <= all[j].1 {
                    all[j].1 = all[j].1.max(all[j + 1].1);
                    all.remove(j + 1);
                }
            }
            None => {
                self.parts.remove(&s.res);
                self.whole.insert(s.res);
            }
        }
    }
}

/// A buffer the CPU sees.
struct CpuBuffer {
    id: u32,
    /// Held by the recorder, not by this.
    res: std::mem::ManuallyDrop<ID3D12Resource>,
    /// Where it is read: its mapping, or the read-back copy of it.
    live: *const u8,
    /// The read-back buffer and the offset in it, for one that is slow to
    /// read.
    through: Option<(usize, u64)>,
    size: usize,
    /// What it held when last looked at (zeros before the first).
    kept: Vec<u8>,
    /// Per page of `kept`: its hash ([`page_hash`]), 0 where not known. A
    /// look reads the live page once and the kept one only where the
    /// hashes differ: half the memory traffic where nothing changed.
    sums: Vec<u64>,
    /// A bit per page looked at once: there `kept` is what it held, not
    /// zeros.
    looked: Vec<u64>,
    /// Of a mapping the system watches writes to (the title's memory): a
    /// bit per page that may differ from `kept`. Pages without it are not
    /// looked at again.
    dirty: Option<Vec<u64>>,
}

/// Starts the system's write watch of `len` bytes at `at` over: false if
/// that memory is not watched (or not by pages from `at`).
///
/// # Safety
/// `at..at + len` is mapped.
unsafe fn watch_reset(at: *const u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::ResetWriteWatch;
    // SAFETY: the caller's.
    (at as usize).is_multiple_of(PAGE) && len > 0 && unsafe { ResetWriteWatch(at.cast(), len) } == 0
}

/// Sets in `dirty` the pages of `len` bytes at `at` written since the
/// watch was last reset, and resets it: false if it is not watched.
///
/// # Safety
/// As `watch_reset`.
unsafe fn watch_take(at: *const u8, len: usize, dirty: &mut [u64], found: &mut Vec<usize>) -> bool {
    use windows_sys::Win32::System::Memory::GetWriteWatch;
    const WRITE_WATCH_FLAG_RESET: u32 = 1;
    found.resize(len.div_ceil(PAGE), 0);
    let (mut count, mut granularity) = (found.len(), 0u32);
    // SAFETY: room for an address per page; the caller's range.
    let read = unsafe {
        GetWriteWatch(
            WRITE_WATCH_FLAG_RESET,
            at.cast(),
            len,
            found.as_mut_ptr().cast(),
            &mut count,
            &mut granularity,
        )
    };
    if read != 0 || granularity as usize != PAGE {
        return false;
    }
    for &page in &found[..count] {
        let p = (page - at as usize) / PAGE;
        dirty[p / 64] |= 1 << (p % 64);
    }
    true
}

/// The runs of `from..to` (of a buffer of `size` bytes) to compare: of a
/// watched one, its pages marked in `dirty`, whole, which are unmarked.
fn to_compare(
    dirty: Option<&mut Vec<u64>>,
    from: usize,
    to: usize,
    size: usize,
) -> Vec<(usize, usize)> {
    let Some(dirty) = dirty else {
        return vec![(from, to)];
    };
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for p in from / PAGE..to.div_ceil(PAGE) {
        let (word, bit) = (&mut dirty[p / 64], 1u64 << (p % 64));
        if *word & bit == 0 {
            continue;
        }
        *word &= !bit;
        let (a, b) = (p * PAGE, ((p + 1) * PAGE).min(size));
        match runs.last_mut() {
            Some(last) if last.1 == a => last.1 = b,
            _ => runs.push((a, b)),
        }
    }
    runs
}

// SAFETY: the mapping is of a buffer the struct holds.
unsafe impl Send for CpuBuffer {}
// SAFETY: as above; the mapping is only read.
unsafe impl Sync for CpuBuffer {}

struct Capture {
    worker: Worker,
    others: Vec<Worker>,
    started: bool,
    frame: u32,
    states: States,
    idle: HashSet<u32>,
    heaps: Vec<(Arc<Heap>, Vec<(u32, u32, Slot)>)>,
    contents: Vec<Content>,
    buffers: Vec<CpuBuffer>,
    known: HashSet<u32>,
    /// What descriptors name, or named during the frame.
    viewed: Viewed,
    /// Of `viewed`, what UAV descriptors name: what the card may write.
    writable: Viewed,
    /// Read-back buffers for the slow ones: the buffer, its mapping, size,
    /// and how much of it is taken.
    blocks: Vec<(ID3D12Resource, usize, u64, u64)>,
    deltas: File,
    delta_at: AtomicU64,
    /// For each of `submits`: what the card wrote to memory the CPU sees, as
    /// it stood when the submission's work had run (bytes in `deltas.bin`).
    card: Vec<Vec<Delta>>,
    /// Bytes of `deltas.bin` that are the card's.
    card_bytes: u64,
    /// Submissions whose work had not run within [`card_wait_ms`]: what
    /// their card wrote is counted as the CPU's.
    card_missed: Vec<u32>,
    /// Of the parts the last submission's look compared, those its work
    /// may write: buffer (in `buffers`), from, to.
    parts: Vec<(usize, usize, usize)>,
    lists: Vec<Arc<Vec<u8>>>,
    /// The kind of queue each of `lists` was first sent to.
    kinds: Vec<i32>,
    submits: Vec<wire::Submit>,
    presents: Vec<wire::Present>,
    present_file: File,
    present_at: u64,
    calls: Vec<(String, u64)>,
    began: Instant,
    took: BTreeMap<&'static str, std::time::Duration>,
    /// What looking at the CPU's changes cost: bytes copied through the
    /// card, bytes compared, and the time of each part.
    looked: Looked,
    /// Room for the pages a write watch names.
    found: Vec<usize>,
}

#[derive(Default)]
struct Looked {
    through: u64,
    compared: u64,
    /// Of `compared`: of memory without the system's write watch.
    unwatched: u64,
    copying: std::time::Duration,
    comparing: std::time::Duration,
    times: u32,
    /// Of `compared` and `comparing`: the looks after a submission, for
    /// what the card wrote.
    card_compared: u64,
    card_comparing: std::time::Duration,
}

impl Looked {
    fn line(&self) -> String {
        format!(
            "{} looks at what the CPU changed: {} MB copied through the card in {:.1} s, {} MB compared ({} MB without write watch) in {:.1} s ({} MB in {:.1} s after submissions)",
            self.times,
            self.through >> 20,
            self.copying.as_secs_f64(),
            self.compared >> 20,
            self.unwatched >> 20,
            self.comparing.as_secs_f64(),
            self.card_compared >> 20,
            self.card_comparing.as_secs_f64()
        )
    }
}

impl Capture {
    fn new(r: &Recorder) -> Result<Capture, Fault> {
        let _ours = Ours::new();
        let device = r.device().ok_or("no device")?;
        let queues = lock(&r.queues).clone();
        let direct = queues
            .iter()
            .find(|q| q.1 == D3D12_COMMAND_LIST_TYPE_DIRECT.0)
            .ok_or("no drawing queue")?;
        let mut others = Vec::new();
        for (queue, _) in queues.iter().filter(|q| q.0 != direct.0) {
            others.push(Worker::new(&device, queue)?);
        }
        Ok(Capture {
            worker: Worker::new(&device, &direct.0)?,
            others,
            started: false,
            frame: 0,
            states: States::default(),
            idle: HashSet::new(),
            heaps: Vec::new(),
            contents: Vec::new(),
            buffers: Vec::new(),
            known: HashSet::new(),
            viewed: Viewed::default(),
            writable: Viewed::default(),
            blocks: Vec::new(),
            deltas: File::create(r.folder.join("deltas.bin"))?,
            delta_at: AtomicU64::new(0),
            card: Vec::new(),
            card_bytes: 0,
            card_missed: Vec::new(),
            parts: Vec::new(),
            lists: Vec::new(),
            kinds: Vec::new(),
            submits: Vec::new(),
            presents: Vec::new(),
            present_file: File::create(r.folder.join("present.bin"))?,
            present_at: 0,
            calls: not_recorded_calls(),
            began: Instant::now(),
            took: BTreeMap::new(),
            looked: Looked::default(),
            found: Vec::new(),
        })
    }

    fn timed<T>(
        &mut self,
        what: &'static str,
        f: impl FnOnce(&mut Self) -> Result<T, Fault>,
    ) -> Result<T, Fault> {
        let began = Instant::now();
        let out = f(self);
        *self.took.entry(what).or_default() += began.elapsed();
        out
    }

    /// Before the first submission of the frame: what the card holds.
    fn start(&mut self, r: &Recorder) -> Result<(), Fault> {
        self.began = Instant::now();
        r.watching.store(true, Ordering::SeqCst);
        self.started = true;
        self.worker.idle()?;
        for w in &mut self.others {
            w.idle()?;
        }
        let mut all: Vec<Arc<Res>> = Vec::new();
        {
            let live = read(&r.resources);
            let mut held = lock(&r.held);
            for res in live.values().filter(|res| !res.late) {
                let object = res.object();
                // SAFETY: a live resource, or one whose end waits for the
                // lock held here (`Recorder::gone`): the count tells which.
                let count = unsafe {
                    (Interface::vtable(&*object)
                        .base__
                        .base__
                        .base__
                        .base__
                        .AddRef)(object.as_raw())
                };
                if count <= 1 {
                    // Dying: the reference does not bring it back, and
                    // giving it back would end it a second time.
                    continue;
                }
                // SAFETY: the reference just taken. (The count does not tell
                // all that are dying: `Recorder::gone` takes those out.)
                held.insert(res.id, unsafe { ID3D12Resource::from_raw(object.as_raw()) });
                all.push(res.clone());
            }
        }
        all.sort_by_key(|res| res.id);
        self.states = lock(&r.states).clone();
        self.idle = self.find_idle(&all);
        self.timed("contents of the card's memory", |c| c.snapshot(r, &all))?;
        Ok(())
    }

    /// Of placed resources that overlap, those that are not the one used
    /// last.
    fn find_idle(&self, all: &[Arc<Res>]) -> HashSet<u32> {
        let mut heaps: HashMap<u32, Vec<(u64, u64, u64, u32)>> = HashMap::new();
        for res in all {
            if let Place::Placed { heap, offset } = res.place {
                // SAFETY: a plain query.
                let info = unsafe {
                    self.worker
                        .device
                        .GetResourceAllocationInfo(0, &[gpu::to_desc(&res.desc)])
                };
                let size = if info.SizeInBytes == u64::MAX {
                    res.desc.width
                } else {
                    info.SizeInBytes
                };
                let used = self.states.used.get(&res.id).copied().unwrap_or(0);
                heaps
                    .entry(heap)
                    .or_default()
                    .push((used, offset, offset + size, res.id));
            }
        }
        let mut idle = HashSet::new();
        for (_, mut list) in heaps {
            list.sort_by(|a, b| b.cmp(a));
            let mut taken: BTreeMap<u64, u64> = BTreeMap::new();
            for (_, from, to, id) in list {
                let overlaps = taken
                    .range(..to)
                    .next_back()
                    .is_some_and(|(_, &end)| end > from);
                if overlaps {
                    idle.insert(id);
                } else {
                    taken.insert(from, to);
                }
            }
        }
        idle
    }

    fn snapshot(&mut self, r: &Recorder, all: &[Arc<Res>]) -> Result<(), Fault> {
        let device = self.worker.device.clone();
        let mut pieces: Vec<Piece> = Vec::new();
        // Textures whatever memory they are in: the host layer keeps title
        // textures in heaps over title memory, which the CPU sees, and what
        // the CPU changes is taken of buffers only.
        for res in all.iter().filter(|res| res.seen == Seen::No || !res.is_buffer()) {
            if matches!(res.place, Place::BackBuffer {}) || self.idle.contains(&res.id) {
                continue;
            }
            if left_out(res) {
                r.problem("contents of resources named by VICTORY_RECORD_LEAVE_OUT are not in the capture");
                continue;
            }
            if res.is_buffer() {
                let mut at = 0;
                while at < res.desc.width {
                    let len = PIECE.min(res.desc.width - at);
                    pieces.push(Piece {
                        res: res.clone(),
                        first: at,
                        count: 1,
                        len,
                        at: 0,
                    });
                    at += len;
                }
                continue;
            }
            if res.desc.samples[0] > 1 {
                r.problem("contents of multisampled textures are not in the capture");
                continue;
            }
            let desc = gpu::to_desc(&res.desc);
            let (_, total) = gpu::footprints(&device, &desc, 0, res.subs);
            if total == u64::MAX {
                r.problem("contents of a texture without a copyable layout are not in the capture");
            } else if total <= STAGING {
                pieces.push(Piece {
                    res: res.clone(),
                    first: 0,
                    count: res.subs,
                    len: total,
                    at: 0,
                });
            } else {
                for sub in 0..res.subs {
                    let (_, len) = gpu::footprints(&device, &desc, sub, 1);
                    if len <= STAGING {
                        pieces.push(Piece {
                            res: res.clone(),
                            first: u64::from(sub),
                            count: 1,
                            len,
                            at: 0,
                        });
                    } else {
                        r.problem(
                            "contents of a texture level of over 256 MB are not in the capture",
                        );
                    }
                }
            }
        }
        room(r, pieces.iter().map(|p| p.len).sum())?;
        // Into batches, one read-back buffer and one copy list each.
        let mut batches: Vec<Vec<Piece>> = vec![Vec::new()];
        let mut at = 0u64;
        for mut p in pieces {
            at = at.next_multiple_of(512);
            if at > 0 && at + p.len > BATCH {
                batches.push(Vec::new());
                at = 0;
            }
            p.at = at;
            at += p.len;
            if let Some(b) = batches.last_mut() {
                b.push(p);
            }
        }
        let mut stagings = Vec::new();
        for _ in 0..STAGINGS.min(batches.len()) {
            stagings.push(gpu::buffer(
                &device,
                D3D12_HEAP_TYPE_READBACK,
                STAGING,
                D3D12_RESOURCE_FLAG_NONE,
            )?);
        }
        let file = File::create(r.folder.join("contents.bin"))?;
        let end = AtomicU64::new(0);
        let contents: std::sync::Mutex<Vec<Content>> = std::sync::Mutex::default();
        let failed: std::sync::Mutex<Option<std::io::Error>> = std::sync::Mutex::default();
        let (todo, work) = std::sync::mpsc::channel::<(usize, Vec<Piece>)>();
        let work = std::sync::Mutex::new(work);
        let (free, freed) = std::sync::mpsc::channel::<usize>();
        for i in 0..stagings.len() {
            free.send(i)?;
        }
        let maps: Vec<usize> = stagings.iter().map(|s| s.1 as usize).collect();
        std::thread::scope(|scope| -> Result<(), Fault> {
            for _ in 0..stagings.len() {
                let (work, free, maps, file, end, contents, failed) =
                    (&work, free.clone(), &maps, &file, &end, &contents, &failed);
                scope.spawn(move || {
                    loop {
                        let next = lock(work).recv();
                        let Ok((i, pieces)) = next else { break };
                        for p in pieces {
                            // SAFETY: inside the buffer's mapping; the copy
                            // into it has run.
                            let bytes = unsafe {
                                std::slice::from_raw_parts(
                                    (maps[i] + p.at as usize) as *const u8,
                                    p.len as usize,
                                )
                            };
                            let at = if zero(bytes) {
                                ZERO
                            } else {
                                end.fetch_add(p.len, Ordering::Relaxed)
                            };
                            if at != ZERO
                                && let Err(e) = write_at(file, bytes, at)
                            {
                                lock(failed).get_or_insert(e);
                            }
                            lock(contents).push(Content {
                                res: p.res.id,
                                first: p.first,
                                count: p.count,
                                len: p.len,
                                file: at,
                            });
                        }
                        let _ = free.send(i);
                    }
                });
            }
            // Moved in: the writers end when it goes.
            let todo = todo;
            let mut sent = 0usize;
            for mut pieces in batches {
                // A limit asked for (`time_limit`): given up, with a note,
                // and the title goes on.
                if let Some(most) = time_limit()
                    && self.began.elapsed() > most
                {
                    return Err(format!(
                        "the capture was given up after {:.1} s with {} MB of the card's memory written \
                         (VICTORY_RECORD_LIMIT_S={}; unset or 0: no limit)",
                        self.began.elapsed().as_secs_f64(),
                        end.load(Ordering::Relaxed) >> 20,
                        most.as_secs()
                    )
                    .into());
                }
                {
                    let held = lock(&r.held);
                    pieces.retain(|p| held.contains_key(&p.res.id));
                }
                if pieces.is_empty() {
                    continue;
                }
                let i = freed.recv()?;
                // What each copy list reads, written before it is sent: when
                // a copy hangs the card, the file names what it read.
                progress(&r.folder, sent, end.load(Ordering::Relaxed), &pieces, &self.states);
                sent += 1;
                // The host makes textures not resident (resident when a draw
                // first reaches them, evicted when idle), and a copy that
                // reads one hangs the card: resident for the copy. Residency
                // is counted per call, so the eviction after gives back only
                // this one and the host's own count stays as it was.
                let pageables = pageables(&pieces)?;
                // SAFETY: live resources (held by `r.held`).
                unsafe { device.MakeResident(&pageables)? };
                let ran = self
                    .worker
                    .send(|list| copy_out(&device, list, &self.states, &pieces, &stagings[i].0))
                    .and_then(|value| self.worker.wait(value));
                // SAFETY: as above; the copy has run (or the device is gone).
                let _ = unsafe { device.Evict(&pageables) };
                ran?;
                todo.send((i, pieces))?;
            }
            Ok(())
        })?;
        if let Some(e) = lock(&failed).take() {
            return Err(e.into());
        }
        self.contents = contents.into_inner().unwrap_or_else(|e| e.into_inner());
        Ok(())
    }

    /// Buffers the CPU sees that were not known yet.
    fn new_buffers(&mut self, r: &Recorder) -> Result<(), Fault> {
        let fresh: Vec<Arc<Res>> = read(&r.resources)
            .values()
            .filter(|res| {
                matches!(res.seen, Seen::Cached | Seen::Combined) && !self.known.contains(&res.id)
            })
            .cloned()
            .collect();
        for res in fresh {
            self.known.insert(res.id);
            if !res.is_buffer() {
                r.problem("contents of textures in memory the CPU sees are not in the capture");
                continue;
            }
            // Those alive at the start are held, those made since too; what
            // is not is dying.
            if !lock(&r.held).contains_key(&res.id) {
                continue;
            }
            let object = res.object();
            let size = res.desc.width as usize;
            let mut dirty = None;
            let (live, through) = if res.seen == Seen::Cached {
                let mut data = std::ptr::null_mut();
                // SAFETY: a live buffer in memory the CPU sees.
                unsafe { object.Map(0, None, Some(&mut data))? };
                let live = data.cast::<u8>().cast_const();
                // Memory the system watches writes to is looked at again
                // only where it was written; all of it is unknown at first.
                // Not while the host's copies reset the watch themselves.
                // SAFETY: the mapping just made, of `size` bytes.
                if !crate::watch::write_watch() && unsafe { watch_reset(live, size) } {
                    dirty = Some(vec![u64::MAX; size.div_ceil(PAGE).div_ceil(64)]);
                }
                (live, None)
            } else {
                let room = self.blocks.iter().position(|b| b.3 + size as u64 <= b.2);
                let i = match room {
                    Some(i) => i,
                    None => {
                        let len = STAGING.max(size as u64);
                        let (b, data) = gpu::buffer(
                            &self.worker.device,
                            D3D12_HEAP_TYPE_READBACK,
                            len,
                            D3D12_RESOURCE_FLAG_NONE,
                        )?;
                        self.blocks.push((b, data as usize, len, 0));
                        self.blocks.len() - 1
                    }
                };
                let b = &mut self.blocks[i];
                let at = b.3;
                b.3 = (at + size as u64).next_multiple_of(256);
                ((b.1 + at as usize) as *const u8, Some((i, at)))
            };
            self.buffers.push(CpuBuffer {
                id: res.id,
                res: object,
                live,
                through,
                size,
                kept: vec![0; size],
                sums: vec![0; size.div_ceil(PAGE)],
                looked: vec![0; size.div_ceil(PAGE).div_ceil(64)],
                dirty,
            });
        }
        Ok(())
    }

    /// What the CPU changed in the buffers it sees, of what a submission
    /// reads of them, since they were last looked at (the first time: what
    /// is not zero). Exact to the word once a buffer was looked at: the look
    /// after each submission ([`Capture::after`]) took what the card wrote,
    /// so a part of a page the CPU did not change is not brought.
    fn changed(&mut self, r: &Recorder, reads: &Reads) -> Result<Vec<Delta>, Fault> {
        self.new_buffers(r)?;
        {
            let held = lock(&r.held);
            self.buffers.retain(|b| held.contains_key(&b.id));
        }
        let parts: Vec<(usize, usize, usize)> = self
            .buffers
            .iter()
            .enumerate()
            .flat_map(|(i, b)| {
                reads
                    .pages(b.id, b.size, &self.viewed)
                    .into_iter()
                    .map(move |(from, to)| (i, from, to))
            })
            .collect();
        self.looked.times += 1;
        let out = self.scan(&parts, false)?;
        // The look after the submission: only what its work may write
        // (within what was just compared, so what is kept is up to date).
        self.parts = self
            .buffers
            .iter()
            .enumerate()
            .flat_map(|(i, b)| {
                reads
                    .written_pages(b.id, b.size, &self.writable)
                    .into_iter()
                    .map(move |(from, to)| (i, from, to))
            })
            .collect();
        // As it goes: a capture the title does not outlive still says.
        if self.looked.times % 25 == 1 {
            tracing::info!(
                "frame recorder: {}; {} MB of changes",
                self.looked.line(),
                self.delta_at.load(Ordering::Relaxed) >> 20
            );
        }
        Ok(out)
    }

    /// After a submission went to `queue`: once its work has run, what the
    /// card wrote to the parts the look before it compared, kept apart from
    /// the CPU's (`card.bin`). The title's memory is the card's too (heaps
    /// opened over it): without this look, the card's results would come
    /// with the next submission's changes as if the CPU had made them.
    fn after(&mut self, queue: &ID3D12CommandQueue) -> Result<(), Fault> {
        if self.card.len() >= self.submits.len() {
            return Ok(());
        }
        let worker = if self.worker.queue.as_raw() == queue.as_raw() {
            &mut self.worker
        } else {
            match self
                .others
                .iter_mut()
                .find(|w| w.queue.as_raw() == queue.as_raw())
            {
                Some(w) => w,
                None => return Ok(()),
            }
        };
        let ran = worker.idle_within(card_wait_ms())?;
        let parts = std::mem::take(&mut self.parts);
        let card = if ran {
            self.scan(&parts, true)?
        } else {
            self.card_missed.push(self.submits.len() as u32 - 1);
            Vec::new()
        };
        self.card_bytes += card.iter().map(|d| d.len).sum::<u64>();
        self.card.resize_with(self.submits.len() - 1, Vec::new);
        self.card.push(card);
        Ok(())
    }

    /// Compares `parts` (buffer in `buffers`, from, to) with what was kept,
    /// brings what is kept up to date and writes the changed bytes to
    /// `deltas.bin`. Of the CPU's changes (`card` false) in a buffer looked
    /// at before: the changed words; else the changed pages. The card's
    /// writes are not seen by the system's write watch: their look compares
    /// all of the parts.
    fn scan(&mut self, parts: &[(usize, usize, usize)], card: bool) -> Result<Vec<Delta>, Fault> {
        let began = Instant::now();
        for &(i, from, to) in parts {
            if self.buffers[i].through.is_some() {
                self.looked.through += (to - from) as u64;
            }
        }
        if parts.iter().any(|p| self.buffers[p.0].through.is_some()) {
            let (buffers, blocks) = (&self.buffers, &self.blocks);
            self.worker.run(|list| {
                for &(i, from, to) in parts {
                    let b = &buffers[i];
                    if let Some((block, at)) = b.through {
                        // SAFETY: an open list and live buffers.
                        unsafe {
                            list.CopyBufferRegion(
                                &blocks[block].0,
                                at + from as u64,
                                &*b.res,
                                from as u64,
                                (to - from) as u64,
                            )
                        };
                    }
                }
            })?;
        }
        let copied = Instant::now();
        self.looked.copying += copied - began;
        // What the system saw written since the last look (a write after
        // this is seen by the next).
        if !card {
            for b in &mut self.buffers {
                if let Some(dirty) = &mut b.dirty {
                    // SAFETY: the buffer's mapping.
                    if !unsafe { watch_take(b.live, b.size, dirty, &mut self.found) } {
                        // No longer watched: all of it is compared from now on.
                        b.dirty = None;
                    }
                }
            }
        }
        let mut chunks: Vec<(usize, usize, usize)> = Vec::new();
        for &(i, from, to) in parts {
            let b = &mut self.buffers[i];
            let runs = if card {
                vec![(from, to)]
            } else {
                to_compare(b.dirty.as_mut(), from, to, b.size)
            };
            for (from, to) in runs {
                self.looked.compared += (to - from) as u64;
                if card {
                    self.looked.card_compared += (to - from) as u64;
                }
                if card || b.dirty.is_none() {
                    self.looked.unwatched += (to - from) as u64;
                }
                chunks.extend(
                    (from..to)
                        .step_by(CHUNK)
                        .map(|at| (i, at, CHUNK.min(to - at))),
                );
            }
        }
        // Each chunk is one thread's; threads share what is kept by parts.
        struct Kept(*mut u8, *mut u64);
        // SAFETY: parts of it are used by one thread each.
        unsafe impl Sync for Kept {}
        let kept: Vec<Kept> = self
            .buffers
            .iter_mut()
            .map(|b| Kept(b.kept.as_mut_ptr(), b.sums.as_mut_ptr()))
            .collect();
        let next = AtomicUsize::new(0);
        let out: std::sync::Mutex<Vec<Delta>> = std::sync::Mutex::default();
        let failed: std::sync::Mutex<Option<std::io::Error>> = std::sync::Mutex::default();
        let threads = compare_threads().min(chunks.len().max(1));
        let (buffers, file, end) = (&self.buffers, &self.deltas, &self.delta_at);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&(b, at, len)) = chunks.get(i) else {
                            break;
                        };
                        // Of the CPU's, the changed words of pages looked at
                        // before (read here only: marked after the threads).
                        let exact = (!card).then_some((&buffers[b].looked[..], at / PAGE));
                        // The sums of the chunk's pages: those of a chunk
                        // that starts on a page are its own.
                        let sums = at.is_multiple_of(PAGE).then(|| kept[b].1.wrapping_add(at / PAGE));
                        // SAFETY: a chunk of the buffer's memory (it may
                        // change meanwhile: what is kept is what was read)
                        // and of what is kept and its sums, which no other
                        // thread has.
                        let runs = unsafe {
                            changed_runs(buffers[b].live.add(at), kept[b].0.add(at), sums, len, exact)
                        };
                        for (from, to) in runs {
                            // SAFETY: as above.
                            let bytes = unsafe {
                                std::slice::from_raw_parts(kept[b].0.add(at + from), to - from)
                            };
                            let file_at = end.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                            if let Err(e) = write_at(file, bytes, file_at) {
                                lock(&failed).get_or_insert(e);
                            }
                            mine.push(Delta {
                                res: buffers[b].id,
                                at: (at + from) as u64,
                                len: bytes.len() as u64,
                                file: file_at,
                            });
                        }
                    }
                    lock(&out).extend(mine);
                });
            }
        });
        if let Some(e) = lock(&failed).take() {
            return Err(e.into());
        }
        let mut out = out.into_inner().unwrap_or_else(|e| e.into_inner());
        out.sort_by_key(|d| (d.res, d.at));
        for (i, at, len) in chunks {
            let looked = &mut self.buffers[i].looked;
            for p in at / PAGE..(at + len).div_ceil(PAGE) {
                looked[p / 64] |= 1 << (p % 64);
            }
        }
        self.looked.comparing += copied.elapsed();
        if card {
            self.looked.card_comparing += copied.elapsed();
        }
        Ok(out)
    }

    fn submit(
        &mut self,
        r: &Recorder,
        _queue: &ID3D12CommandQueue,
        kind: i32,
        lists: &[Option<Arc<Vec<u8>>>],
    ) -> Result<(), Fault> {
        let first = !self.started;
        if first {
            self.start(r)?;
        } else {
            self.timed("waiting for the card", |c| Ok(c.worker.idle()?))?;
        }
        // Descriptors first: what they name is looked at below.
        let mut written = std::mem::take(&mut *lock(&r.writes));
        let mut views = Vec::new();
        if first {
            let heaps: Vec<Arc<Heap>> = read(&r.descriptors).visible().cloned().collect();
            for h in heaps {
                let runs = runs_of(r, &h.all());
                for (_, _, s) in &runs {
                    self.viewed.add(s);
                    if s.kind == slot::UAV {
                        self.writable.add(s);
                    }
                }
                self.heaps.push((h, runs));
            }
        } else {
            written.sort_unstable();
            let mut seen = HashSet::new();
            for (heap, at, n) in written {
                let h = match self.heaps.iter().find(|(h, _)| h.id == heap) {
                    Some((h, _)) => h.clone(),
                    None => {
                        let found = read(&r.descriptors)
                            .visible()
                            .find(|h| h.id == heap)
                            .cloned();
                        let Some(h) = found else { continue };
                        self.heaps.push((h.clone(), Vec::new()));
                        h
                    }
                };
                for i in at..at + n {
                    if seen.insert((heap, i)) {
                        let s = resolved(r, h.get(i));
                        self.viewed.add(&s);
                        if s.kind == slot::UAV {
                            self.writable.add(&s);
                        }
                        views.push((heap, i, s));
                    }
                }
            }
        }
        let mut reads = Reads::default();
        for l in lists.iter().flatten() {
            reads.note(&Cmd::all(l)?);
        }
        let deltas = self.timed("what the CPU changed", |c| c.changed(r, &reads))?;
        let mut numbers = Vec::new();
        for l in lists {
            numbers.push(match l {
                None => {
                    r.problem(
                        "a list was submitted that was not recorded whole: its work is missing",
                    );
                    MISSING
                }
                Some(commands) => match self
                    .lists
                    .iter()
                    .position(|have| Arc::ptr_eq(have, commands))
                {
                    Some(i) => i as u32,
                    None => {
                        self.lists.push(commands.clone());
                        self.kinds.push(kind);
                        self.lists.len() as u32 - 1
                    }
                },
            });
        }
        self.submits.push(wire::Submit {
            frame: self.frame,
            lists: numbers,
            deltas,
            views,
        });
        Ok(())
    }

    fn present(&mut self, r: &Recorder, texture: &ID3D12Resource, state: u32) -> Result<(), Fault> {
        self.worker.idle()?;
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        let (f, total) = gpu::footprints(&self.worker.device, &desc, 0, 1);
        let (back, data) = gpu::buffer(
            &self.worker.device,
            D3D12_HEAP_TYPE_READBACK,
            total,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        self.worker
            .run(|list| read_sub(list, texture, 0, state, &back, f[0]))?;
        // SAFETY: the buffer's mapping; the copy into it has run.
        let bytes = unsafe { std::slice::from_raw_parts(data, total as usize) };
        write_at(&self.present_file, bytes, self.present_at)?;
        let id = r.resource(texture.as_raw());
        let (width, height, pitch) = (desc.Width as u32, desc.Height, f[0].Footprint.RowPitch);
        self.presents.push(wire::Present {
            submits: self.submits.len() as u32,
            res: id,
            width,
            height,
            format: desc.Format.0,
            pitch,
            file: self.present_at,
        });
        self.present_at += total;
        match gpu::rgb(width, height, pitch, desc.Format.0, bytes) {
            Some(rgb) => std::fs::write(
                r.folder.join(format!("frame-{}.png", self.frame)),
                crate::capture::png(width, height, &rgb),
            )?,
            None => r.problem("the presented format is not shown in a PNG"),
        }
        self.frame += 1;
        Ok(())
    }

    /// Writes `frame.bin`.
    fn finish(&mut self, r: &Recorder) -> Result<(), Fault> {
        let mut resources: Vec<wire::Resource> = Vec::new();
        {
            let names = lock(&r.names);
            let castable = lock(&r.castable);
            for res in read(&r.resources).values() {
                let state = match (res.is_buffer(), res.late) {
                    (true, _) => vec![COMMON],
                    (_, true) => vec![res.made_in as u32],
                    _ => self.states.get(res.id).unwrap_or(vec![COMMON]),
                };
                resources.push(wire::Resource {
                    id: res.id,
                    place: res.place.clone(),
                    desc: res.desc.clone(),
                    made_in: res.made_in,
                    clear: res.clear,
                    state,
                    idle: self.idle.contains(&res.id),
                    late: res.late,
                    name: names.get(&res.id).cloned().unwrap_or_default(),
                    castable: castable.get(&res.id).cloned().unwrap_or_default(),
                });
            }
        }
        resources.sort_by_key(|res| res.id);
        let mut heaps: Vec<wire::Heap> = {
            let all = lock(&r.heaps);
            let used: HashSet<u32> = resources
                .iter()
                .filter_map(|res| {
                    if let Place::Placed { heap, .. } = res.place {
                        Some(heap)
                    } else {
                        None
                    }
                })
                .collect();
            used.iter().filter_map(|id| all.get(id).cloned()).collect()
        };
        heaps.sort_by_key(|h| h.id);
        // What the lists name.
        let (mut psos, mut roots, mut signatures, mut queries) = (
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
        );
        for l in &self.lists {
            for c in Cmd::all(l)? {
                match c {
                    Cmd::Pipeline { pso } => _ = psos.insert(pso),
                    Cmd::RootSignature { root, .. } => _ = roots.insert(root),
                    Cmd::Indirect { signature, .. } => _ = signatures.insert(signature),
                    Cmd::BeginQuery { heap, .. }
                    | Cmd::EndQuery { heap, .. }
                    | Cmd::ResolveQuery { heap, .. } => _ = queries.insert(heap),
                    _ => {}
                }
            }
        }
        let pipelines: Vec<wire::Pipeline> = {
            let all = lock(&r.pipelines);
            let names = lock(&r.names);
            let mut out: Vec<wire::Pipeline> = psos
                .iter()
                .filter_map(|id| {
                    let parts = all.get(id)?;
                    Some(wire::Pipeline {
                        id: *id,
                        parts: parts.to_vec(),
                        name: names.get(id).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            out.sort_by_key(|p| p.id);
            out
        };
        roots.extend(pipelines.iter().flat_map(|p| &p.parts).filter_map(|p| {
            if let wire::Part::Root { root } = p {
                Some(*root)
            } else {
                None
            }
        }));
        let signatures: Vec<wire::Signature> = {
            let all = lock(&r.signatures);
            signatures
                .iter()
                .filter_map(|id| all.get(id).cloned())
                .collect()
        };
        roots.extend(signatures.iter().map(|s| s.root));
        roots.remove(&NONE);
        let roots: Vec<(u32, wire::Blob)> = {
            let all = lock(&r.roots);
            roots
                .iter()
                .filter_map(|id| Some((*id, wire::Blob(all.get(id)?.to_vec()))))
                .collect()
        };
        for ((what, before), (_, now)) in self.calls.iter().zip(not_recorded_calls()) {
            if now > *before {
                r.problem_times(what, now - before);
            }
        }
        let (adapter, vendor, device) = gpu::adapter(&self.worker.device);
        let mut notes = r.problems();
        // Which condition started the recording (`VICTORY_RECORD_WHEN`).
        notes.splice(0..0, super::when::fired().map(|f| f.line()));
        let bytes: u64 = self
            .contents
            .iter()
            .filter(|c| c.file != ZERO)
            .map(|c| c.len)
            .sum();
        notes.push(format!(
            "{} submissions, {} lists, {} resources, {} pipelines; {} MB of the card's memory, {} MB of changes; {:.1} s: {}",
            self.submits.len(),
            self.lists.len(),
            resources.len(),
            pipelines.len(),
            bytes >> 20,
            self.delta_at.load(Ordering::Relaxed) >> 20,
            self.began.elapsed().as_secs_f64(),
            self.took.iter().map(|(what, d)| format!("{what} {:.1} s", d.as_secs_f64())).collect::<Vec<_>>().join(", ")
        ));
        notes.push(self.looked.line());
        let total = self.delta_at.load(Ordering::Relaxed);
        notes.push(format!(
            "changes by the CPU and by the card kept apart (card.bin): {} MB the CPU's, to the word; {} MB the card's, by page; {} submissions not waited for",
            total.saturating_sub(self.card_bytes) >> 20,
            self.card_bytes >> 20,
            self.card_missed.len()
        ));
        for n in &notes {
            tracing::info!("frame recorder: {n}");
        }
        let frame = wire::Frame {
            adapter,
            vendor,
            device,
            notes: notes.clone(),
            heaps,
            resources,
            roots,
            codes: lock(&r.codes).all.clone(),
            pipelines,
            signatures,
            descriptor_heaps: self
                .heaps
                .iter()
                .map(|(h, runs)| wire::DescriptorHeap {
                    id: h.id,
                    kind: h.kind,
                    count: h.count,
                    flags: h.flags,
                    runs: runs.clone(),
                })
                .collect(),
            query_heaps: {
                let all = lock(&r.queries);
                queries
                    .iter()
                    .filter_map(|id| all.get(id).cloned())
                    .collect()
            },
            lists: self
                .lists
                .iter()
                .zip(&self.kinds)
                .map(|(l, &kind)| wire::List {
                    kind,
                    commands: wire::Blob(l.to_vec()),
                })
                .collect(),
            submits: std::mem::take(&mut self.submits),
            contents: std::mem::take(&mut self.contents),
            presents: std::mem::take(&mut self.presents),
        };
        let mut card = std::mem::take(&mut self.card);
        card.resize_with(frame.submits.len(), Vec::new);
        wire::CardWrites {
            submits: card,
            missed: std::mem::take(&mut self.card_missed),
        }
        .write(&r.folder.join("card.bin"))?;
        frame.write(&r.folder.join("frame.bin"))?;
        std::fs::write(r.folder.join("notes.txt"), notes.join("\n"))?;
        tracing::info!(folder = %r.folder.display(), "frame recorder: the frame is captured");
        Ok(())
    }
}

/// A part of a resource in a read-back buffer, `at` bytes in.
struct Piece {
    res: Arc<Res>,
    first: u64,
    count: u32,
    len: u64,
    at: u64,
}

/// The resources `pieces` read, once each, as pageables.
fn pageables(pieces: &[Piece]) -> Result<Vec<Option<ID3D12Pageable>>, Fault> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in pieces.iter().filter(|p| seen.insert(p.res.id)) {
        out.push(Some(p.res.object().cast::<ID3D12Pageable>()?));
    }
    Ok(out)
}

/// Writes `contents-progress.txt`: the copy list about to be sent of the
/// card's memory, one line per piece. Best effort: a capture does not fail
/// for it.
fn progress(folder: &std::path::Path, list: usize, written: u64, pieces: &[Piece], states: &States) {
    use std::fmt::Write as _;
    let mut text = format!(
        "copy list {list} of the card's memory, sent after {} MB written; its pieces (resource, description, first, count, bytes, how it got its memory, recorded states):\n",
        written >> 20
    );
    for p in pieces {
        let _ = writeln!(
            text,
            "{} {} {} {} {} {:?} {:?}",
            p.res.id,
            describe(&p.res),
            p.first,
            p.count,
            p.len,
            p.res.place,
            states.get(p.res.id)
        );
    }
    let _ = std::fs::write(folder.join("contents-progress.txt"), text);
}

/// Records the copies of `pieces` into `to`. Textures are moved to a state
/// they can be copied from and back.
fn copy_out(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    states: &States,
    pieces: &[Piece],
    to: &ID3D12Resource,
) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for p in pieces.iter().filter(|p| !p.res.is_buffer()) {
        if !seen.insert(p.res.id) {
            continue;
        }
        let from = states.get(p.res.id).unwrap_or(vec![COMMON]);
        // From the common state a texture is promoted by the copy.
        let to: Vec<u32> = from
            .iter()
            .map(|&s| {
                if s == COMMON || s & COPY_SOURCE != 0 {
                    s
                } else {
                    COPY_SOURCE
                }
            })
            .collect();
        gpu::moves(&p.res.object(), &from, &to, &mut before);
        gpu::moves(&p.res.object(), &to, &from, &mut after);
    }
    // SAFETY: an open list; live resources.
    unsafe {
        if !before.is_empty() {
            list.ResourceBarrier(&before);
        }
        for p in pieces {
            let object = p.res.object();
            if p.res.is_buffer() {
                list.CopyBufferRegion(to, p.at, &*object, p.first, p.len);
                continue;
            }
            let (all, _) =
                gpu::footprints(device, &gpu::to_desc(&p.res.desc), p.first as u32, p.count);
            for (i, mut f) in all.into_iter().enumerate() {
                f.Offset += p.at;
                list.CopyTextureRegion(
                    &gpu::placed_location(to, f),
                    0,
                    0,
                    0,
                    &gpu::sub_location(&object, p.first as u32 + i as u32),
                    None,
                );
            }
        }
        if !after.is_empty() {
            list.ResourceBarrier(&after);
        }
    }
}

/// Records the copy of a texture's subresource, in `state`, into `to`.
pub(super) fn read_sub(
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    sub: u32,
    state: u32,
    to: &ID3D12Resource,
    f: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) {
    let there = state == COMMON || state & COPY_SOURCE != 0;
    // SAFETY: an open list; live resources.
    unsafe {
        if !there {
            list.ResourceBarrier(&[gpu::transition(texture, ALL, state, COPY_SOURCE)]);
        }
        list.CopyTextureRegion(
            &gpu::placed_location(to, f),
            0,
            0,
            0,
            &gpu::sub_location(texture, sub),
            None,
        );
        if !there {
            list.ResourceBarrier(&[gpu::transition(texture, ALL, COPY_SOURCE, state)]);
        }
    }
}

/// A slot as it goes into the file: a constant buffer view's address as
/// buffer and offset.
fn resolved(r: &Recorder, mut s: Slot) -> Slot {
    let kind = i32::from_le_bytes([s.desc[4], s.desc[5], s.desc[6], s.desc[7]]);
    if s.kind == slot::SRV
        && s.described != 0
        && kind == D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0
    {
        r.problem("views of acceleration structures are null in the capture");
        return Slot {
            kind: slot::SRV,
            ..Slot::EMPTY
        };
    }
    if s.kind == slot::CBV && s.described != 0 {
        match r.va(s.address()) {
            Va::At { res, offset } => {
                s.res = res;
                s.set_address(offset);
            }
            Va::Null {} => {}
            Va::Unknown { .. } => {
                // Its buffer is gone: nothing may read it.
                s = Slot {
                    kind: slot::CBV,
                    ..Slot::EMPTY
                };
            }
        }
    }
    s
}

/// The slots as runs of equal ones, empty ones left out.
fn runs_of(r: &Recorder, all: &[Slot]) -> Vec<(u32, u32, Slot)> {
    let mut runs: Vec<(u32, u32, Slot)> = Vec::new();
    for (i, s) in all.iter().enumerate() {
        if s.kind == slot::EMPTY {
            continue;
        }
        match runs.last_mut() {
            Some((first, n, same)) if *first + *n == i as u32 && same == s => *n += 1,
            _ => runs.push((i as u32, 1, *s)),
        }
    }
    for run in &mut runs {
        run.2 = resolved(r, run.2);
    }
    runs
}

/// Whether all bytes are zero.
fn zero(bytes: &[u8]) -> bool {
    // SAFETY: any bytes are a number.
    let (a, b, c) = unsafe { bytes.align_to::<u128>() };
    a.iter().chain(c).all(|&x| x == 0) && b.iter().all(|&x| x == 0)
}

/// Space left free on the capture's disk after the contents are written:
/// a full disk breaks the machine, and the capture with it.
const DISK_RESERVE: u64 = 2 << 30;

/// Whether `bytes` more fit on the capture's disk with [`DISK_RESERVE`] to
/// spare (`VICTORY_RECORD_DISK=any`: no check). The contents are at most
/// that: pieces of zeros are not written.
fn room(r: &Recorder, bytes: u64) -> Result<(), Fault> {
    if std::env::var("VICTORY_RECORD_DISK").is_ok_and(|v| v == "any") {
        return Ok(());
    }
    let wide: Vec<u16> = r.folder.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path and an out value of ours.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    let mib = |b: u64| b >> 20;
    if ok != 0 && free < bytes + DISK_RESERVE {
        return Err(format!(
            "the contents need up to {} MiB and {} MiB are free on the capture's disk ({} MiB kept free; VICTORY_RECORD_DISK=any: no check)",
            mib(bytes),
            mib(free),
            mib(DISK_RESERVE)
        )
        .into());
    }
    tracing::info!(contents_mib = mib(bytes), free_mib = mib(free), "frame recorder: the contents fit on the disk");
    Ok(())
}

fn write_at(file: &File, mut bytes: &[u8], mut at: u64) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let n = file.seek_write(bytes, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
        at += n as u64;
    }
    Ok(())
}

/// Compares `len` bytes at `live` with those at `kept`, page by page, brings
/// the changed ones in `kept` up to date, and answers their runs: whole
/// pages, or the changed 4-byte words of those `exact` marks (a bit per page
/// of the buffer, and the page `live` is in it; `live` and `kept` are
/// aligned alike). With `sums` (a hash per whole page of `kept`, from
/// `live`'s page start, 0 where not known), a whole page whose hash is
/// unchanged is not compared, and the sums are kept up to date.
///
/// # Safety
/// Both are `len` bytes; `kept`, and `sums` for its pages, are the
/// caller's alone.
unsafe fn changed_runs(
    live: *const u8,
    kept: *mut u8,
    sums: Option<*mut u64>,
    len: usize,
    exact: Option<(&[u64], usize)>,
) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut add = |from: usize, to: usize| match runs.last_mut() {
        Some(last) if last.1 == from => last.1 = to,
        _ => runs.push((from, to)),
    };
    // Read once: title threads may write it meanwhile, and what is kept is
    // what was compared.
    let mut page = [0u8; PAGE];
    let mut at = 0;
    while at < len {
        let n = PAGE.min(len - at);
        // SAFETY: the caller's.
        unsafe {
            std::ptr::copy_nonoverlapping(live.add(at), page.as_mut_ptr(), n);
            // A whole page's hash, when it has a sum to compare with: equal,
            // the kept page is not read.
            let sum = sums.filter(|_| n == PAGE).map(|s| s.add(at / PAGE));
            let hash = sum.map(|_| page_hash(&page));
            if let (Some(s), Some(h)) = (sum, hash)
                && *s == h
            {
                at += n;
                continue;
            }
            let (now, was) = (&page[..n], std::slice::from_raw_parts_mut(kept.add(at), n));
            let p = exact.map(|(bits, first)| (bits, first + at / PAGE));
            match (sum, hash) {
                (Some(s), Some(h)) => *s = h,
                // Part of a page: what is kept changes in part, its hash is
                // no longer known.
                _ => {
                    if let Some(s) = sums {
                        *s.add(at / PAGE) = 0;
                    }
                }
            }
            if now != was {
                if p.is_some_and(|(bits, p)| bits[p / 64] & 1 << (p % 64) != 0) {
                    for (w, (a, b)) in now.chunks(4).zip(was.chunks(4)).enumerate() {
                        if a != b {
                            add(at + w * 4, at + w * 4 + a.len());
                        }
                    }
                } else {
                    add(at, at + n);
                }
                was.copy_from_slice(now);
            }
        }
        at += n;
    }
    runs
}

/// Threads a look compares with: every logical processor (hashing pages
/// is work for each; 1 GiB, 1% changed: 41 GB/s with 6 threads of 12, 50
/// with 12, `compare_speed`).
fn compare_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 16)
}

/// A page's hash for [`CpuBuffer::sums`]: never 0 (not known). xxh3, not a
/// linear sum, where changes such as two flipped top bits cancel.
fn page_hash(page: &[u8]) -> u64 {
    xxhash_rust::xxh3::xxh3_64(page).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_pages_are_found_by_write_watch() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        let len = 70 * PAGE;
        // SAFETY: a fresh allocation, freed at the end.
        let at = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        }
        .cast::<u8>();
        assert!(!at.is_null());
        let mut dirty = vec![u64::MAX; 70usize.div_ceil(64)];
        let mut found = Vec::new();
        // SAFETY: the allocation above.
        unsafe {
            assert!(watch_reset(at, len));
            assert!(!watch_reset(at.add(1), len - 1), "not by pages");
            // At first all is unknown: what a part reads is compared once.
            assert_eq!(
                to_compare(Some(&mut dirty), 100, 2 * PAGE + 5, len),
                [(0, 3 * PAGE)]
            );
            assert!(to_compare(Some(&mut dirty), 0, 3 * PAGE, len).is_empty());
            at.add(PAGE + 7).write_volatile(1);
            at.add(66 * PAGE).write_volatile(2);
            assert!(watch_take(at, len, &mut dirty, &mut found));
            assert_eq!(
                to_compare(Some(&mut dirty), 0, 3 * PAGE, len),
                [(PAGE, 2 * PAGE)]
            );
            // Taken and reset: not seen again until written again.
            assert!(watch_take(at, len, &mut dirty, &mut found));
            assert!(to_compare(Some(&mut dirty), 0, 3 * PAGE, len).is_empty());
            assert_eq!(
                to_compare(Some(&mut dirty), 60 * PAGE, len, len - 10),
                [(60 * PAGE, len - 10)],
                "never compared before; to the end of the buffer"
            );
            at.add(66 * PAGE).write_volatile(3);
            assert!(watch_take(at, len, &mut dirty, &mut found));
            assert_eq!(
                to_compare(Some(&mut dirty), 0, len, len),
                [(3 * PAGE, 60 * PAGE), (66 * PAGE, 67 * PAGE)],
                "those never compared, and the one written"
            );
            let mut plain = vec![0u64; 2];
            assert!(
                !watch_take(plain.as_ptr().cast(), PAGE, &mut plain, &mut found),
                "the heap"
            );
            assert_eq!(VirtualFree(at.cast(), 0, MEM_RELEASE), 1);
        }
        assert_eq!(to_compare(None, 3, 9, 10), [(3, 9)]);
    }

    #[test]
    fn changes_are_found_by_page() {
        let mut live = vec![0u8; 5 * PAGE + 100];
        let mut kept = live.clone();
        let find = |live: &[u8], kept: &mut [u8]| {
            // SAFETY: two arrays of one length.
            unsafe { changed_runs(live.as_ptr(), kept.as_mut_ptr(), None, live.len(), None) }
        };
        assert!(find(&live, &mut kept).is_empty());
        live[PAGE + 5] = 1;
        live[2 * PAGE] = 2;
        live[5 * PAGE + 99] = 3;
        assert_eq!(
            find(&live, &mut kept),
            [(PAGE, 3 * PAGE), (5 * PAGE, 5 * PAGE + 100)]
        );
        assert_eq!(live, kept);
        assert!(find(&live, &mut kept).is_empty());
    }

    #[test]
    fn changes_are_found_by_word() {
        let mut live = vec![0u8; 2 * PAGE + 6];
        let mut kept = live.clone();
        let all = [u64::MAX];
        let mut sums = vec![0u64; live.len().div_ceil(PAGE)];
        let sums = sums.as_mut_ptr();
        let find = |live: &[u8], kept: &mut [u8]| {
            // SAFETY: two arrays of one length, a sum per page.
            unsafe {
                changed_runs(
                    live.as_ptr(),
                    kept.as_mut_ptr(),
                    Some(sums),
                    live.len(),
                    Some((&all, 0)),
                )
            }
        };
        live[5] = 1;
        live[8] = 2;
        live[PAGE - 1] = 3;
        live[PAGE] = 4;
        live[2 * PAGE + 5] = 5;
        // Words 4..12 run together, the last word of the first page runs
        // into the first of the second; the tail is a part of a word.
        assert_eq!(
            find(&live, &mut kept),
            [(4, 12), (PAGE - 4, PAGE + 4), (2 * PAGE + 4, 2 * PAGE + 6)]
        );
        assert_eq!(live, kept);
        assert!(find(&live, &mut kept).is_empty());
        // A page not looked at before is taken whole: what is kept of it is
        // zeros, not what it held (here only page 1 was looked at).
        let second = [0b10];
        live[PAGE + 9] = 6;
        live[2 * PAGE + 4] = 7;
        // SAFETY: as above.
        let runs = unsafe {
            changed_runs(
                live.as_ptr(),
                kept.as_mut_ptr(),
                Some(sums),
                live.len(),
                Some((&second, 0)),
            )
        };
        assert_eq!(runs, [(PAGE + 8, PAGE + 12), (2 * PAGE, 2 * PAGE + 6)]);
    }

    /// A page's hash spares reading what is kept where nothing changed,
    /// and a look at part of a page forgets it: what is kept changed there.
    #[test]
    fn page_hashes_skip_unchanged_pages_and_part_looks_forget_them() {
        let mut live = vec![7u8; 3 * PAGE];
        let mut kept = vec![0u8; 3 * PAGE];
        let mut sums = vec![0u64; 3];
        let look = |live: &[u8], kept: &mut [u8], sums: &mut [u64], from: usize, len: usize| {
            // SAFETY: arrays of one length, a sum per page; `from` on a page.
            unsafe {
                changed_runs(
                    live.as_ptr().add(from),
                    kept.as_mut_ptr().add(from),
                    Some(sums.as_mut_ptr().add(from / PAGE)),
                    len,
                    None,
                )
            }
        };
        assert_eq!(look(&live, &mut kept, &mut sums, 0, 3 * PAGE), [(0, 3 * PAGE)]);
        assert!(sums.iter().all(|&s| s != 0));
        // What is kept but unread where the hash matches: a stale kept page
        // is not seen (the hash stands for it).
        kept[PAGE + 1] = 9;
        assert!(look(&live, &mut kept, &mut sums, 0, 3 * PAGE).is_empty());
        kept[PAGE + 1] = 7;
        live[2 * PAGE + 3] = 1;
        assert_eq!(look(&live, &mut kept, &mut sums, 0, 3 * PAGE), [(2 * PAGE, 3 * PAGE)]);
        // A look at part of the first page changes what is kept there.
        live[10] = 3;
        assert_eq!(look(&live, &mut kept, &mut sums, 0, 100), [(0, 100)]);
        assert_eq!(sums[0], 0, "a part look forgets the page's hash");
        live[10] = 7;
        assert_eq!(look(&live, &mut kept, &mut sums, 0, 3 * PAGE), [(0, PAGE)]);
        assert_eq!(live, kept);
    }

    /// Compares 1 GiB as the recorder does, with and without page hashes,
    /// 1% of pages changed between looks (`--ignored --nocapture`).
    #[test]
    #[ignore = "a measure, not a check"]
    fn compare_speed() {
        let len = 1usize << 30;
        let threads = compare_threads();
        let mut live = vec![0u8; len];
        for (i, b) in live.iter_mut().enumerate() {
            *b = (i.wrapping_mul(2654435761) >> 13) as u8;
        }
        for hashed in [false, true] {
            let mut kept = live.clone();
            let mut sums = vec![0u64; len / PAGE];
            let mut best = f64::MAX;
            for round in 0..4usize {
                for p in (round..len / PAGE).step_by(100) {
                    live[p * PAGE + 8] ^= 1;
                }
                struct P(*const u8, *mut u8, *mut u64);
                // SAFETY: each thread its own chunks.
                unsafe impl Sync for P {}
                let ptrs = P(live.as_ptr(), kept.as_mut_ptr(), sums.as_mut_ptr());
                let next = AtomicUsize::new(0);
                let began = Instant::now();
                std::thread::scope(|scope| {
                    for _ in 0..threads {
                        scope.spawn(|| {
                            let ptrs = &ptrs;
                            loop {
                                let at = next.fetch_add(1, Ordering::Relaxed) * CHUNK;
                                if at >= len {
                                    break;
                                }
                                // SAFETY: a chunk of each array, this thread's.
                                unsafe {
                                    let sums = hashed.then(|| ptrs.2.add(at / PAGE));
                                    changed_runs(ptrs.0.add(at), ptrs.1.add(at), sums, CHUNK, None);
                                }
                            }
                        });
                    }
                });
                if round > 0 {
                    best = best.min(began.elapsed().as_secs_f64());
                }
            }
            println!(
                "hashed {hashed}: 1 GiB in {:.1} ms, {:.1} GB/s compared ({threads} threads)",
                best * 1e3,
                len as f64 / best / 1e9
            );
        }
    }

    #[test]
    fn what_a_submission_may_write() {
        let mut reads = Reads::default();
        reads.note(&[
            Cmd::RootView { graphics: false, kind: slot::UAV, param: 0, va: Va::At { res: 3, offset: 0 } },
            Cmd::RootView { graphics: false, kind: slot::SRV, param: 1, va: Va::At { res: 4, offset: 0 } },
            Cmd::CopyBuffer { dst: 9, dst_at: 8192, src: 4, src_at: 0, len: 16 },
        ]);
        let none = Viewed::default();
        let mut writable = Viewed::default();
        writable.add(&Slot { kind: slot::UAV, res: 5, ..Slot::EMPTY });
        // No shader runs yet: views are not written, the copy is.
        assert!(reads.written_pages(3, 100, &none).is_empty(), "a UAV root view, no work");
        assert!(reads.written_pages(5, 100, &writable).is_empty(), "a UAV descriptor, no work");
        assert_eq!(reads.written_pages(9, 1 << 20, &none), [(8192, 12288)]);
        reads.note(&[Cmd::Dispatch { groups: [1, 1, 1] }]);
        assert_eq!(reads.written_pages(3, 100, &none), [(0, 100)], "a UAV root view");
        assert!(reads.written_pages(4, 1 << 20, &none).is_empty(), "read only");
        assert_eq!(reads.pages(4, 1 << 20, &none), [(0, 1 << 20)]);
        assert_eq!(reads.written_pages(9, 1 << 20, &none), [(8192, 12288)], "a copy's destination");
        assert_eq!(reads.written_pages(5, 100, &writable), [(0, 100)], "a UAV descriptor");
    }

    #[test]
    fn what_a_submission_reads() {
        let mut reads = Reads::default();
        let part = |from, len| Cmd::CopyBuffer {
            dst: 9,
            dst_at: 0,
            src: 1,
            src_at: from,
            len,
        };
        reads.note(&[
            part(100, 50),
            part(4000, 200),
            part(20_000, 1),
            Cmd::CopyTexture {
                dst: Loc::Sub { res: 9, sub: 0 },
                at: [0; 3],
                src: Loc::Placed {
                    res: 2,
                    offset: 4096,
                    format: 28,
                    size: [16, 16, 1],
                    pitch: 256,
                },
                part: None,
            },
            Cmd::Indirect {
                signature: 1,
                most: 1,
                args: 3,
                at: 8,
                count: 0,
                count_at: 0,
            },
            Cmd::RootView {
                graphics: true,
                kind: slot::CBV,
                param: 0,
                va: Va::At { res: 4, offset: 5 },
            },
        ]);
        let none = Viewed::default();
        assert_eq!(reads.pages(1, 1 << 20, &none), [(0, 8192), (16384, 20480)]);
        assert_eq!(
            reads.pages(1, 20_100, &none),
            [(0, 8192), (16384, 20_100)],
            "its end"
        );
        assert_eq!(reads.pages(2, 1 << 20, &none), [(4096, 8192)]);
        assert_eq!(reads.pages(3, 100, &none), [(0, 100)]);
        assert_eq!(reads.pages(4, 100, &none), [(0, 100)]);
        let mut viewed = Viewed::default();
        viewed.add(&Slot {
            kind: slot::SRV,
            res: 5,
            ..Slot::EMPTY
        });
        assert_eq!(
            reads.pages(5, 100, &viewed),
            [(0, 100)],
            "a view without a description names all of it"
        );
        assert!(reads.pages(5, 100, &none).is_empty());
        assert_eq!(
            reads.pages(9, 100, &none),
            [(0, 100)],
            "a copy's destination: the look after the submission takes what the card wrote"
        );
        // A view's range: its pages, with what copies read.
        let mut cbv = Slot {
            kind: slot::CBV,
            described: 1,
            res: 2,
            ..Slot::EMPTY
        };
        cbv.set_address(65536);
        cbv.desc[8..12].copy_from_slice(&256u32.to_le_bytes());
        viewed.add(&cbv);
        assert_eq!(reads.pages(2, 1 << 20, &viewed), [(4096, 8192), (65536, 69632)]);
    }

    /// A buffer view's description, as D3D12 lays it out.
    fn buffer_view(kind: u8, first: u64, n: u32, stride: u32, flags: u32) -> Slot {
        let mut s = Slot {
            kind,
            described: 1,
            res: 7,
            ..Slot::EMPTY
        };
        let at = if kind == slot::SRV { 16 } else { 8 };
        s.desc[4..8].copy_from_slice(&1u32.to_le_bytes());
        s.desc[at..at + 8].copy_from_slice(&first.to_le_bytes());
        s.desc[at + 8..at + 12].copy_from_slice(&n.to_le_bytes());
        s.desc[at + 12..at + 16].copy_from_slice(&stride.to_le_bytes());
        s.desc[32..36].copy_from_slice(&flags.to_le_bytes());
        s
    }

    #[test]
    fn what_buffer_views_name() {
        assert_eq!(buffer_view(slot::SRV, 10, 4, 0, 1).buffer_bytes(), Some((40, 56)), "raw");
        assert_eq!(buffer_view(slot::SRV, 2, 3, 12, 0).buffer_bytes(), Some((24, 60)), "structured");
        assert_eq!(buffer_view(slot::SRV, 1, 1, 0, 0).buffer_bytes(), Some((16, 32)), "typed");
        assert_eq!(buffer_view(slot::UAV, 4, 2, 8, 0).buffer_bytes(), Some((32, 48)));
        let mut texture = buffer_view(slot::SRV, 0, 1, 0, 0);
        texture.desc[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(texture.buffer_bytes(), None, "not a buffer view");
        let mut viewed = Viewed::default();
        for (first, n) in [(0, 4), (100, 4), (2, 4), (50, 1), (6, 44)] {
            viewed.add(&buffer_view(slot::SRV, first, n, 0, 1));
        }
        assert_eq!(viewed.parts[&7], [(0, 204), (400, 416)], "merged");
        viewed.add(&Slot {
            kind: slot::UAV,
            res: 7,
            ..Slot::EMPTY
        });
        assert!(viewed.whole.contains(&7) && !viewed.parts.contains_key(&7));
    }

    #[test]
    fn zeros() {
        assert!(zero(&[]));
        assert!(zero(&[0; 1001]));
        for i in [0, 7, 500, 1000] {
            let mut b = [0u8; 1001];
            b[i] = 1;
            assert!(!zero(&b));
        }
    }
}
