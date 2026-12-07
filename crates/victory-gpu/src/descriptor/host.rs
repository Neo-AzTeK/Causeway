//! Host descriptor heaps behind the title's shader-visible heaps (decision
//! 0007, step 3). Translated shaders index the heaps directly at the
//! title's descriptor positions, so each host heap keeps the title heap's
//! order: slot `i` is made from what the title wrote at slot `i`, when it
//! writes it (view creation and descriptor copies) and again when a draw
//! reads it through a table and finds the slot changed.

use std::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use victory_shader::emit::MEMORY_VIEWS;

use super::{VIEW_TAG, View, view_at};
use crate::host::host;

pub(crate) struct HostHeap {
    pub(crate) heap: ID3D12DescriptorHeap,
    cpu: usize,
    step: u32,
    /// Slots mirroring the title's; view heaps have `dynamic` more.
    count: u32,
    /// Dynamic slots past `count` (none in sampler heaps): [`DYNAMIC`]
    /// where the host takes them, else [`MIN_DYNAMIC`]; in a capped view
    /// heap [`REMAP_SLOTS`] more, which its pool slots come from.
    dynamic: u32,
    sampler: bool,
    /// The title heap's slots: more than `count` in a view heap the host
    /// caps, whose title slots from `count` on are made in pool slots.
    title_count: u32,
    /// The heap's slots.
    total: u32,
    /// Capped view heaps: per title slot from `count` on, the pool slot it
    /// is made in (0: none), and how many it has. Pool slots are dynamic
    /// ones, single and taken from the range's top, [`REMAP_SLOTS`] at
    /// most, so lists keep [`MIN_DYNAMIC`] at least; the pool has what
    /// lists leave (tens of slots in the world, thousands at the menus).
    /// Locked before `next`.
    remapped: Mutex<(Vec<u32>, u32)>,
    /// Pool slots given up, with the [`crate::host::quiet_points`] count
    /// then: taken again only after the GPU work running then has run (a
    /// shader of a running submission may still read one through its remap
    /// entry). Locked after `remapped` and `next`.
    retired: Mutex<Vec<(u64, u32)>>,
    /// The record (view index and generation) each slot was last made from.
    made: Mutex<Made>,
    /// Per title slot, the record key it was made from, once made in full
    /// and not left for draws (`Made::postponed`), or noted past the host's
    /// slots; [`EMPTY`] where no record is and nothing is left to undo; 0
    /// otherwise. A table read
    /// of a slot ready with the record the title holds there takes no lock
    /// ([`HostHeap::mirror`]): the draw names the slot, whose descriptor the
    /// card reads when the list runs, so the read is as if it had taken
    /// `made` before a writer that holds it now. Set only under `made`.
    ready: Box<[std::sync::atomic::AtomicU64]>,
    /// Per title slot, the frame (plus one; 0: never) a draw last read it
    /// through a table, wrapping.
    tabled: Box<[std::sync::atomic::AtomicU32]>,
    /// The host resource each slot views, held while the slot does: shaders
    /// index heaps directly, so a slot the title has not rewritten since it
    /// released the resource may still be read, and a freed host resource
    /// read there is a GPU page fault (the console reads stale memory).
    /// With it the view's own copy of title memory, if it has one.
    kept: Mutex<Vec<Kept>>,
    /// [`crate::shadow::let_go_count`] when the slots over copies let go were
    /// last made again ([`HostHeap::remake_let_go`]).
    let_go_seen: std::sync::atomic::AtomicU64,
    /// Whether its texture queue goes by read marks
    /// (`crate::shader_cache::read_marks`): only slots shaders read are
    /// made, and unread ones given back. Tests of the queue without marks
    /// turn it off ([`HostHeap::without_read_marks`]).
    by_reads: std::sync::atomic::AtomicBool,
    /// The lowest fence value of [`Made::residing`] (`u64::MAX`: none),
    /// written under its lock: every heap-indexing draw serves the queue,
    /// and takes the lock only once a batch may be resident.
    residing_first: std::sync::atomic::AtomicU64,
    /// [`Made::served`], read without its lock: calls after a frame's first
    /// leave at once.
    served: std::sync::atomic::AtomicU64,
    /// Whether [`Made::making`] holds slots, and the makers' count
    /// ([`crate::resource::made_by_makers`]) when last looked at: a call
    /// takes the lock for them only once a maker made one since.
    making: std::sync::atomic::AtomicBool,
    makers_seen: std::sync::atomic::AtomicU64,
    /// Where the search for free dynamic slots starts, which are taken (by
    /// lists not yet reset, pairs, pool slots), where the search from the
    /// range's top end down starts, and how many are taken.
    next: Mutex<(u32, Vec<bool>, u32, u32)>,
    /// The most dynamic slots taken since the usage line last logged
    /// (`note_usage`), and what they were held for then (`held`), sampled
    /// as slots are taken: the line's counts are of the moment it logs,
    /// which may not be the peak. Locked after `next`.
    #[cfg(feature = "diagnostics")]
    peak: Mutex<(u32, [i64; 7])>,
    /// Slot pairs kept for host copies' views (`crate::memory`), past the
    /// dynamic slots and below the null buffer views: the next never
    /// taken, those given back, and where they end.
    pairs: Mutex<(u32, Vec<u32>)>,
    pairs_end: u32,
    /// View heaps: the view-stride table translated shaders read
    /// (`victory_shader::emit::VIEW_STRIDES`): the header (the heap's last
    /// index, the null SRV's; the first remapped title slot, `count` (the
    /// heap's end where it is not capped), and
    /// how many remap entries there are), then a dword per slot, the byte
    /// stride of the buffer view there, 0 for none; then the remap entries,
    /// per title slot from `count` on the host slot it is made in (the null
    /// SRV's for none; one entry at least). Mapped at the address kept
    /// beside it.
    strides: Option<(ID3D12Resource, usize)>,
    /// View heaps: the view-mark table translated shaders read
    /// (`victory_shader::emit`, "Write marks"), two dwords per slot as the
    /// stride table has one: the mark bit and phase of the unordered buffer
    /// view there, `VIEW_MARK_NONE` for none. Mapped at the address kept
    /// beside it.
    marks: Option<(ID3D12Resource, usize)>,
    /// Per title slot, the title address of the buffer view it holds, as a
    /// buffer descriptor's dwords 0 and 1 (shaders reading a descriptor's
    /// address as data, `crate::memory`): the buffer, its mapping and host
    /// address, made on first use.
    addresses: std::sync::OnceLock<Option<(ID3D12Resource, usize, u64)>>,
    /// What the title slots view that title memory feeds (`crate::bindless`).
    pub(crate) viewed: std::sync::Arc<crate::bindless::Viewed>,
    /// Sampler heaps: whether it holds the reserved immediate samplers
    /// (`crate::pipeline::samplers`).
    reserved_samplers: bool,
}

/// Host heaps' GPU ranges (start, bytes, bytes per slot, sampler), for
/// device-removed reports: a shader indexing a heap past its end faults.
static GPU_RANGES: Mutex<Vec<(u64, u64, u64, bool)>> = Mutex::new(Vec::new());

/// For device-removed reports: where host GPU address `va` lies against
/// the host descriptor heaps.
pub(crate) fn near_heaps(va: u64) -> String {
    let ranges = GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for &(start, bytes, step, sampler) in ranges.iter() {
        let kind = if sampler { "sampler" } else { "view" };
        let place = if va < start {
            format!("{:#x} below", start - va)
        } else if va < start + bytes {
            format!("inside, slot {}", (va - start) / step)
        } else {
            format!("{:#x} past its end (slot {})", va - start - bytes, (va - start) / step)
        };
        text.push_str(&format!("; {kind} heap {start:#x}+{bytes:#x}: {place}"));
    }
    text
}

/// Bytes a raw buffer view holds at most: D3D12 limits a buffer view to
/// 2^27 elements, of 4 bytes in a raw view.
pub(crate) const RAW_VIEW_LIMIT: u64 = 4 << 27;

/// The host's limit for shader-visible view heaps on resource binding
/// tiers 1 and 2; tier 3 hardware may take more.
const PORTABLE_VIEWS: u32 = 1_000_000;

/// Per title slot: the record (view index and generation) it was last made
/// from or, a table's slot past a capped heap's own, noted for
/// ([`HostHeap::tabled`]), 0 for none; and whether that view was left for
/// draws to make (`HostHeap::mirror`'s postponed placed textures).
struct Made {
    keys: Vec<u64>,
    postponed: Vec<bool>,
    /// The postponed slots, waiting to be made for shaders that pick
    /// textures by index ([`HostHeap::serve_textures`]).
    queue: std::collections::BTreeMap<u32, Waiting>,
    /// Writes into `queue` so far: its order, newest first.
    writes: u64,
    /// The last frame the queue was served in (plus one; 0: never).
    served: u64,
    /// Per title slot, the frame (plus one; 0: never) shaders last read it
    /// by index (read marks), wrapping.
    read_at: Vec<u32>,
    /// Slots made with a view of a host texture ([`holds_texture`]: one the
    /// title placed, by the queue or for a table, or one it made with its
    /// memory, when written), by title slot, with their records: given back
    /// (null, waiting again) once shaders stop reading them, if no table read
    /// them, and memory is short ([`HostHeap::give_back_unread`]).
    textures_made: std::collections::BTreeMap<u32, u64>,
    /// Slots the queue picked whose textures were asked to be made resident
    /// ([`crate::resource::make_resident_now`]), by the fence value that says
    /// they are: written once it is reached ([`HostHeap::write_resident`]),
    /// left out of the picking until then. The textures are held meanwhile.
    residing: Vec<Residing>,
    residing_slots: std::collections::HashSet<u32>,
    /// Slots the queue picked whose textures the texture makers make
    /// ([`crate::resource::made_or_later`]), with them: asked to be made
    /// resident as soon as made ([`HostHeap::write_made`]), not a frame
    /// later, and left out of the picking until then.
    making: Vec<((u32, u64, bool), HostCopy)>,
    making_slots: std::collections::HashSet<u32>,
}

/// [`HostHeap::ready`] for a slot holding no record with its key forgotten
/// and no pool slot: generation 0, which no record has.
const EMPTY: u64 = 1;

/// Frames without a read (read marks or a table) after which a slot made
/// with a placed texture's view may be given back when video memory is
/// short: given back too soon, a slot read now and then reads null for a
/// frame and is made again ([`HostHeap::give_back_unread`]).
const UNREAD_FRAMES: u32 = 30;
/// Slots given back in one frame at most.
const GIVEN_BACK_PER_FRAME: usize = 1024;

/// A title texture's host copy, as the texture queue holds it.
type HostCopy = std::sync::Arc<crate::resource::HostTexture>;

/// A batch of [`Made::residing`]: the fence value, its slots (index, handle,
/// read) and their textures.
type Residing = (u64, Vec<(u32, u64, bool)>, Vec<HostCopy>);

/// A postponed slot in [`Made::queue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Waiting {
    /// The frame from which it is made.
    due: u64,
    /// Which write put it there (higher: newer).
    write: u64,
    /// Its record in title memory.
    handle: u64,
    /// Shaders read its slot (read marks): made before the others.
    read: bool,
}

/// Frames for which a slot a draw read through a table counts as a table's:
/// its texture is likely made by that draw, so a new write of it waits
/// [`TABLED_GRACE`] frames before the queue makes it. The title builds
/// tables per draw and writes thousands of such views a frame; served first,
/// they would hold back the textures shaders pick by index. Figures from
/// VIctory-Belobug-AMD (descriptor/host.rs, GPL-3.0-or-later).
const TABLED_FRAMES: u64 = 240;
const TABLED_GRACE: u64 = 8;
/// Whether a slot last read through a table at `stamp` ([`Made::tabled`])
/// counts as a table's in `frame` ([`TABLED_FRAMES`]).
fn lately(stamp: u32, frame: u64) -> bool {
    stamp != 0 && u64::from((frame as u32).wrapping_sub(stamp - 1)) <= TABLED_FRAMES
}

/// Slots the queue makes in one frame at most, per heap: uploading a host
/// texture costs time in the frame that does it (making one is the texture
/// makers', `crate::resource::made_or_later`). The world's first frames
/// take seconds each, with thousands of read slots waiting.
const SERVED_PER_FRAME: usize = 1024;
/// Slots the queue makes between two looks at the memory line.
const SERVED_BATCH: usize = 32;
/// Slots the queue looks at in one frame at most, per heap: those whose
/// textures are not made yet go to the texture makers, beyond the frame's
/// share ([`SERVED_PER_FRAME`]), so the share goes to slots it can make.
const LOOKED_PER_FRAME: usize = 4 * SERVED_PER_FRAME;
/// Frames a slot the queue could not make waits before it is tried again:
/// long enough that a texture the host has no memory for does not take the
/// frame's share every frame.
const RETRY_FRAMES: u64 = 30;

/// Longest wait between two texture queue lines (diagnostics), in ms.
#[cfg(feature = "diagnostics")]
const QUEUE_LINE_MS: u128 = 5_000;

/// Whether the queue served in `frame` logs its line: every 64th frame, or
/// [`QUEUE_LINE_MS`] after the last line.
#[cfg(feature = "diagnostics")]
fn queue_line_due(frame: u64) -> bool {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let due = frame.is_multiple_of(64) || last.is_none_or(|t| now.duration_since(t).as_millis() >= QUEUE_LINE_MS);
    if due {
        *last = Some(now);
    }
    due
}

/// The textures of slots the queue made for being read, by kind
/// (diagnostics): which kinds a GPU hang follows (problem
/// placed-texture-slots), and `VICTORY_READ_MAKE_DIMS=<d>,...` to make
/// only read slots of those resource dimensions (D3D12: 2 one, 3 two,
/// 4 three dimensions).
#[cfg(feature = "diagnostics")]
mod read_kinds {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};

    /// Dimension, format, width, height, depth and levels.
    type Kind = (u32, u32, u64, u32, u32);

    /// Slots made, by kind.
    static MADE: Mutex<BTreeMap<Kind, u32>> = Mutex::new(BTreeMap::new());

    pub(super) fn allowed(dimension: u32) -> bool {
        static DIMS: OnceLock<Option<Vec<u32>>> = OnceLock::new();
        DIMS.get_or_init(|| {
            let dims = std::env::var("VICTORY_READ_MAKE_DIMS").ok()?;
            let dims: Vec<u32> = dims.split(',').filter_map(|d| d.trim().parse().ok()).collect();
            tracing::warn!(?dims, "VICTORY_READ_MAKE_DIMS: read slots made only of these resource dimensions");
            Some(dims)
        })
        .as_ref()
        .is_none_or(|d| d.contains(&dimension))
    }

    /// Whether the queue may make `w` now: not a read slot of a kind the
    /// switch leaves out.
    pub(super) fn allowed_slot(w: &super::Waiting) -> bool {
        match super::super::view(w.handle) {
            Some(super::View::Placed(_, resource, _)) if w.read => allowed(resource[0]),
            _ => true,
        }
    }

    pub(super) fn note(resource: &[u32; 14]) {
        let kind = (resource[0], resource[8], u64::from(resource[4]) | u64::from(resource[5]) << 32, resource[6], resource[7]);
        *MADE.lock().unwrap_or_else(|e| e.into_inner()).entry(kind).or_insert(0) += 1;
    }

    /// The kinds made since the last line, most made first (12 at most).
    pub(super) fn log() {
        let made = std::mem::take(&mut *MADE.lock().unwrap_or_else(|e| e.into_inner()));
        if made.is_empty() {
            return;
        }
        let mut kinds: Vec<_> = made.into_iter().collect();
        kinds.sort_by_key(|k| std::cmp::Reverse(k.1));
        let text: Vec<String> = kinds
            .iter()
            .take(12)
            .map(|((dim, format, w, h, dl), n)| format!("{n}x dim {dim} f{format} {w}x{h} depth/levels {dl:#x}"))
            .collect();
        tracing::info!("made for being read, by kind ({} kinds): {}", kinds.len(), text.join(", "));
    }
}

/// Without diagnostics the queue makes every kind.
#[cfg(not(feature = "diagnostics"))]
mod read_kinds {
    pub(super) fn allowed_slot(_: &super::Waiting) -> bool {
        true
    }
}

/// Host view heap slots shaders read since the last served frame (read
/// marks, [`note_reads`]), sorted.
static READ: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// After a submission: the host view heap slots its shaders read (read
/// marks, `crate::shadow::take_reads`), for the next heap that serves its
/// texture queue ([`HostHeap::serve_textures`]).
pub(crate) fn note_reads(slots: Vec<u32>) {
    if slots.is_empty() {
        return;
    }
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    read.extend(slots);
    read.sort_unstable();
    read.dedup();
}

/// Read marks since the last queue line: slots read, of them waiting in
/// the queue (null when read), not traced to a title slot, made for
/// being read, then of the rest (not waiting): slots whose title record
/// is no view (read null), slots holding a texture's view, and slots made
/// as other views.
#[cfg(feature = "diagnostics")]
static READS: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];
/// Slots given back since the last queue line ([`HostHeap::give_back_unread`]).
#[cfg(feature = "diagnostics")]
static GIVEN_BACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Serving the texture queue since the last queue line, summed over title
/// threads (every heap-indexing draw serves it): nanoseconds by part
/// ([`Lap`]), then counts: calls, calls past the frame's first (which only
/// take the lock), slots left for their texture's maker, batches left to
/// become resident.
#[cfg(feature = "diagnostics")]
static SERVE_NS: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];
#[cfg(feature = "diagnostics")]
static SERVE_N: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
/// Parts of [`SERVE_NS`].
const LAP_WRITE: usize = 0;
const LAP_LOCK: usize = 1;
const LAP_PICK: usize = 2;
const LAP_GIVE_BACK: usize = 3;
const LAP_ROOM: usize = 4;
const LAP_LOOKUP: usize = 5;
const LAP_RESIDE: usize = 6;
const LAP_SLOTS: usize = 7;

/// Times parts of serving the queue into [`SERVE_NS`] (diagnostics; nothing
/// without).
struct Lap(#[cfg(feature = "diagnostics")] std::time::Instant);

impl Lap {
    fn start() -> Self {
        Lap(
            #[cfg(feature = "diagnostics")]
            std::time::Instant::now(),
        )
    }

    /// Adds the time since the last lap to `part`.
    fn to(&mut self, part: usize) {
        #[cfg(feature = "diagnostics")]
        {
            let now = std::time::Instant::now();
            SERVE_NS[part].fetch_add(now.duration_since(self.0).as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            self.0 = now;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = part;
    }
}

/// Adds `n` to count `i` of [`SERVE_N`] (diagnostics).
fn serve_count(i: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    SERVE_N[i].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (i, n);
}

/// Slots past the title's in a view heap, for tables a draw needs made
/// afresh (constant buffers copied per draw). A list holds the slots it
/// took until it is reset (its submissions have run) or released.
/// 2^16 ran out seconds into the world (every world run on an RX 9070 XT,
/// each a device removal shortly after; #59).
const DYNAMIC: u32 = 1 << 18;

/// The dynamic slots of a heap whose host would not take [`DYNAMIC`] more (a
/// capped heap, as seen on NVIDIA): the title's slots keep their room first.
const MIN_DYNAMIC: u32 = 1 << 16;

/// Slots past the dynamic ones where a host copy's view pair stays for as
/// long as the copy lives ([`HostHeap::pair`]), in a heap that has room for
/// the larger dynamic range. Without, pairs take dynamic slots.
const PAIR_SLOTS: u32 = 1 << 15;

/// Pool slots of a view heap the host caps, for the title slots past its
/// own that hold a view shaders may pick by index; sized above the most one
/// world run was seen to use. They are dynamic slots, which lists' tables
/// have while the pool does not.
const REMAP_SLOTS: u32 = 1 << 15;

/// Dynamic slots a capped view heap has beyond [`MIN_DYNAMIC`] and the pool's
/// room, taken from the title's own slots (which only the pool reads past
/// the cap, at about 2% in use at once). Lists hold their tables from being
/// recorded until their frame has run, seconds behind the GPU on a slow
/// host, and host copies' view pairs stay; without this room the two
/// together can fill the dynamic range in a long run.
const LIST_SLOTS: u32 = 1 << 15;

/// The dynamic slots of a view heap capped at `limit` slots, and the title
/// slots left of its own.
const fn capped_split(limit: u32) -> (u32, u32) {
    let dynamic = MIN_DYNAMIC + REMAP_SLOTS + LIST_SLOTS;
    (limit - dynamic - NULL_VIEWS, dynamic)
}

/// Slots at the end of a view heap that are neither the title's nor a
/// list's: the null raw buffer UAV and, last, the SRV that shaders read
/// instead of a slot without a buffer view (`victory_shader::emit`, "Buffer
/// views at computed heap indices").
const NULL_VIEWS: u32 = 2;

impl HostHeap {
    pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
        Self::with_limit(sampler, count, None)
    }

    /// A host heap for a title heap of `count` slots; view heaps capped at
    /// `limit` slots if given (tests), else at the host's limit.
    fn with_limit(sampler: bool, count: u32, limit: Option<u32>) -> Option<Self> {
        let host = host()?;
        let kind = if sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        let make = |count: u32| -> windows::core::Result<ID3D12DescriptorHeap> {
            // SAFETY: plain heap creation.
            unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            }
        };
        // The larger dynamic range (and the pair slots) only where the host
        // takes it on top of every title slot; else the smaller one, and the
        // cap after that. View heaps end with the null buffer views. Translated shaders
        // clamp their indices to the heap's last slot (the view-stride
        // table says which it is) or below `HEAP_SAMPLERS`: sampler slots up
        // to there exist and stay null.
        let samplers = victory_shader::emit::HEAP_SAMPLERS;
        let title_count = count;
        // A capped heap: the title's slots that fit, the smaller dynamic
        // range with the pool's room, the null views.
        let capped = |limit: u32| {
            make(limit).ok().map(|heap| {
                let (own, dynamic) = capped_split(limit);
                (heap, own, dynamic)
            })
        };
        let (heap, count, extra) = if sampler {
            match make(count.max(samplers)) {
                Ok(heap) => (heap, count, 0),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else if let Some(limit) = limit.filter(|&l| count + MIN_DYNAMIC + NULL_VIEWS > l) {
            capped(limit)?
        } else if let Ok(heap) = make(count + DYNAMIC + PAIR_SLOTS + NULL_VIEWS) {
            (heap, count, DYNAMIC)
        } else {
            match make(count + MIN_DYNAMIC + NULL_VIEWS) {
                Ok(heap) => (heap, count, MIN_DYNAMIC),
                Err(e) if count + MIN_DYNAMIC + NULL_VIEWS > PORTABLE_VIEWS => {
                    // shortcut: at most `REMAP_SLOTS` title slots past the
                    // host's hold a view at once; the rest read null.
                    tracing::warn!(error = %e, count, "host view heap capped at {PORTABLE_VIEWS}");
                    capped(PORTABLE_VIEWS)?
                }
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        };
        // SAFETY: a live heap.
        let (cpu, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                host.device.GetDescriptorHandleIncrementSize(kind),
            )
        };
        tracing::debug!(count, sampler, "host descriptor heap");
        // SAFETY: a live shader-visible heap.
        let (gpu, total) = unsafe {
            (heap.GetGPUDescriptorHandleForHeapStart().ptr, heap.GetDesc().NumDescriptors)
        };
        GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner()).push((
            gpu,
            u64::from(total) * u64::from(step),
            u64::from(step),
            sampler,
        ));
        // The view-stride table: shaders read it as a root view, which has no
        // bounds, at indices clamped to the last slot its header names, and
        // remap entries clamped to the last.
        let remaps = (title_count - count).max(1);
        let header = victory_shader::emit::VIEW_TABLE_HEADER;
        let strides = (!sampler)
            .then(|| host.upload_buffer(u64::from(header + total + remaps) * 4))
            .flatten()
            .map(|(buffer, data)| (buffer, data as usize));
        if let Some((_, data)) = &strides {
            // SAFETY: the header dwords and remap entries of the mapped table.
            unsafe {
                let table = *data as *mut u32;
                // An uncapped heap remaps nothing: indices from its end on
                // read the null SRV, as clamped.
                let first = if count < title_count { count } else { total };
                for (k, word) in [total - 1, total - 1, first, remaps].into_iter().enumerate() {
                    table.add(k).write_volatile(word);
                }
                for k in 0..remaps {
                    table.add((header + total + k) as usize).write_volatile(total - 1);
                }
            }
        }
        // The view-mark table (`victory_shader::emit`, "Write marks"): two
        // dwords per slot, every slot unmarked (all ones) until a view is
        // made there. Shaders clamp their indices to the last slot.
        let marks = (!sampler)
            .then(|| {
                let bytes = u64::from(total) * 8;
                let (buffer, data) = host.upload_buffer(bytes)?;
                crate::host::name(&buffer, || "view marks".into());
                // SAFETY: our mapped buffer of `bytes` bytes.
                unsafe { std::ptr::write_bytes(data, 0xFF, bytes as usize) };
                Some((buffer, data as usize))
            })
            .flatten();
        let mut h = HostHeap {
            heap,
            cpu,
            step,
            count,
            dynamic: extra,
            sampler,
            title_count,
            total,
            remapped: Mutex::new((vec![0; (title_count - count) as usize], 0)),
            retired: Mutex::new(Vec::new()),
            made: Mutex::new(Made {
                keys: vec![0; title_count as usize],
                postponed: vec![false; title_count as usize],
                queue: std::collections::BTreeMap::new(),
                writes: 0,
                served: 0,
                read_at: vec![0; title_count as usize],
                textures_made: Default::default(),
                residing: Vec::new(),
                residing_slots: Default::default(),
                making: Vec::new(),
                making_slots: Default::default(),
            }),
            ready: (0..title_count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
            tabled: (0..title_count).map(|_| std::sync::atomic::AtomicU32::new(0)).collect(),
            kept: Mutex::new(vec![None; total as usize]),
            let_go_seen: std::sync::atomic::AtomicU64::new(0),
            by_reads: std::sync::atomic::AtomicBool::new(crate::shader_cache::read_marks()),
            residing_first: std::sync::atomic::AtomicU64::new(u64::MAX),
            served: std::sync::atomic::AtomicU64::new(0),
            making: std::sync::atomic::AtomicBool::new(false),
            makers_seen: std::sync::atomic::AtomicU64::new(0),
            next: Mutex::new((0, vec![false; extra as usize], extra.saturating_sub(1), 0)),
            #[cfg(feature = "diagnostics")]
            peak: Mutex::new((0, [0; 7])),
            pairs: Mutex::new((count + extra, Vec::new())),
            pairs_end: if sampler { total } else { total - NULL_VIEWS },
            strides,
            marks,
            addresses: std::sync::OnceLock::new(),
            viewed: Default::default(),
            reserved_samplers: false,
        };
        if !sampler {
            crate::bindless::register(&h.viewed);
        }
        // A slot never written is undefined: shaders reading one (a slot
        // the title wrote in a way we do not know, or a table entry no
        // used-resource entry names) read a wild address. Every slot starts
        // null instead.
        let started = std::time::Instant::now();
        if let Err(e) = h.fill_null(kind, total) {
            tracing::warn!(error = %e, "host descriptor heap not made null");
        }
        tracing::debug!(ms = started.elapsed().as_millis(), "host descriptor heap made null");
        // What shaders read instead of a slot without a buffer view where
        // they take one at a computed index (`victory_shader::emit`, "Buffer
        // views at computed heap indices"): a null raw SRV, and UAV below it.
        if !sampler {
            h.raw_view_at(total - 1, None, 0, 0, false);
            h.raw_view_at(total - 2, None, 0, 0, true);
        } else {
            h.reserved_samplers = crate::pipeline::samplers::register(&h.heap, title_count, total);
        }
        Some(h)
    }

    /// Makes the first `total` slots null: one null slot in a CPU-side heap,
    /// doubled by copies to a block, the block copied over the heap.
    fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
        const BLOCK: u32 = 1 << 16;
        let Some(host) = host() else { return Ok(()) };
        // SAFETY: plain heap creation and copies inside live heaps.
        unsafe {
            let block: ID3D12DescriptorHeap =
                host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: BLOCK,
                    ..Default::default()
                })?;
            let start = block.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (i * self.step) as usize,
            };
            if self.sampler {
                null_sampler(start);
            } else {
                null_view(start);
            }
            let mut filled = 1;
            while filled < BLOCK {
                let n = filled.min(BLOCK - filled);
                host.device.CopyDescriptorsSimple(n, at(filled), start, kind);
                filled += n;
            }
            let mut done = 0;
            while done < total {
                let n = BLOCK.min(total - done);
                host.device.CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                done += n;
            }
        }
        Ok(())
    }

    /// A plain point sampler at slot `index`, for sampler slots without a
    /// view.
    fn null_sampler(&self, index: u32) {
        null_sampler(self.cpu(index));
    }
}

/// A plain point sampler at `at`.
fn null_sampler(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        ..Default::default()
    };
    // SAFETY: a slot of a sampler heap of ours.
    unsafe { host.device.CreateSampler(&desc, at) };
}

impl HostHeap {
    /// `n` consecutive free dynamic slots (view heaps only), taken until
    /// [`HostHeap::release`]: the first's index.
    pub(crate) fn dynamic(&self, n: u32) -> Option<u32> {
        self.take_or_warn(n, false)
    }

    /// [`HostHeap::take`], warning with the count of refusals since the
    /// start when there is no such run, at every power of two of it.
    fn take_or_warn(&self, n: u32, top: bool) -> Option<u32> {
        if let Some(first) = self.take(n, top) {
            return Some(first);
        }
        static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let times = REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if times.is_power_of_two() {
            let used = self.next.lock().unwrap_or_else(|e| e.into_inner()).3;
            tracing::warn!(
                n,
                times,
                used,
                of = self.dynamic,
                title_slots = self.count,
                "no free dynamic descriptor slots: a table is not made"
            );
        }
        None
    }

    /// `n` consecutive free dynamic slots, taken: searched from the range's
    /// top end down (`top`: slots held long, pairs and pool slots, apart
    /// from the lists' short-lived ones) or up, each from where its last
    /// search ended.
    fn take(&self, n: u32, top: bool) -> Option<u32> {
        if self.sampler || n == 0 || n > self.dynamic {
            return None;
        }
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let (next, taken, down, used) = &mut *guard;
        {
            let quiet = crate::host::quiet_points();
            let mut retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
            retired.retain(|&(at, slot)| {
                let back = at < quiet;
                let at = (slot - self.count) as usize;
                if back {
                    *used -= taken[at] as u32;
                    taken[at] = false;
                }
                !back
            });
        }
        let n = n as usize;
        let end = self.dynamic as usize;
        let mut run = 0;
        let mut found = None;
        if top {
            // Down from where the last such search ended, then from the top
            // down to there (by n - 1 more, for runs crossing it): one pass
            // over the range per lap, not per slot (pool slots are taken
            // thousands of times a frame).
            let cursor = (*down as usize).min(end - 1);
            let starts = (0..=cursor).rev().chain((cursor.saturating_sub(n - 1)..end).rev());
            let mut last = usize::MAX;
            for at in starts {
                if at.wrapping_add(1) != last {
                    run = 0;
                }
                last = at;
                run = if taken[at] { 0 } else { run + 1 };
                if run == n {
                    found = Some(at);
                    break;
                }
            }
        } else {
            // Search from `next` on, then from the start (extending past
            // cursor by n - 1 so contiguous runs crossing the cursor are
            // not missed).
            let cursor = *next as usize;
            let second_end = cursor.saturating_add(n.saturating_sub(1)).min(end);
            let starts = (cursor..end).chain(0..second_end);
            let mut last = usize::MAX;
            for at in starts {
                // A run cannot wrap past the end.
                if at != last.wrapping_add(1) {
                    run = 0;
                }
                last = at;
                run = if taken[at] { 0 } else { run + 1 };
                if run == n {
                    found = Some(at + 1 - n);
                    break;
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        self.note_usage(taken, found.is_none().then_some(n));
        let first = found?;
        taken[first..first + n].fill(true);
        *used += n as u32;
        #[cfg(feature = "diagnostics")]
        self.note_peak(*used);
        if top {
            *down = first.checked_sub(1).unwrap_or(end - 1) as u32;
        } else {
            *next = ((first + n) % end) as u32;
        }
        Some(self.count + first as u32)
    }

    /// [`MEMORY_VIEWS`] consecutive slots (view heaps only) kept until
    /// [`HostHeap::free_memory_views`]: past the dynamic slots where the
    /// heap has room (a host copy's views, `crate::memory`, for as long as
    /// it lives), else dynamic ones.
    pub(crate) fn memory_views(&self) -> Option<u32> {
        if self.sampler {
            return None;
        }
        {
            let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = pairs.1.pop() {
                return Some(index);
            }
            if pairs.0 + MEMORY_VIEWS <= self.pairs_end {
                pairs.0 += MEMORY_VIEWS;
                return Some(pairs.0 - MEMORY_VIEWS);
            }
        }
        let index = self.take_or_warn(MEMORY_VIEWS, true)?;
        if self.count > 0 {
            held::add(held::Use::Pairs, MEMORY_VIEWS as i64);
        }
        Some(index)
    }

    /// Gives back the slots [`HostHeap::memory_views`] returned.
    pub(crate) fn free_memory_views(&self, index: u32) {
        if index >= self.count + self.dynamic {
            self.pairs.lock().unwrap_or_else(|e| e.into_inner()).1.push(index);
        } else {
            if self.count > 0 {
                held::add(held::Use::Pairs, -(MEMORY_VIEWS as i64));
            }
            self.release(index, MEMORY_VIEWS);
        }
    }

    /// The title slots this heap has host slots for; fewer than the title's
    /// when the host caps its size.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Gives back `n` dynamic slots from `first` (an index [`dynamic`]
    /// returned).
    ///
    /// [`dynamic`]: HostHeap::dynamic
    pub(crate) fn release(&self, first: u32, n: u32) {
        let Some(at) = first.checked_sub(self.count) else {
            return;
        };
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let end = (at + n).min(self.dynamic) as usize;
        if let Some(slots) = guard.1.get_mut(at as usize..end) {
            let back = slots.iter().filter(|&&t| t).count();
            slots.fill(false);
            guard.3 -= back as u32;
        }
    }

    /// Makes slot `index` (a dynamic one) from `view`; a null view if the
    /// host cannot (false).
    pub(crate) fn make_at(&self, index: u32, view: &View) -> bool {
        let (kept, mark) = make_marked(view, self.cpu(index));
        let made = kept.is_some();
        if !made {
            null_for(view, self.cpu(index));
        }
        self.keep(index, kept.flatten());
        self.set_stride(index, Some(view));
        self.set_mark(index, mark);
        made
    }

    /// Makes slot `index` (a dynamic one) a raw view, shader resource or
    /// unordered access (`uav`), of `bytes` of `buffer` from byte `first`
    /// (both multiples of 4), which it holds; a null one for no buffer, or
    /// for unordered access to a buffer shaders cannot write.
    pub(crate) fn raw_view_at(&self, index: u32, buffer: Option<&ID3D12Resource>, first: u64, bytes: u64, uav: bool) {
        let Some(host) = host() else { return };
        let writable = |b: &ID3D12Resource| {
            // SAFETY: a live buffer.
            unsafe { b.GetDesc() }.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0
        };
        let buffer = buffer.filter(|&b| !uav || writable(b));
        // shortcut: a buffer view holds at most 2^27 elements (512 MiB raw).
        let (first, elements) = match buffer {
            Some(_) => (first / 4, (bytes / 4).clamp(1, 1 << 27) as u32),
            // A null view still names its size.
            None => (0, 1),
        };
        // SAFETY: a slot of our heap; the buffer is live (or none: a null view).
        unsafe {
            if uav {
                let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: first,
                            NumElements: elements,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                            ..Default::default()
                        },
                    },
                };
                host.device
                    .CreateUnorderedAccessView(buffer, None, Some(&desc), self.cpu(index));
            } else {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: first,
                            NumElements: elements,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                host.device
                    .CreateShaderResourceView(buffer, Some(&desc), self.cpu(index));
            }
        }
        self.keep(index, buffer.map(|b| (b.clone(), None)));
        self.write_stride(index, 4);
        self.set_mark(index, None);
    }

    /// Makes slot `index` read nothing: a null view, or a plain sampler.
    pub(crate) fn make_null(&self, index: u32) {
        if self.sampler {
            self.null_sampler(index);
        } else {
            null_view(self.cpu(index));
        }
        self.keep(index, None);
        self.set_stride(index, None);
        self.set_mark(index, None);
        if index < self.count {
            self.viewed.set(index, None, false);
        }
    }

    /// Enters the byte stride of `view` (0 for none or not a buffer view)
    /// for slot `index` in the view-stride table.
    fn set_stride(&self, index: u32, view: Option<&View>) {
        self.write_stride(index, view.map_or(0, view_stride));
    }

    fn write_stride(&self, index: u32, stride: u32) {
        let Some((_, data)) = &self.strides else { return };
        if index >= self.total {
            return;
        }
        // SAFETY: a dword of the mapped table, which has the header and one
        // per slot of the heap.
        unsafe {
            (*data as *mut u32)
                .add((victory_shader::emit::VIEW_TABLE_HEADER + index) as usize)
                .write_volatile(stride)
        };
    }

    /// The view-stride table, for root SRV `VIEW_STRIDES`.
    pub(crate) fn strides(&self) -> Option<&ID3D12Resource> {
        self.strides.as_ref().map(|(buffer, _)| buffer)
    }

    /// Enters slot `index`'s view-mark entry: the mark bit and phase of the
    /// unordered buffer view there ([`crate::shadow::Shadow::mark_entry`]),
    /// none for anything else.
    pub(crate) fn set_mark(&self, index: u32, entry: Option<(u32, u32)>) {
        let Some((_, data)) = &self.marks else { return };
        if index >= self.total {
            return;
        }
        let entry = entry.unwrap_or((victory_shader::emit::VIEW_MARK_NONE, 0));
        // SAFETY: two dwords of the mapped table, which has two per slot of
        // the heap.
        unsafe {
            let at = (*data as *mut u32).add(2 * index as usize);
            at.write_volatile(entry.0);
            at.add(1).write_volatile(entry.1);
        }
    }

    /// The view-mark table, for the root SRV of shaders marking their writes.
    pub(crate) fn marks(&self) -> Option<&ID3D12Resource> {
        self.marks.as_ref().map(|(buffer, _)| buffer)
    }

    /// Slot `index` now views `resource` (or nothing of the host's).
    fn keep(&self, index: u32, resource: Kept) {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = kept.get_mut(index as usize) {
            let old = std::mem::replace(slot, resource);
            // Textures a slot holds are never evicted (`crate::resource`).
            let raw = |k: &Kept| k.as_ref().map(|k| windows::core::Interface::as_raw(&k.0) as usize);
            crate::resource::heap_holds(raw(&old), raw(slot));
            #[cfg(feature = "diagnostics")]
            if let Some((old, _)) = &old
                && !self.sampler
                && slot.as_ref().map(|s| windows::core::Interface::as_raw(&s.0)) != Some(windows::core::Interface::as_raw(old))
                // SAFETY: a live resource.
                && unsafe { old.GetDesc() }.Dimension != D3D12_RESOURCE_DIMENSION_BUFFER
            {
                use windows::core::Interface;
                let left = crate::resource::life::holders(old);
                crate::resource::life::note(old.as_raw() as usize, crate::resource::life::SLOT, u64::from(index), left);
            }
            // Title threads rewrite slots while the GPU runs a submission;
            // one of its shaders may hold the old descriptor (or read the
            // slot at an index from wrong data): what it views is freed
            // only once that work has run.
            if let Some((old, _)) = old {
                crate::host::retire(old);
            }
        }
    }

    /// The host address of the slots' view addresses (see the field), made
    /// on first use from the slots made so far.
    pub(crate) fn view_addresses(&self) -> Option<u64> {
        let made = self.addresses.get_or_init(|| {
            // Every slot a (remapped) index names, the null views too.
            let (buffer, data) = host()?.upload_buffer(u64::from(self.total) * 8)?;
            crate::host::name(&buffer, || "view addresses".into());
            let data = data as usize;
            let made = self.made.lock().unwrap_or_else(|e| e.into_inner());
            for (i, &key) in made.keys.iter().enumerate() {
                let Some(slot) = self.slot_of(i as u32, false) else { continue };
                let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten();
                write_address(data, slot as usize, view.as_ref());
            }
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            Some((buffer, data, gpu))
        });
        made.as_ref().map(|m| m.2)
    }

    /// Slot `index` now holds `view` (or no view): its view address.
    fn note_address(&self, index: u32, view: Option<&View>) {
        if let Some(Some((_, data, _))) = self.addresses.get() {
            write_address(*data, index as usize, view);
        }
    }

    /// Makes the [`MEMORY_VIEWS`] slots from `index` the raw views (an SRV,
    /// then a UAV) of `bytes` of `buffer` from byte `first` (both multiples
    /// of 4), which they hold; null views for no buffer. Where writes are
    /// dropped is the page table's to say. A buffer view holds at most
    /// [`RAW_VIEW_LIMIT`] bytes: a longer range is cut there (callers view
    /// a longer buffer in pieces).
    pub(crate) fn memory_views_at(&self, index: u32, buffer: Option<&ID3D12Resource>, first: u64, bytes: u64) {
        let Some(host) = host() else { return };
        let elements = (bytes.min(RAW_VIEW_LIMIT) / 4) as u32;
        let first = first / 4;
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first,
                    NumElements: elements,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: first,
                    NumElements: elements,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        // SAFETY: slots of our heap; the buffer is live (or none: null views).
        unsafe {
            host.device
                .CreateShaderResourceView(buffer, Some(&srv), self.cpu(index));
            host.device
                .CreateUnorderedAccessView(buffer, None, Some(&uav), self.cpu(index + 1));
        }
        for slot in index..index + MEMORY_VIEWS {
            self.keep(slot, buffer.map(|b| (b.clone(), None)));
            self.write_stride(slot, 4);
            // Writes through these are title memory's, marked in its page
            // table.
            self.set_mark(slot, None);
        }
    }

    /// The shader-visible handle of slot `index`.
    /// A sampler heap's table of the reserved immediate samplers, if it
    /// holds them (`crate::pipeline::samplers`).
    pub(crate) fn sampler_table(&self) -> Option<D3D12_GPU_DESCRIPTOR_HANDLE> {
        (self.sampler && self.reserved_samplers).then(|| self.gpu(crate::pipeline::samplers::FIRST))
    }

    pub(crate) fn gpu(&self, index: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: a live shader-visible heap.
        let start = unsafe { self.heap.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: start.ptr + u64::from(index) * u64::from(self.step),
        }
    }

    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.cpu + index as usize * self.step as usize,
        }
    }

    /// Makes host slot `index` from the record the title has at `handle`
    /// if it changed since (past a capped heap's own slots: in a pool slot,
    /// none for a table's slot, [`HostHeap::tabled`]), and returns the view
    /// recorded there. Buffer
    /// views are made only for draws (`for_draw`), which also copy their
    /// data: a host copy of a buffer is made on first use.
    pub(crate) fn mirror(&self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
        self.make_slot(index, handle, for_draw, for_draw)
    }

    /// [`HostHeap::mirror`]; `tabled`: a draw reads the slot through a
    /// table (not the queue making it).
    fn make_slot(&self, index: u32, handle: u64, for_draw: bool, tabled: bool) -> Option<View> {
        #[cfg(feature = "diagnostics")]
        if self.count < self.title_count {
            census::note(index, self.count, handle);
        }
        if index >= self.title_count {
            return None;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        // Generations start at 1, so a made slot's key is never 0.
        let key = u64::from(generation) << 32 | u64::from(i);
        let frame = crate::frame::current();
        if tabled {
            self.tabled[index as usize].store((frame as u32).wrapping_add(1).max(1), Relaxed);
        }
        // Made from this record in full already, or nothing there with
        // nothing left to undo: no lock ([`HostHeap::ready`]).
        let ready = self.ready[index as usize].load(Acquire);
        if ready == EMPTY && tag != VIEW_TAG {
            #[cfg(feature = "diagnostics")]
            crate::copystat::part(crate::copystat::PART_READY, 1);
            return None;
        }
        if tag == VIEW_TAG
            && ready == key
            && let Some(view) = view_at(i, generation)
        {
            #[cfg(feature = "diagnostics")]
            crate::copystat::part(crate::copystat::PART_READY, 1);
            return Some(view);
        }
        #[cfg(feature = "diagnostics")]
        let asked = std::time::Instant::now();
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "diagnostics")]
        crate::copystat::part(crate::copystat::PART_MADE_WAIT, asked.elapsed().as_nanos() as u64);
        let view = (tag == VIEW_TAG).then(|| view_at(i, generation)).flatten();
        let Some(view) = view else {
            // Not a view of ours (never written, or of a resource the
            // title released): nothing to read.
            #[cfg(feature = "diagnostics")]
            crate::copystat::part(crate::copystat::PART_SLOW_NONE, 1);
            if made.keys[index as usize] != 0 {
                made.keys[index as usize] = 0;
                self.ready[index as usize].store(0, Relaxed);
                if made.postponed[index as usize] {
                    made.queue.remove(&index);
                }
                made.postponed[index as usize] = false;
                if let Some(slot) = self.slot_of(index, false) {
                    self.make_null(slot);
                    self.note_address(slot, None);
                }
            }
            self.unmap(index);
            if tag != VIEW_TAG {
                self.ready[index as usize].store(EMPTY, Release);
            }
            return None;
        };
        // Made from this record already; one left for draws (postponed)
        // is made now if a draw needs it.
        let done = made.keys[index as usize] == key && !(for_draw && made.postponed[index as usize]);
        if !done && index >= self.count && lately(self.tabled[index as usize].load(Relaxed), frame) {
            // A table's slot past the host's ([`HostHeap::tabled`]): no pool
            // slot; its record is noted (not made), so a sync finding it
            // unchanged leaves it.
            #[cfg(feature = "diagnostics")]
            crate::copystat::part(crate::copystat::PART_SLOW_PAST, 1);
            self.ready[index as usize].store(0, Relaxed);
            made.keys[index as usize] = key;
            if std::mem::take(&mut made.postponed[index as usize]) {
                made.queue.remove(&index);
            }
            self.unmap(index);
            // Read again with this record, it is made already (`done`).
            self.ready[index as usize].store(key, Release);
            return Some(view);
        }
        #[cfg(feature = "diagnostics")]
        let held = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::part(if done { crate::copystat::PART_SLOW_DONE } else { crate::copystat::PART_SLOW_MADE }, 1);
        if !done {
            self.ready[index as usize].store(0, Relaxed);
            // The slot's view and its bindless entry ask for one copy.
            let _found = Found::new();
            let Some(slot) = self.slot_of(index, true) else {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::warn!(index, of = REMAP_SLOTS, "no free pool slot: a title slot past the host heap reads null");
                });
                return Some(view);
            };
            #[cfg(test)]
            tests::MADE.with(|n| n.set(n.get() + 1));
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::SyncMade, 1);
            #[cfg(feature = "diagnostics")]
            let making = (std::time::Instant::now(), view.kind(!for_draw && is_placed_texture(&view)));
            self.set_stride(slot, Some(&view));
            self.note_address(slot, Some(&view));
            // Shaders index the heap itself (`crate::bindless`): buffer views
            // are made when written.
            // shortcut: views of textures the title placed itself are made when a draw
            // reads them through a table, or by the queue for shaders that
            // pick them by index ([`HostHeap::serve_textures`]), while video
            // memory has room: a host texture (and a staging copy) for each
            // of the ~20,000 the title has views of, made when written, ran
            // the host out of memory (run b2). The slot reads null until
            // then. Its record is kept: a sync finding it unchanged leaves
            // the slot alone (making it again at each sync of its page is
            // what made syncing cost tens of ms per world frame).
            let later = !for_draw && is_placed_texture(&view);
            made.keys[index as usize] = key;
            if later {
                let lately = lately(self.tabled[index as usize].load(Relaxed), frame);
                made.writes += 1;
                let waiting = Waiting {
                    due: if lately { frame + TABLED_GRACE } else { frame },
                    write: made.writes,
                    handle,
                    // A slot shaders read keeps that standing when rewritten.
                    read: made.queue.get(&index).is_some_and(|w| w.read),
                };
                made.queue.insert(index, waiting);
            }
            let left = if !later && made.postponed[index as usize] {
                made.queue.remove(&index)
            } else {
                None
            };
            made.postponed[index as usize] = later;
            #[cfg(feature = "diagnostics")]
            let (placed, mut at) = (making.1 == 4, std::time::Instant::now());
            #[cfg(feature = "diagnostics")]
            let mut lap = |part: usize| {
                if placed {
                    crate::copystat::part(part, at.elapsed().as_nanos() as u64);
                    at = std::time::Instant::now();
                }
            };
            let (kept, mark) = if later {
                (None, None)
            } else {
                make_marked(&view, self.cpu(slot))
            };
            self.set_mark(slot, mark);
            if kept.is_none() && !self.sampler {
                null_for(&view, self.cpu(slot));
            }
            // The queue's slot the host could not make (its texture: out of
            // memory, say): waits again, tried [`RETRY_FRAMES`] later, its
            // place among writes kept. A table read finding it fails as
            // before (once, then left null until rewritten).
            if kept.is_some() && holds_texture(&view) {
                made.textures_made.insert(index, handle);
            } else {
                made.textures_made.remove(&index);
            }
            let retry = kept.is_none() && for_draw && !tabled && is_placed_texture(&view);
            if let Some(waiting) = left.filter(|_| retry) {
                made.postponed[index as usize] = true;
                made.queue.insert(index, Waiting { due: frame + RETRY_FRAMES, ..waiting });
            }
            #[cfg(feature = "diagnostics")]
            lap(crate::copystat::PART_MAKE);
            if !self.sampler {
                self.viewed.set(index, Some(&view), kept.is_some());
            }
            #[cfg(feature = "diagnostics")]
            lap(crate::copystat::PART_VIEWED);
            self.keep(slot, kept.flatten());
            #[cfg(feature = "diagnostics")]
            lap(crate::copystat::PART_KEEP);
            #[cfg(feature = "diagnostics")]
            crate::copystat::made(making.1, making.0.elapsed().as_micros() as u64);
        }
        if made.keys[index as usize] == key && !made.postponed[index as usize] {
            self.ready[index as usize].store(key, Release);
        }
        #[cfg(feature = "diagnostics")]
        if !done {
            crate::copystat::part(crate::copystat::PART_MADE_HELD, held.elapsed().as_nanos() as u64);
        }
        Some(view)
    }

    /// Makes again, from their records at `handle(index)`, the title slots
    /// whose view was made over an in-place copy the runtime has let go
    /// since the last call (`crate::shadow::let_go`, before it remaps that
    /// memory): their buffer shows the section's old pages, so a shader
    /// writing through the slot would write memory now mapped elsewhere.
    /// Made again, the view takes the copy of what the address shows now;
    /// a slot whose record is no longer a view (or no longer readable) goes
    /// null. Returns how many were made again or null. A scan of the slots
    /// viewing title memory, only after a remap let a copy go.
    ///
    /// shortcut: a slot made while its copy is let go on another thread
    /// may be listed (`crate::bindless`) with the copy found after, which
    /// is not let go: `seen` looks the copy up again. It takes one title
    /// thread writing a view of a section view another one unmaps.
    pub(crate) fn remake_let_go(&self, handle: impl Fn(u32) -> u64) -> usize {
        use std::sync::atomic::Ordering::AcqRel;
        let now = crate::shadow::let_go_count();
        if self.let_go_seen.swap(now, AcqRel) == now {
            return 0;
        }
        let mut made = 0;
        for index in self.viewed.let_go_slots() {
            if index >= self.title_count {
                continue;
            }
            let at = handle(index);
            // A heap page the title unmapped holds no record: the slot goes
            // null, as one whose record is no longer a view ([`make_slot`]
            // makes it null when its key names a record).
            let mut record = [0u32; 3];
            // SAFETY: room for the 12 bytes asked for.
            let readable = crate::host::read_into(at as *const u8, unsafe { std::slice::from_raw_parts_mut(record.as_mut_ptr().cast(), 12) });
            let live = readable && record[0] == VIEW_TAG && view_at(record[1], record[2]).is_some();
            if live {
                // The same record: made again only with its key forgotten.
                self.made.lock().unwrap_or_else(|e| e.into_inner()).keys[index as usize] = 0;
                self.ready[index as usize].store(0, Relaxed);
                self.make_slot(index, at, false, false);
            } else {
                // The host resource goes with the view (`keep`), before a
                // pool slot is given back.
                if let Some(slot) = self.slot_of(index, false) {
                    self.keep(slot, None);
                }
                if readable {
                    self.make_slot(index, at, false, false);
                } else if let Some(slot) = self.slot_of(index, false) {
                    self.made.lock().unwrap_or_else(|e| e.into_inner()).keys[index as usize] = 0;
                    self.ready[index as usize].store(0, Relaxed);
                    self.make_null(slot);
                    self.note_address(slot, None);
                    self.unmap(index);
                }
                // No longer viewing the copy let go.
                self.viewed.set(index, None, false);
            }
            made += 1;
        }
        made
    }

    /// [`HostHeap::mirror`] of title slots `[first, last)` (their records at
    /// `handle(index)`), whose memory the title wrote: made again where the
    /// record changed. The slots still holding the record they were made
    /// from (most of a written page) are found under one lock of each
    /// table, not two locks and a copy of the view per slot.
    pub(crate) fn sync(&self, first: u32, last: u32, handle: impl Fn(u32) -> u64) {
        let last = last.min(self.title_count);
        if first >= last {
            return;
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::SyncSlots, u64::from(last - first));
        let mut changed = Vec::new();
        // No view and none made: changed only past `count` with a pool slot
        // still taken (asked below, not under the views' lock).
        let mut unmade = Vec::new();
        #[cfg(feature = "diagnostics")]
        let mut census = Vec::new();
        #[cfg(feature = "diagnostics")]
        let scanning = crate::watch::Timed::new(crate::copystat::C::SyncScanUs);
        {
            let made = self.made.lock().unwrap_or_else(|e| e.into_inner());
            let views = super::VIEWS.lock().unwrap_or_else(|e| e.into_inner());
            for index in first..last {
                // SAFETY: the handle is a descriptor slot in title memory.
                let [tag, i, generation] = unsafe { (handle(index) as *const [u32; 3]).read_unaligned() };
                let live = tag == VIEW_TAG && views.list.get(i as usize).is_some_and(|&(_, g)| g == generation);
                #[cfg(feature = "diagnostics")]
                if self.count < self.title_count {
                    census.push((index, live));
                }
                let key = made.keys[index as usize];
                if live {
                    if key != u64::from(generation) << 32 | u64::from(i) {
                        changed.push(index);
                    }
                } else if key != 0 {
                    changed.push(index);
                } else if index >= self.count {
                    unmade.push(index);
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        census::note_live(&census, self.count);
        if !unmade.is_empty() {
            let remapped = self.remapped.lock().unwrap_or_else(|e| e.into_inner());
            changed.extend(unmade.into_iter().filter(|&index| remapped.0[(index - self.count) as usize] != 0));
        }
        #[cfg(feature = "diagnostics")]
        drop(scanning);
        #[cfg(feature = "diagnostics")]
        let _making = crate::watch::Timed::new(crate::copystat::C::SyncMakeUs);
        for index in changed {
            self.mirror(index, handle(index), false);
        }
    }

    /// Makes postponed slots ([`HostHeap::mirror`]) for shaders that pick
    /// textures by index, once a frame (`frame`) at most: up to
    /// [`SERVED_PER_FRAME`] of those due, the newest write first (served in
    /// slot order, a backlog of tens of thousands kept the textures of the
    /// shot on screen waiting: VIctory-Belobug-AMD's finding), while video
    /// memory has room ([`crate::vram::room`]). A made slot's texture is
    /// then uploaded with the others its heap views (`crate::bindless`).
    /// Returns how many were made.
    pub(crate) fn serve_textures(&self, frame: u64) -> usize {
        serve_count(0, 1);
        let mut lap = Lap::start();
        let written = self.write_resident();
        lap.to(LAP_WRITE);
        let made = self.write_made(&mut lap);
        written + made + self.pick_textures(frame, lap)
    }

    /// Writes the slots of batches whose textures are now resident
    /// ([`Made::residing`]), those still waiting with the handle picked
    /// (one the title wrote again or a draw made since is left as it is).
    /// Returns how many were made.
    fn write_resident(&self) -> usize {
        // Their textures are let go of after the slots are written, outside the lock.
        let mut held = Vec::new();
        let first = self.residing_first.load(std::sync::atomic::Ordering::Acquire);
        if first == u64::MAX || !crate::resource::resident_by(first) {
            return 0;
        }
        let done: Vec<(u32, u64, bool)> = {
            let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
            if made.residing.is_empty() {
                return 0;
            }
            let (done, left): (Vec<_>, Vec<_>) =
                std::mem::take(&mut made.residing).into_iter().partition(|(v, _, _)| crate::resource::resident_by(*v));
            made.residing = left;
            let first = made.residing.iter().map(|r| r.0).min().unwrap_or(u64::MAX);
            self.residing_first.store(first, std::sync::atomic::Ordering::Release);
            let done: Vec<(u32, u64, bool)> = done
                .into_iter()
                .flat_map(|(_, b, t)| {
                    held.push(t);
                    b
                })
                .collect();
            for &(index, _, _) in &done {
                made.residing_slots.remove(&index);
            }
            done.into_iter().filter(|&(index, handle, _)| made.queue.get(&index).is_some_and(|w| w.handle == handle)).collect()
        };
        for &(index, handle, read) in &done {
            #[cfg(not(feature = "diagnostics"))]
            let _ = read;
            #[cfg(feature = "diagnostics")]
            if read {
                if let Some(View::Placed(_, resource, _)) = super::view(handle) {
                    read_kinds::note(&resource);
                }
                READS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            // Made as for a draw: the slot leaves the queue there.
            self.make_slot(index, handle, true, false);
        }
        drop(held);
        done.len()
    }

    /// Slots left for their textures' makers ([`Made::making`]) whose
    /// textures are made now: asked to be made resident, then written as the
    /// picked ones are ([`HostHeap::make_picked`]). Returns how many were
    /// written now.
    fn write_made(&self, lap: &mut Lap) -> usize {
        use std::sync::atomic::Ordering;
        if !self.making.load(Ordering::Acquire) {
            return 0;
        }
        let count = crate::resource::made_by_makers();
        if self.makers_seen.swap(count, Ordering::AcqRel) == count {
            return 0;
        }
        let made: Vec<((u32, u64, bool), Option<HostCopy>)> = {
            let mut m = self.made.lock().unwrap_or_else(|e| e.into_inner());
            let (done, left): (Vec<_>, Vec<_>) = std::mem::take(&mut m.making).into_iter().partition(|(_, t)| t.is_made());
            m.making = left;
            self.making.store(!m.making.is_empty(), Ordering::Release);
            for ((index, _, _), _) in &done {
                m.making_slots.remove(index);
            }
            // Those still waiting with the handle picked: a slot the title
            // wrote again or a draw made since is the queue's again.
            done.into_iter()
                .filter(|((index, handle, _), _)| m.queue.get(index).is_some_and(|w| w.handle == *handle))
                .map(|(p, t)| (p, Some(t)))
                .collect()
        };
        lap.to(LAP_LOOKUP);
        self.make_picked(made, lap)
    }

    /// The picking half of [`HostHeap::serve_textures`]: slots due, their
    /// textures asked to be made resident, their slots written then, or
    /// later once resident ([`HostHeap::write_resident`]).
    fn pick_textures(&self, frame: u64, mut lap: Lap) -> usize {
        if self.served.load(std::sync::atomic::Ordering::Acquire) == frame + 1 {
            serve_count(1, 1);
            return 0;
        }
        let picked: Vec<(u32, u64, bool)> = {
            let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
            lap.to(LAP_LOCK);
            if made.served == frame + 1 {
                serve_count(1, 1);
                return 0;
            }
            made.served = frame + 1;
            self.served.store(frame + 1, std::sync::atomic::Ordering::Release);
            self.take_reads(&mut made, frame);
            if made.queue.is_empty() {
                return 0;
            }
            // Slots shaders were seen reading first (read marks), then the
            // newest write. With read marks, only slots shaders read: what
            // no shader picked is not made ahead (it is, one frame after a
            // shader first reads it).
            let marks = self.by_reads.load(std::sync::atomic::Ordering::Relaxed);
            let mut due: Vec<((bool, u64), u32, u64)> = made
                .queue
                .iter()
                .filter(|(index, w)| {
                    w.due <= frame
                        && (w.read || !marks)
                        && !made.residing_slots.contains(index)
                        && !made.making_slots.contains(index)
                })
                // Read slots of kinds the switch leaves out wait, before the
                // frame's share is cut (diagnostics).
                .filter(|(_, w)| read_kinds::allowed_slot(w))
                .map(|(&index, w)| ((w.read, w.write), index, w.handle))
                .collect();
            if due.len() > LOOKED_PER_FRAME {
                due.select_nth_unstable_by(LOOKED_PER_FRAME - 1, |a, b| b.0.cmp(&a.0));
                due.truncate(LOOKED_PER_FRAME);
            }
            due.sort_unstable_by_key(|d| std::cmp::Reverse(d.0));
            due.into_iter().map(|((read, _), index, handle)| (index, handle, read)).collect()
        };
        lap.to(LAP_PICK);
        if self.by_reads.load(std::sync::atomic::Ordering::Relaxed) && !crate::vram::room() {
            lap.to(LAP_ROOM);
            self.give_back_unread(frame);
            lap.to(LAP_GIVE_BACK);
        }
        lap.to(LAP_ROOM);
        // The slots whose textures are made (or that have none), up to the
        // frame's share; textures not made yet are made by the texture
        // makers meanwhile, past the share too (threads of their own), and
        // their slots picked once made. Only made ones are raised: raising
        // makes a texture on this thread.
        let picked: Vec<((u32, u64, bool), Option<HostCopy>)> = {
            let room = |read: bool| if read { crate::vram::room_for_read() } else { crate::vram::room() };
            let (read_room, other_room) = (room(true), room(false));
            let mut kept = Vec::new();
            let mut left = Vec::new();
            for p in picked.into_iter().take_while(|&(_, _, read)| if read { read_room } else { other_room }) {
                // A placed texture's view, or a shader view (a slot given
                // back, [`HostHeap::give_back_unread`]).
                let found = super::view(p.1).and_then(|view| {
                    let View::Shader(texture, _) = placed_texture(&view).unwrap_or(view) else { return None };
                    crate::resource::host_copy_as_is(texture as crate::object::This)
                });
                match found {
                    Some(t) if !crate::resource::made_or_later(&t) => left.push((p, t)),
                    found if kept.len() < SERVED_PER_FRAME => kept.push((p, found)),
                    _ => {}
                }
            }
            serve_count(2, left.len() as u64);
            if !left.is_empty() {
                let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
                made.making_slots.extend(left.iter().map(|((index, _, _), _)| *index));
                made.making.extend(left);
                // Looked at on the next call, whatever the makers' count:
                // they may have made these before they were listed.
                self.makers_seen.store(u64::MAX, std::sync::atomic::Ordering::Release);
                self.making.store(true, std::sync::atomic::Ordering::Release);
            }
            kept
        };
        lap.to(LAP_LOOKUP);
        let served = self.make_picked(picked, &mut lap);
        // For the measurement of this queue (how many wait, how many a
        // frame makes, whether memory stops it): every 64th frame, or
        // after [`QUEUE_LINE_MS`] without a line (world frames can take
        // seconds: every 64th alone left whole world runs without one).
        #[cfg(feature = "diagnostics")]
        if queue_line_due(frame) {
            let handles: Vec<(u64, bool)> =
                self.made.lock().unwrap_or_else(|e| e.into_inner()).queue.values().map(|w| (w.handle, w.read)).collect();
            let waiting = handles.len();
            let given_back = GIVEN_BACK.swap(0, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(frame, waiting, served, given_back, room = crate::vram::room(), "texture queue");
            let r: Vec<u64> = READS.iter().map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed)).collect();
            tracing::info!(
                "read marks since the last queue line: {} slots read, {} of them waiting (null), {} not traced, {} made for being read; not waiting: {} no record (null), {} texture views, {} other views",
                r[0], r[1], r[2], r[3], r[4], r[5], r[6]
            );
            read_kinds::log();
            let ns: Vec<f64> =
                SERVE_NS.iter().map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / 1e6).collect();
            let n: Vec<u64> = SERVE_N.iter().map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed)).collect();
            tracing::info!(
                "serving since the last queue line (all title threads): {} calls, {} of them after the frame's first; ms: resident writes {:.1}, lock {:.1}, picking {:.1}, give-back {:.1}, memory line {:.1}, texture lookups {:.1}, residency {:.1}, slots {:.1}; {} slots left for their texture's maker, {} batches left to become resident",
                n[0], n[1], ns[LAP_WRITE], ns[LAP_LOCK], ns[LAP_PICK], ns[LAP_GIVE_BACK], ns[LAP_ROOM], ns[LAP_LOOKUP], ns[LAP_RESIDE], ns[LAP_SLOTS], n[2], n[3]
            );
            self.log_held(frame);
            if crate::levels::sampled() {
                // What making the waiting slots would add (all of them, then
                // those shaders read): distinct title textures without a
                // host texture, and their host bytes.
                for read_only in [false, true] {
                    let mut seen = std::collections::BTreeSet::new();
                    let (mut slots, mut new, mut bytes, mut unknown) = (0u64, 0u64, 0u64, 0u64);
                    for &(h, _) in handles.iter().filter(|h| h.1 || !read_only) {
                        slots += 1;
                        let Some(View::Placed(false, resource, desc)) = super::view(h) else { continue };
                        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                        if !seen.insert((address, resource)) {
                            continue;
                        }
                        match crate::resource::placed_cost(address, &resource) {
                            Some(0) => {}
                            Some(n) => (new, bytes) = (new + 1, bytes + n),
                            None => unknown += 1,
                        }
                    }
                    tracing::info!(
                        "texture queue (probe{}): {slots} slots, {} distinct textures waiting, {new} without a host texture needing {} MB, {unknown} not sized",
                        if read_only { ", read slots" } else { "" },
                        seen.len(),
                        bytes >> 20,
                    );
                }
            }
        }
        served
    }

    /// Makes picked slots ([`HostHeap::pick_textures`], [`HostHeap::write_made`]):
    /// their textures asked to be made resident, in batches, then their
    /// slots written, now or once resident ([`HostHeap::write_resident`]).
    /// Returns how many were written now.
    fn make_picked(&self, picked: Vec<((u32, u64, bool), Option<HostCopy>)>, lap: &mut Lap) -> usize {
        // Read slots come first, up to their own line: a shader reads them
        // null until made, and they are few (`crate::vram::has_room_for_read`).
        // The rest stop at the common line, which leaves lowering alone.
        // Made in batches, the line asked again before each: their
        // textures become resident at once (below), which the usage shows.
        let mut served = 0;
        for batch in picked.chunks(SERVED_BATCH) {
            let room = |read: bool| if read { crate::vram::room_for_read() } else { crate::vram::room() };
            let (read_room, other_room) = (room(true), room(false));
            let (batch, textures): (Vec<(u32, u64, bool)>, Vec<_>) =
                batch.iter().take_while(|((_, _, read), _)| if *read { read_room } else { other_room }).cloned().unzip();
            lap.to(LAP_ROOM);
            if batch.is_empty() {
                break;
            }
            // Their textures resident before their slots are written: the
            // heap is the one the GPU runs from, and the submission running
            // now may read these very slots (they are read slots because
            // shaders read them each frame). A host texture is made not
            // resident and made resident only before the next submission
            // (`crate::resource`): a shader of the running one reading it
            // there hung the GPU.
            let textures: Vec<_> = textures.into_iter().flatten().collect();
            textures.iter().for_each(crate::resource::raise_copy);
            lap.to(LAP_LOOKUP);
            // Asked for, not waited for: a batch not resident yet is written
            // on a later call, and shaders read its slots null until then.
            let resident = crate::resource::make_resident_now(&textures);
            lap.to(LAP_RESIDE);
            match resident {
                Some(0) => {}
                Some(value) => {
                    let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
                    made.residing_slots.extend(batch.iter().map(|b| b.0));
                    made.residing.push((value, batch, textures));
                    self.residing_first.fetch_min(value, std::sync::atomic::Ordering::AcqRel);
                    serve_count(3, 1);
                    lap.to(LAP_RESIDE);
                    continue;
                }
                // Not made resident: left waiting, tried again next frame.
                None => break,
            }
            for &(index, handle, read) in &batch {
                #[cfg(not(feature = "diagnostics"))]
                let _ = read;
                #[cfg(feature = "diagnostics")]
                if read {
                    if let Some(View::Placed(_, resource, _)) = super::view(handle) {
                        read_kinds::note(&resource);
                    }
                    READS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                // Made as for a draw: the slot leaves the queue there.
                self.make_slot(index, handle, true, false);
                served += 1;
            }
            lap.to(LAP_SLOTS);
        }
        served
    }

    /// Diagnostics, at the queue line: the host textures this heap's slots
    /// hold (kept resident for heap-indexing shaders, `crate::bindless`),
    /// by who read them: shaders by index in the last [`UNREAD_FRAMES`]
    /// (read marks), else a draw's table lately ([`lately`]), else neither;
    /// a texture counts once, in the first of those its slots reach.
    #[cfg(feature = "diagnostics")]
    fn log_held(&self, frame: u64) {
        let slots = self.viewed.texture_slots(|r| crate::resource::host_bytes(r as crate::object::This));
        if slots.is_empty() {
            return;
        }
        let now = (frame as u32).wrapping_add(1);
        let mut class: std::collections::HashMap<usize, u8> = std::collections::HashMap::new();
        // Of the textures no one read: one of whose slots give-back may take.
        let mut placed = std::collections::HashSet::new();
        let made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        let mut sizes = std::collections::HashMap::new();
        for (index, r, size) in slots {
            sizes.insert(r, size);
            let i = index as usize;
            if made.textures_made.contains_key(&index) {
                placed.insert(r);
            }
            let read = made.read_at.get(i).is_some_and(|&s| s != 0 && now.wrapping_sub(s) <= UNREAD_FRAMES);
            let tabled = self.tabled.get(i).is_some_and(|s| lately(s.load(Relaxed), frame));
            let c = if read { 0 } else if tabled { 1 } else { 2 };
            let e = class.entry(r).or_insert(c);
            *e = (*e).min(c);
        }
        drop(made);
        let (mut n, mut mb) = ([0u64; 3], [0u64; 3]);
        // Of "neither": (textures_made, list-used at the normal priority).
        let (mut by_placed, mut by_list) = ((0u64, 0u64), (0u64, 0u64));
        for (&r, &c) in &class {
            if let Some(&Some((bytes, listed))) = sizes.get(&r) {
                n[c as usize] += 1;
                mb[c as usize] += bytes;
                if c == 2 && placed.contains(&r) {
                    by_placed = (by_placed.0 + 1, by_placed.1 + bytes);
                }
                if c == 2 && listed {
                    by_list = (by_list.0 + 1, by_list.1 + bytes);
                }
            }
        }
        tracing::info!(
            "heap-held host textures: read by index {} ({} MB), by a table lately {} ({} MB), neither {} ({} MB; of them give-back may take {} ({} MB), a list uses {} ({} MB))",
            n[0], mb[0] >> 20, n[1], mb[1] >> 20, n[2], mb[2] >> 20,
            by_placed.0, by_placed.1 >> 20, by_list.0, by_list.1 >> 20
        );
    }

    /// With read marks, while video memory is short: slots made with a
    /// host texture's view (any way: [`Made::textures_made`]) that shaders
    /// (by index) did not read for [`UNREAD_FRAMES`] and no table ever read
    /// (a list recorded once may run again and read the table's slot)
    /// are given back, up to [`GIVEN_BACK_PER_FRAME`]: they read null and
    /// wait again, made again one frame after a shader reads them or when a
    /// draw's table does. Their textures, which the heap then no longer
    /// views, are no longer kept resident for it (`crate::bindless`) and go
    /// the way of any texture no list uses (`crate::resource`).
    fn give_back_unread(&self, frame: u64) {
        let now = (frame as u32).wrapping_add(1);
        let old = |stamp: u32| stamp == 0 || now.wrapping_sub(stamp) > UNREAD_FRAMES;
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        let picked: Vec<(u32, u64)> = made
            .textures_made
            .iter()
            .filter(|&(&i, _)| !made.postponed[i as usize] && old(made.read_at[i as usize]) && self.tabled[i as usize].load(Relaxed) == 0)
            .take(GIVEN_BACK_PER_FRAME)
            .map(|(&i, &h)| (i, h))
            .collect();
        for (index, handle) in picked {
            made.textures_made.remove(&index);
            // Made from this record still (a rewrite makes it anew).
            // SAFETY: the handle is a descriptor slot in title memory.
            let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
            let key = u64::from(generation) << 32 | u64::from(i);
            if tag != VIEW_TAG || made.keys[index as usize] != key {
                continue;
            }
            let (Some(view), Some(slot)) = (view_at(i, generation), self.slot_of(index, false)) else {
                continue;
            };
            made.postponed[index as usize] = true;
            self.ready[index as usize].store(0, Relaxed);
            made.writes += 1;
            let write = made.writes;
            made.queue.insert(index, Waiting { due: u64::MAX, write, handle, read: false });
            self.set_mark(slot, None);
            null_for(&view, self.cpu(slot));
            self.viewed.set(index, Some(&view), false);
            self.keep(slot, None);
            #[cfg(feature = "diagnostics")]
            GIVEN_BACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Applies the read marks taken since the last call ([`note_reads`]):
    /// a postponed slot shaders read waits no longer and goes first.
    // shortcut: marks do not name their heap; the first heap served after
    // a submission takes them all (the title binds one view heap for its
    // heap-indexing shaders, as far as seen).
    fn take_reads(&self, made: &mut Made, frame: u64) {
        let slots = std::mem::take(&mut *READ.lock().unwrap_or_else(|e| e.into_inner()));
        if slots.is_empty() {
            return;
        }
        // Host slots past the title's own are pool slots: their title slot.
        let pooled: std::collections::HashMap<u32, u32> = if slots.last().is_some_and(|&s| s >= self.count) {
            let remapped = self.remapped.lock().unwrap_or_else(|e| e.into_inner());
            remapped.0.iter().enumerate().filter(|&(_, &s)| s != 0).map(|(past, &s)| (s, self.count + past as u32)).collect()
        } else {
            Default::default()
        };
        #[cfg(feature = "diagnostics")]
        let (mut null, mut unknown, mut norecord, mut texture, mut other) = (0u64, 0u64, 0u64, 0u64, 0u64);
        for &slot in &slots {
            let index = if slot < self.count { Some(slot) } else { pooled.get(&slot).copied() };
            let Some(index) = index.filter(|&i| i < self.title_count) else {
                #[cfg(feature = "diagnostics")]
                {
                    unknown += 1;
                }
                continue;
            };
            made.read_at[index as usize] = (frame as u32).wrapping_add(1).max(1);
            if let Some(w) = made.queue.get_mut(&index) {
                w.read = true;
                w.due = w.due.min(frame);
                #[cfg(feature = "diagnostics")]
                {
                    null += 1;
                }
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    if made.keys[index as usize] == 0 {
                        norecord += 1;
                    } else if made.textures_made.contains_key(&index) {
                        texture += 1;
                    } else {
                        other += 1;
                    }
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        {
            use std::sync::atomic::Ordering::Relaxed;
            READS[0].fetch_add(slots.len() as u64, Relaxed);
            READS[1].fetch_add(null, Relaxed);
            READS[2].fetch_add(unknown, Relaxed);
            READS[4].fetch_add(norecord, Relaxed);
            READS[5].fetch_add(texture, Relaxed);
            READS[6].fetch_add(other, Relaxed);
        }
    }

    /// Its texture queue as without read marks: slots made newest write
    /// first, read or not (tests of that order).
    #[cfg(test)]
    pub(crate) fn without_read_marks(&self) {
        self.by_reads.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// The postponed slots waiting in the queue ([`HostHeap::serve_textures`]).
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.made.lock().unwrap_or_else(|e| e.into_inner()).queue.len()
    }

    /// The host slot title slot `index` is made in: its own below `count`;
    /// past it (a capped heap), the pool slot it has, one taken if `take`.
    fn slot_of(&self, index: u32, take: bool) -> Option<u32> {
        let Some(past) = index.checked_sub(self.count) else {
            return Some(index);
        };
        let mut guard = self.remapped.lock().unwrap_or_else(|e| e.into_inner());
        let (slots, mapped) = &mut *guard;
        match *slots.get(past as usize)? {
            0 => {}
            slot => return Some(slot),
        }
        if !take || *mapped >= REMAP_SLOTS {
            return None;
        }
        let slot = self.take(1, true)?;
        slots[past as usize] = slot;
        *mapped += 1;
        held::add(held::Use::Pool, 1);
        self.write_remap(past, slot);
        Some(slot)
    }

    /// Title slot `index`, if past `count`, gives its pool slot back: it
    /// reads null.
    fn unmap(&self, index: u32) {
        let Some(past) = index.checked_sub(self.count) else { return };
        let mut guard = self.remapped.lock().unwrap_or_else(|e| e.into_inner());
        let (slots, mapped) = &mut *guard;
        let Some(slot) = slots.get_mut(past as usize).filter(|s| **s != 0) else {
            return;
        };
        let slot = std::mem::take(slot);
        *mapped -= 1;
        held::add(held::Use::Pool, -1);
        self.write_remap(past, self.total - 1);
        let quiet = crate::host::quiet_points();
        self.retired.lock().unwrap_or_else(|e| e.into_inner()).push((quiet, slot));
        self.viewed.set(index, None, false);
    }

    /// A draw reads title slots `[first, first + n)` through a table in the
    /// heap (`crate::draw`): stamped as a table's ([`Made::tabled`]), so
    /// that give-back leaves them, the entries its shader does not name too
    /// (descriptor arrays), which read marks do not see.
    pub(crate) fn read_through_table(&self, first: u32, n: u32) {
        let to = first.saturating_add(n).min(self.title_count);
        if first >= to {
            return;
        }
        let stamp = (crate::frame::current() as u32).wrapping_add(1).max(1);
        for index in first..to {
            self.tabled[index as usize].store(stamp, Relaxed);
        }
    }

    /// Draws read title slots `[first, first + n)` through a table: those
    /// past `count` (a capped heap) are made afresh in the lists' slots for
    /// that (`crate::draw`), so they give their pool slots back and take
    /// none when the title writes them again within [`TABLED_FRAMES`]. The
    /// title rewrites its tables' slots every few frames (thousands a
    /// frame), and made in the pool when written they took all of it.
    /// shortcut: a shader picking such a slot by index reads null, until
    /// the title writes another record there after the window (the title
    /// rewrites its tables' slots every ten or so frames).
    pub(crate) fn tabled(&self, first: u32, n: u32) {
        let (from, to) = (first.max(self.count), first.saturating_add(n).min(self.title_count));
        if from >= to {
            return;
        }
        let stamp = (crate::frame::current() as u32).wrapping_add(1).max(1);
        let _made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        for index in from..to {
            self.tabled[index as usize].store(stamp, Relaxed);
            self.unmap(index);
        }
    }

    /// Remap entry `past` (title slot `count + past`) names host slot `slot`.
    fn write_remap(&self, past: u32, slot: u32) {
        let Some((_, data)) = &self.strides else { return };
        let at = victory_shader::emit::VIEW_TABLE_HEADER + self.total + past;
        // SAFETY: a remap entry of the mapped table (one per title slot
        // from `count` on).
        unsafe { (*data as *mut u32).add(at as usize).write_volatile(slot) };
    }

    /// The view host slot `index` was made from, in a few words, with the
    /// title and host addresses of a buffer view (diagnostics). "null" for
    /// a slot never made or left null.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn describe_slot(&self, index: u32) -> Option<String> {
        let key = *self.made.lock().unwrap_or_else(|e| e.into_inner()).keys.get(index as usize)?;
        // A view the host could not make leaves a null view, its record
        // noted all the same; it keeps no resource.
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner()).get(index as usize).is_some_and(Option::is_some);
        if key == 0 || (!kept && !self.sampler) {
            return Some("null".into());
        }
        let view = view_at(key as u32, (key >> 32) as u32)?;
        let mut text: String = format!("{view:?}").chars().take(120).collect();
        if let Some((address, len, _)) = buffer_view(&view) {
            let host = view_copy(&view).map(|(s, ..)| s.gpu(address));
            text.push_str(&format!(" title {address:#x}+{len:#x} host {host:#x?}"));
        }
        Some(text)
    }

    /// Whether slot `index` was made from a record (tests).
    #[cfg(test)]
    pub(crate) fn made(&self, index: u32) -> bool {
        self.made.lock().unwrap_or_else(|e| e.into_inner()).keys[index as usize] != 0
    }
}

/// Diagnostics (capped view heaps): which title slots of a capped view heap
/// hold a live view, by 65,536-slot block, and what lies past the host's
/// title slots. Logged at power-of-two frames.
#[cfg(feature = "diagnostics")]
pub(crate) mod census {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Per title slot: holds a live view; and the host's title slot count.
    static LIVE: Mutex<(Vec<bool>, u32)> = Mutex::new((Vec::new(), 0));
    /// Draw tables reaching past the host's title slots (made afresh).
    pub(crate) static PAST_TABLES: AtomicU64 = AtomicU64::new(0);

    pub(super) fn note(index: u32, count: u32, handle: u64) {
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let live = tag == super::VIEW_TAG && super::view_at(i, generation).is_some();
        note_live(&[(index, live)], count);
    }

    /// Slots (index, whether a live view) of a heap with `count` host slots.
    pub(super) fn note_live(slots: &[(u32, bool)], count: u32) {
        let Some(last) = slots.iter().map(|&(index, _)| index).max() else {
            return;
        };
        let mut g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        g.1 = count;
        if g.0.len() <= last as usize {
            g.0.resize(last as usize + 1, false);
        }
        for &(index, live) in slots {
            g.0[index as usize] = live;
        }
    }

    pub(crate) fn log() {
        let g = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if g.0.is_empty() {
            return;
        }
        let blocks: Vec<usize> = g.0.chunks(1 << 16).map(|c| c.iter().filter(|&&l| l).count()).collect();
        let live: usize = blocks.iter().sum();
        let past = g.0.iter().skip(g.1 as usize).filter(|&&l| l).count();
        let highest = g.0.iter().rposition(|&l| l);
        tracing::warn!(
            live,
            past,
            ?highest,
            host_title_slots = g.1,
            past_tables = PAST_TABLES.load(Ordering::Relaxed),
            ?blocks,
            "view heap census (live views per 65,536 title slots)"
        );
    }
}

/// Diagnostics: draw tables reaching past the host's title slots, per usage
/// line (5 s): how many draws ask for one, at how many distinct title bases,
/// the title slots those cover, their sizes and how many entries shaders
/// use, bases whose contents changed within the line, and bases also seen
/// in the line before. Sizes a mapping of those title slots shared by every
/// list instead of tables made per list.
#[cfg(feature = "diagnostics")]
pub(crate) mod past {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Line {
        asked: u64,
        used: u64,
        /// Per base: entries, contents hash, contents changed.
        bases: HashMap<u32, (u32, u64, bool)>,
        before: HashSet<u32>,
        lowest: u32,
        highest: u32,
    }

    static LINE: Mutex<Option<Line>> = Mutex::new(None);

    /// A draw asks for the table at title slot `base`, `n` slots of which
    /// shaders use `used`, holding `words`.
    pub(crate) fn note(base: u32, n: u32, used: usize, words: &[u32]) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        words.hash(&mut h);
        let hash = h.finish();
        let mut g = LINE.lock().unwrap_or_else(|e| e.into_inner());
        let line = g.get_or_insert_with(|| Line { lowest: u32::MAX, ..Default::default() });
        line.asked += 1;
        line.used += used as u64;
        line.lowest = line.lowest.min(base);
        line.highest = line.highest.max(base + n);
        let e = line.bases.entry(base).or_insert((n, hash, false));
        e.0 = e.0.max(n);
        if e.1 != hash {
            e.1 = hash;
            e.2 = true;
        }
    }

    pub(super) fn line() -> String {
        let mut g = LINE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(line) = g.as_mut() else {
            return String::new();
        };
        let mut covered: Vec<(u32, u32)> = line.bases.iter().map(|(&b, &(n, ..))| (b, b + n)).collect();
        covered.sort_unstable();
        let (mut slots, mut end) = (0u64, 0u32);
        for (b, e) in covered {
            let from = b.max(end);
            if e > from {
                slots += u64::from(e - from);
            }
            end = end.max(e);
        }
        let ns: Vec<u32> = line.bases.values().map(|v| v.0).collect();
        let sum: u64 = ns.iter().map(|&n| u64::from(n)).sum();
        let hist = [4, 16, 64, 256, u32::MAX].map(|top| ns.iter().filter(|&&n| n <= top).count());
        let changed = line.bases.values().filter(|v| v.2).count();
        let again = line.bases.keys().filter(|b| line.before.contains(b)).count();
        let mut residues: HashMap<u32, usize> = HashMap::new();
        for &b in line.bases.keys() {
            *residues.entry(b % 128).or_default() += 1;
        }
        let mut top: Vec<(usize, u32)> = residues.into_iter().map(|(r, c)| (c, r)).collect();
        top.sort_unstable_by(|a, b| b.cmp(a));
        top.truncate(4);
        let text = format!(
            "; past tables: {} asked, {} bases ({changed} changed, {again} also in the line before), \
             {slots} title slots covered ({sum} summed), n <= 4/16/64/256/any {hist:?}, max {}, \
             used entries per ask {:.1}, title {}..{}, base mod 128 top (count, residue) {top:?}",
            line.asked,
            line.bases.len(),
            ns.iter().max().unwrap_or(&0),
            line.used as f64 / line.asked.max(1) as f64,
            line.lowest,
            line.highest,
        );
        let before = line.bases.keys().copied().collect();
        *line = Line { lowest: u32::MAX, before, ..Default::default() };
        text
    }
}

/// What the dynamic slots of title view heaps are held for (lists' tables,
/// root-view runs and the slots used in them, UAV clears, host copies' view
/// pairs, and the lists holding any), for the usage line
/// [`HostHeap::dynamic`] logs with the diagnostics feature. Our own view heap
/// (`crate::memory::heap`) is not counted.
pub(crate) mod held {
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Use {
        /// Slots of fresh tables lists hold.
        Tables,
        RootRuns,
        RootUsed,
        Clears,
        Pairs,
        Lists,
        /// Pool slots of title slots past a capped heap's own.
        Pool,
    }

    #[cfg(feature = "diagnostics")]
    static HELD: [std::sync::atomic::AtomicI64; 7] = [const { std::sync::atomic::AtomicI64::new(0) }; 7];

    /// The per-use counts now, in [`Use`] order.
    #[cfg(feature = "diagnostics")]
    pub(super) fn counts() -> [i64; 7] {
        use std::sync::atomic::Ordering::Relaxed;
        [0, 1, 2, 3, 4, 5, 6].map(|k| HELD[k].load(Relaxed))
    }

    /// The per-use counts as the usage line names them, for counts taken at
    /// another moment (`HostHeap::peak`).
    #[cfg(feature = "diagnostics")]
    pub(super) fn counts_line(held: &[i64; 7]) -> String {
        let [tables, runs, used, clears, pairs, lists, pool] = *held;
        format!(
            "tables {tables}, root runs {runs} ({used} used), clears {clears}, pairs {pairs}, pool {pool}, by {lists} lists"
        )
    }

    /// `n` more (or fewer) slots, or lists, held for `what`.
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    pub(crate) fn add(what: Use, n: i64) {
        #[cfg(feature = "diagnostics")]
        HELD[what as usize].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// Lists executed again without a reset between (since the start).
    #[cfg(feature = "diagnostics")]
    pub(crate) static AGAIN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    /// Slots held by lists not yet executed since made or reset; and the
    /// most since the last line.
    #[cfg(feature = "diagnostics")]
    pub(crate) static PENDING: [std::sync::atomic::AtomicI64; 2] = [const { std::sync::atomic::AtomicI64::new(0) }; 2];

    #[cfg(feature = "diagnostics")]
    pub(crate) fn pending(n: i64) {
        use std::sync::atomic::Ordering::Relaxed;
        let now = PENDING[0].fetch_add(n, Relaxed) + n;
        PENDING[1].fetch_max(now, Relaxed);
    }

    #[cfg(feature = "diagnostics")]
    static GIVEN_BACK: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

    /// A list gave its slots back after holding them `ms`.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn given_back(ms: u64) {
        GIVEN_BACK[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        GIVEN_BACK[1].fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// Live lists' tables by (size, content), and how many lists hold each.
    #[cfg(feature = "diagnostics")]
    type TwinCounts = std::collections::HashMap<(usize, Box<[u32]>), u32>;
    /// Tables lists hold, by content: how many slots other live lists
    /// already hold the same content in (what sharing would save), now.
    #[cfg(feature = "diagnostics")]
    static TWINS: std::sync::Mutex<Option<TwinCounts>> = std::sync::Mutex::new(None);
    #[cfg(feature = "diagnostics")]
    static TWIN_SLOTS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    /// A list made (`made`) or dropped a table of `n` slots with `key`'s content.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn twin(made: bool, key: &(usize, Box<[u32]>), n: u32) {
        let mut guard = TWINS.lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(Default::default);
        if made {
            let c = map.entry(key.clone()).or_insert(0);
            if *c > 0 {
                TWIN_SLOTS.fetch_add(i64::from(n), std::sync::atomic::Ordering::Relaxed);
            }
            *c += 1;
        } else if let Some(c) = map.get_mut(key) {
            *c -= 1;
            if *c > 0 {
                TWIN_SLOTS.fetch_sub(i64::from(n), std::sync::atomic::Ordering::Relaxed);
            } else {
                map.remove(key);
            }
        }
    }

    #[cfg(feature = "diagnostics")]
    pub(super) fn line() -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let twins = TWIN_SLOTS.load(Relaxed);
        let [tables, runs, used, clears, pairs, lists, pool] = counts();
        let [back, ms] = [0, 1].map(|k| GIVEN_BACK[k].swap(0, Relaxed));
        let age = ms.checked_div(back).unwrap_or(0);
        format!(
            "tables {tables} ({twins} the same content as another list's), root runs {runs} ({used} used), clears {clears}, pairs {pairs}, pool {pool}, \
             by {lists} lists; \
             {back} lists gave slots back, held {age} ms on average; {} lists executed again before a reset; \
             held by lists not yet executed {} (most {})",
            AGAIN.load(Relaxed),
            PENDING[0].load(Relaxed),
            PENDING[1].swap(PENDING[0].load(Relaxed), Relaxed)
        )
    }
}

#[cfg(feature = "diagnostics")]
impl HostHeap {
    /// Samples the usage peak: the most dynamic slots taken since the
    /// usage line last logged, with what they were held for then. The
    /// counts lag by the take it samples (its user has not said yet).
    fn note_peak(&self, used: u32) {
        if self.count == 0 {
            return;
        }
        let mut peak = self.peak.lock().unwrap_or_else(|e| e.into_inner());
        if used > peak.0 {
            *peak = (used, held::counts());
        }
    }

    /// Every 5 s, and at the first few refusals, of a title view heap: how
    /// much of the dynamic range is taken, its largest free run, how many
    /// 256-slot runs it still has, and what the slots are held for.
    fn note_usage(&self, taken: &[bool], refused: Option<usize>) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
        static REFUSALS: AtomicU32 = AtomicU32::new(0);
        if self.count == 0 {
            return;
        }
        let first_refusals = refused.is_some() && REFUSALS.fetch_add(1, Ordering::Relaxed) < 4;
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let due = last.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(5));
            if !due && !first_refusals {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        let used = taken.iter().filter(|&&t| t).count();
        let (most, then) = {
            let mut peak = self.peak.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *peak)
        };
        let (mut largest, mut runs256, mut run) = (0, 0, 0);
        for &t in taken.iter().chain([&true]) {
            if t {
                largest = largest.max(run);
                runs256 += run / 256;
                run = 0;
            } else {
                run += 1;
            }
        }
        tracing::info!(
            refused = ?refused,
            "dynamic view slots: {used} of {} taken, largest free run {largest}, {runs256} free 256-runs; held: {}{}; most {most} taken since the last line, held then: {}",
            self.dynamic,
            held::line(),
            past::line(),
            held::counts_line(&then)
        );
    }
}

/// Logs `what` the first time it happens.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A view description from its words, with the format as the host has it.
fn srv_desc(words: &[u32; 10]) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
            .read_unaligned()
    }
}

fn uav_desc(words: &[u32; 10]) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
            .read_unaligned()
    }
}

/// Where host views of raw buffers start, in bytes
/// (`D3D12_RAW_UAV_SRV_BYTE_ALIGNMENT`).
const RAW_ALIGNMENT: u64 = 16;

/// Whether the host views a structured buffer of this stride as raw.
/// Translated shaders address buffers by byte (`element_byte` in
/// `victory-shader`): the title reads one view by element and by byte
/// (scalar loads), and some hosts (seen on NVIDIA) scale accesses by byte by a
/// structured view's stride, which reads other elements.
fn raw_view(stride: u32) -> bool {
    stride > 0 && stride.is_multiple_of(4)
}

/// What the start of a host view of `element`-byte elements (in a view of
/// structure `stride`) must be a multiple of in its buffer.
fn alignment(element: u64, stride: u32) -> u64 {
    if raw_view(stride) { RAW_ALIGNMENT } else { element }
}

/// The byte stride of a buffer view (its element size, at least 1), 0 for
/// other views: what the view-stride table holds for it.
pub(crate) fn view_stride(view: &View) -> u32 {
    let (unordered, words): (bool, &[u32; 10]) = match view {
        // Read as raw buffers (`make`).
        View::Constant(..) => return 4,
        View::Shader(_, Some(desc)) => (false, desc),
        View::Unordered(_, _, Some(desc)) => (true, desc),
        View::Placed(unordered, resource, desc) if resource[0] == 1 => {
            match desc[..10].try_into() {
                Ok(words) => (*unordered, words),
                Err(_) => return 0,
            }
        }
        _ => return 0,
    };
    // The view dimension: buffer (1) for shader and unordered views alike.
    if words[1] != 1 {
        return 0;
    }
    let element = if unordered {
        let desc = uav_desc(words);
        // SAFETY: a buffer view's union member.
        let buffer = unsafe { desc.Anonymous.Buffer };
        if buffer.StructureByteStride > 0 {
            u64::from(buffer.StructureByteStride)
        } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
            4
        } else {
            crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
        }
    } else {
        element_size(&srv_desc(words))
    };
    // Nonzero: shaders taking views at computed indices read the null buffer
    // view where the table holds 0 (`victory_shader::emit`).
    element.max(1) as u32
}

/// Bytes per element of a buffer view.
fn element_size(desc: &D3D12_SHADER_RESOURCE_VIEW_DESC) -> u64 {
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    }
}

/// Writes slot `index`'s view address into the view addresses at `data`:
/// a buffer view's title address, a constant buffer's own, or an
/// acceleration structure view's (dword 0 low, dword 1 bits 0-15 high);
/// zeros for anything else.
fn write_address(data: usize, index: usize, view: Option<&View>) {
    let address = view
        .and_then(|v| match v {
            // A constant buffer's address, the one its console descriptor
            // holds: programs read it as a pointer to its data.
            View::Constant(address, _) => Some(*address),
            _ => acceleration_structure(v).or_else(|| buffer_range(v).map(|(a, _)| a)),
        })
        .unwrap_or(0);
    let words = [address as u32, (address >> 32) as u32 & 0xFFFF];
    // SAFETY: the mapped view addresses hold 8 bytes per slot of the heap.
    unsafe { ((data + 8 * index) as *mut [u32; 2]).write_unaligned(words) };
}

/// The title address of the acceleration structure a shader resource view
/// names (its description's location, with no resource): programs that
/// walk the structure themselves read it from the descriptor's words.
fn acceleration_structure(view: &View) -> Option<u64> {
    let words: &[u32] = match view {
        View::Shader(_, Some(words)) => words,
        View::Placed(false, _, desc) => desc,
        _ => return None,
    };
    if words[1] != D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32 {
        return None;
    }
    let address = u64::from(words[4]) | u64::from(words[5]) << 32;
    #[cfg(feature = "diagnostics")]
    {
        static SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
            let placed = matches!(view, View::Placed(..));
            tracing::info!(placed, address = format_args!("{address:#x}"), "acceleration structure view");
        }
    }
    Some(address)
}

/// The title memory a buffer shader or unordered access view reads: its
/// address and length.
pub(crate) fn buffer_range(view: &View) -> Option<(u64, u64)> {
    buffer_view(view).map(|(address, len, _)| (address, len))
}

/// The title memory a buffer shader or unordered access view reads: its
/// address and length, and what its start must be a multiple of in the
/// host copy.
pub(crate) fn buffer_view(view: &View) -> Option<(u64, u64, u64)> {
    let (base, words): (u64, &[u32; 10]) = match view {
        View::Shader(r, Some(desc)) => (
            crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64,
            desc,
        ),
        View::Placed(false, resource, desc) if resource[0] == 1 => (
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            desc[..10].try_into().ok()?,
        ),
        View::Unordered(r, _, Some(desc)) => {
            let base = crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64;
            return unordered_range(base, desc);
        }
        View::Placed(true, resource, desc) if resource[0] == 1 => {
            let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            return unordered_range(base, desc[..10].try_into().ok()?);
        }
        _ => return None,
    };
    let desc = srv_desc(words);
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
        alignment(element, buffer.StructureByteStride),
    ))
}

/// The host copy a buffer view's bytes are in (the one its host view
/// reads, [`crate::shadow::for_view`]) and the view's title range. Its
/// start is a multiple of [`buffer_view`]'s alignment in that copy, as in
/// the view [`make`] makes.
pub(crate) fn view_copy(view: &View) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    let (address, len, align) = buffer_view(view)?;
    let (shadow, _) = for_view(address, len, align)?;
    Some((shadow, address, len))
}

/// [`buffer_view`] of an unordered access view of memory at `base`.
fn unordered_range(base: u64, words: &[u32; 10]) -> Option<(u64, u64, u64)> {
    let desc = uav_desc(words);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32)?.0
    };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
        alignment(element, buffer.StructureByteStride),
    ))
}

/// The host resource a slot made by [`make`] views, if any, and the view's
/// own copy of title memory ([`crate::shadow::for_view`]): the slot holds
/// it, so that draws reading the view find and refresh that copy.
type Kept = Option<(ID3D12Resource, Option<std::sync::Arc<crate::shadow::Shadow>>)>;

/// Buffer views refused so far (diagnostics: the first are logged).
#[cfg(feature = "diagnostics")]
static REFUSED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The dwords of `count` structures of `stride` bytes, if a view can have
/// that many.
fn raw_elements(count: u32, stride: u32) -> Option<u32> {
    let n = count.checked_mul(stride / 4);
    if n.is_none() {
        once!(count, stride, "structured buffer too large for a raw view");
    }
    n
}

fn buffer_srv(
    address: u64,
    len: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> Option<Kept> {
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    if element == 0 {
        once!(len, "buffer view of elements without a size");
        return None;
    }
    let stride = buffer.StructureByteStride;
    let align = alignment(element, stride);
    // The copy its own bytes are in, its first element on `align` there.
    let start = address + buffer.FirstElement * element;
    #[cfg(feature = "diagnostics")]
    crate::writer::view(stride, start, u64::from(buffer.NumElements) * element);
    let Some((shadow, own)) =
        for_view(start, u64::from(buffer.NumElements) * element, align)
    else {
        #[cfg(feature = "diagnostics")]
        if REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::info!(start = format_args!("{start:#x}"), len, element, count = buffer.NumElements, "refused buffer view: no host copy");
        }
        return None;
    };
    let offset = shadow.offset(start);
    let unit = if raw_view(stride) {
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
        buffer.FirstElement = offset / 4;
        buffer.NumElements = raw_elements(buffer.NumElements, stride)?;
        buffer.StructureByteStride = 0;
        buffer.Flags = D3D12_BUFFER_SRV_FLAG_RAW;
        4
    } else {
        buffer.FirstElement = offset / element;
        element
    };
    let (first, count) = (buffer.FirstElement, buffer.NumElements);
    if !in_buffer(&shadow, first, count, unit) {
        #[cfg(feature = "diagnostics")]
        if REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::info!(start = format_args!("{start:#x}"), first, count, element, "refused buffer view: empty or past its copy");
        }
        once!(first, count, element, "buffer view empty or past its host copy");
        return None;
    }
    let host = host()?;
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateShaderResourceView(&shadow.buffer, Some(&desc), at)
    };
    Some(Some((shadow.buffer.clone(), own.then_some(shadow))))
}

/// Whether `count` elements of `element` bytes from element `first` lie in
/// what host views of `copy`'s buffer may reach
/// ([`crate::shadow::Shadow::host_len`]). The console takes a view that is
/// empty or runs past its memory; the host removes the device for one.
fn in_buffer(copy: &crate::shadow::Shadow, first: u64, count: u32, element: u64) -> bool {
    within(copy.host_len(), first, count, element)
}

fn within(width: u64, first: u64, count: u32, element: u64) -> bool {
    count > 0 && first.saturating_add(u64::from(count)).saturating_mul(element) <= width
}

/// An unordered access view of title buffer memory at `address` (`len`
/// bytes) on its host copy, as [`buffer_srv`]; false if the copy cannot be
/// written by shaders (upload memory).
/// shortcut: what shaders write stays in the host copy; title memory (and
/// so the CPU, and copies run on the CPU) does not see it.
fn buffer_uav(
    address: u64,
    len: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> Option<Kept> {
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    if element == 0 {
        once!(len, "unordered buffer view of elements without a size");
        return None;
    }
    let stride = buffer.StructureByteStride;
    let start = address + buffer.FirstElement * element;
    // Made for shaders' writes, where it is made here.
    let (shadow, own) = crate::shadow::for_writes(|| {
        for_view(start, u64::from(buffer.NumElements) * element, alignment(element, stride))
    })?;
    // SAFETY: a live buffer.
    let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
    if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
        once!("unordered access to a buffer whose host copy shaders cannot write");
        return None;
    }
    let offset = shadow.offset(start);
    let unit = if raw_view(stride) {
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
        buffer.FirstElement = offset / 4;
        buffer.NumElements = raw_elements(buffer.NumElements, stride)?;
        buffer.StructureByteStride = 0;
        buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
        4
    } else {
        buffer.FirstElement = offset / element;
        element
    };
    buffer.CounterOffsetInBytes = 0;
    let (first, count) = (buffer.FirstElement, buffer.NumElements);
    if !in_buffer(&shadow, first, count, unit) {
        once!(first, count, element, "unordered buffer view empty or past its host copy");
        return None;
    }
    let host = host()?;
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateUnorderedAccessView(&shadow.buffer, None::<&ID3D12Resource>, Some(&desc), at)
    };
    MARK.with(|m| m.set(shadow.mark_entry(start)));
    Some(Some((shadow.buffer.clone(), own.then_some(shadow))))
}

/// The copy a buffer view reads ([`crate::shadow::for_view`]), asked once
/// per slot made: while a [`Found`] lives on this thread, the slot's view
/// ([`make`]) and its bindless entry (`crate::bindless`, through
/// [`view_copy`]) share one answer. Asked twice, the second lookup cost
/// 18-36 ms of placed-buffer slots a world frame (`VICTORY_OFF=found`: asked
/// twice again).
fn for_view(address: u64, len: u64, align: u64) -> Option<(std::sync::Arc<crate::shadow::Shadow>, bool)> {
    let key = (address, len, align);
    let hit = FOUND.with(|f| match &*f.borrow() {
        Some((Some(k), v)) if *k == key => Some(v.clone()),
        _ => None,
    });
    if let Some(hit) = hit {
        return hit;
    }
    let found = crate::shadow::for_view(address, len, align);
    FOUND.with(|f| {
        if let Some(memo) = &mut *f.borrow_mut() {
            *memo = (Some(key), found.clone());
        }
    });
    found
}

type Memo = (Option<(u64, u64, u64)>, Option<(std::sync::Arc<crate::shadow::Shadow>, bool)>);

thread_local! {
    /// [`for_view`]'s last answer while a [`Found`] lives (none: not kept).
    static FOUND: std::cell::RefCell<Option<Memo>> = const { std::cell::RefCell::new(None) };
}

/// Keeps [`for_view`]'s answers on this thread until dropped.
struct Found;

impl Found {
    fn new() -> Option<Found> {
        crate::switch::kept("found").then(|| {
            FOUND.with(|f| *f.borrow_mut() = Some((None, None)));
            Found
        })
    }
}

impl Drop for Found {
    fn drop(&mut self) {
        FOUND.with(|f| *f.borrow_mut() = None);
    }
}

thread_local! {
    /// The view-mark entry of the unordered buffer view [`make`] last made
    /// on this thread ([`make_marked`]).
    static MARK: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

/// [`make`], and the view-mark entry of the view if it is an unordered
/// buffer view whose writes shaders mark (`victory_shader::emit`, "Write
/// marks").
fn make_marked(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> (Option<Kept>, Option<(u32, u32)>) {
    MARK.with(|m| m.set(None));
    let kept = make(view, at);
    (kept, MARK.with(std::cell::Cell::take))
}

/// Whether the host can make a shader (or unordered access) view of
/// `texture` in `format` (none: the texture's own). The console allows any
/// view; the host refuses (and removes the device for) views without the
/// resource's permission, of typed depth, and in a format neither of the
/// resource's family nor among the formats it was made castable to
/// (`castable`, `resource::castable`). A view of a typed texture in another
/// format of its family takes the texture's format unless it is castable.
/// shortcut: such a view (sRGB of UNORM, say, on a texture the host made
/// without castable formats) reads without its conversion.
/// A view in the title's own format (`title`, as the host has formats) of a
/// texture made in that format's stand-in takes the stand-in, castable to
/// the title's format or not: the bytes there are the stand-in's.
fn fits(
    texture: &ID3D12Resource,
    castable: &[u32],
    title: u32,
    mut format: Option<&mut DXGI_FORMAT>,
    unordered: bool,
) -> bool {
    use crate::resource::{DEPTH_FORMATS, family};
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let allowed = if unordered {
        d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0
    } else {
        d.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
    };
    let own = d.Format.0 as u32;
    if !allowed || DEPTH_FORMATS.iter().any(|&(typed, _)| typed == own) {
        once!(
            unordered,
            format = own,
            flags = d.Flags.0,
            "view the host does not allow"
        );
        return false;
    }
    // Every family has more than one format, its typeless one first.
    let typeless = family(own) == own && family(own + 1) == own;
    if let Some(format) = format.as_deref_mut()
        && unordered
        && let Some(&(_, linear)) = crate::resource::SRGB
            .iter()
            .find(|&&(s, _)| s == format.0 as u32)
    {
        format.0 = linear as i32;
    }
    let view = format.as_ref().map_or(0, |f| f.0 as u32);
    let cast = view != 0 && castable.contains(&view) && !reads_stand_in(own, title, view);
    // Every unordered view, not only a cast one: a typed unordered view in a
    // format the host cannot store to (B5G5R5A1_UNORM on NVIDIA) is an
    // invalid call, and the host removes the device for it (#1754).
    // shortcut: the view is null, so the title's writes to that texture are
    // lost; packed 16-bit formats need their own unordered path.
    if let Some(stored) = stored_format(own, view, typeless, cast, unordered)
        && !typed_store(stored)
    {
        once!(view, own, "an unordered view in a format the host cannot store");
        return false;
    }
    if view == 0 {
        return !typeless;
    }
    // A texture made in a stand-in format is viewed in it.
    let stand_in = crate::resource::written_format(view) == own;
    if family(view) != family(own) && !cast && !stand_in {
        once!(view, own, "view format of another family");
        return false;
    }
    if let Some(format) = format
        && !typeless
        && !cast
    {
        *format = d.Format;
    }
    true
}

/// A title texture's own format as the host has formats (0 for none).
fn host_title_format(resource: crate::object::This) -> u32 {
    crate::resource::title_format(resource).map_or(0, crate::resource::pc_format)
}

/// Whether a view in `view` of a host texture of `own`, made for a title
/// texture of format `title`, asks for the title's format where the host
/// texture holds its stand-in ([`crate::resource::written_format`]).
fn reads_stand_in(own: u32, title: u32, view: u32) -> bool {
    view == title && view != own && crate::resource::written_format(view) == own
}

/// The format a texture view of `own` (`typeless`: a family's first format)
/// asked in `view` ends up in: the view's when the texture is typeless or
/// the view is castable to, else the texture's own. Pure, for testing.
fn viewed_format(own: u32, view: u32, typeless: bool, cast: bool) -> u32 {
    if view != 0 && (typeless || cast) { view } else { own }
}

/// The format the host must store to through typed unordered views for an
/// `unordered` view of `own` asked in `view` (0: none, the texture's own)
/// to be made: none for a shader view, or a typeless texture viewed in no
/// format (refused anyway). Pure, for testing.
fn stored_format(own: u32, view: u32, typeless: bool, cast: bool, unordered: bool) -> Option<u32> {
    (unordered && (view != 0 || !typeless)).then(|| viewed_format(own, view, typeless, cast))
}

/// Whether a view without a description of `resource` (a title texture)
/// may take its host texture's defaults: not when the host texture has
/// another format than the title's (typeless, or shared with a title
/// texture of another format of the same memory).
/// shortcut: such views are null; spell the description out (dimension,
/// mips) if the title makes them.
fn default_view(resource: crate::object::This) -> bool {
    let other = crate::resource::view_format(resource);
    if other.is_some() {
        once!(format = other, "a view without a description of a texture whose host texture has another format");
    }
    other.is_none()
}

/// Whether the host stores to typed unordered views of `format`.
fn typed_store(format: u32) -> bool {
    static KNOWN: Mutex<Vec<(u32, bool)>> = Mutex::new(Vec::new());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, ok)) = known.iter().find(|(f, _)| *f == format) {
        return ok;
    }
    // A failed query counts as no support.
    let ok = host()
        .and_then(|h| crate::caps::per_resource::format_support(&h.device, DXGI_FORMAT(format as i32)))
        .is_some_and(|s| s.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0 != 0);
    known.push((format, ok));
    ok
}

/// Makes the host descriptor for `view` at `at` (in any host view heap):
/// the host resource it views, if it can.
pub(crate) fn make_view(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    make(view, at).flatten().map(|k| k.0)
}

/// Makes the host descriptor for `view` at `at`: the host resource it
/// views, or `None` if it cannot.
fn make(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<Kept> {
    let host = host()?;
    let device = &host.device;
    match view {
        &View::Constant(address, size) => {
            // Constant buffers in the title's slots, through the heap itself
            // or a table, are read as raw buffers by translated shaders
            // (`victory_shader::emit`, "Constant buffers in the heap"): the
            // console needs 16-byte alignment, a host constant buffer view
            // 256, which most of the title's do not have on the host.
            let shadow = crate::shadow::find(address, u64::from(size))?;
            let bytes = u64::from(size).min(shadow.left(address));
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        NumElements: (bytes / 4) as u32,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        ..Default::default()
                    },
                },
            };
            buffer_srv(address, bytes, desc, at)
        }
        View::Shader(resource, desc) => {
            let resource = *resource as crate::object::This;
            if let Some(copy) = crate::resource::host_copy(resource) {
                let texture = copy.texture();
                let mut desc = desc.as_ref().map(srv_desc);
                if desc.is_none() && !default_view(resource) {
                    return None;
                }
                let title = host_title_format(resource);
                if !fits(texture, copy.castable(), title, desc.as_mut().map(|d| &mut d.Format), false) {
                    return None;
                }
                // SAFETY: a live texture and a slot of our heap.
                unsafe {
                    device.CreateShaderResourceView(
                        texture,
                        desc.as_ref().map(std::ptr::from_ref),
                        at,
                    )
                };
                Some(Some((texture.clone(), None)))
            } else if let (Some((data, len)), Some(desc)) =
                (crate::resource::buffer_bytes(resource), desc)
            {
                buffer_srv(data as u64, len, srv_desc(desc), at)
            } else {
                None
            }
        }
        View::Unordered(resource, _counter, desc) => {
            let resource = *resource as crate::object::This;
            let Some(copy) = crate::resource::host_copy(resource) else {
                return match (crate::resource::buffer_bytes(resource), desc) {
                    (Some((data, len)), Some(desc)) => {
                        buffer_uav(data as u64, len, uav_desc(desc), at)
                    }
                    _ => None,
                };
            };
            let texture = copy.texture();
            // A depth texture's unordered views write its twin.
            // SAFETY: a live resource.
            if unsafe { texture.GetDesc() }.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0 != 0 {
                return crate::twin::uav(resource, &copy, desc.as_ref(), at)
                    .map(|twin| Some((twin, None)));
            }
            let mut desc = desc.as_ref().map(uav_desc);
            if desc.is_none() && !default_view(resource) {
                return None;
            }
            let title = host_title_format(resource);
            if !fits(texture, copy.castable(), title, desc.as_mut().map(|d| &mut d.Format), true) {
                return None;
            }
            // SAFETY: a live texture and a slot of our heap.
            unsafe {
                device.CreateUnorderedAccessView(
                    texture,
                    None::<&ID3D12Resource>,
                    desc.as_ref().map(std::ptr::from_ref),
                    at,
                )
            };
            Some(Some((texture.clone(), None)))
        }
        View::Sampler(words) => {
            // SAFETY: 13 words in the host's layout.
            let desc = unsafe {
                std::ptr::from_ref(words)
                    .cast::<D3D12_SAMPLER_DESC>()
                    .read_unaligned()
            };
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(None)
        }
        View::ConsoleSampler(words) => {
            let desc = crate::sampler::console(words);
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(None)
        }
        View::Placed(unordered, resource, desc) => {
            if let Some(view) = placed_texture(view) {
                return make(&view, at);
            }
            const BUFFER: u32 = 1;
            if resource[0] != BUFFER {
                // shortcut: unordered access to a texture the title placed
                // itself is not mirrored; give it a resource as shader
                // views of such textures get when a dispatch writes one.
                once!(dimension = resource[0], "placed unordered texture view not mirrored");
                return None;
            }
            // The resource description's width, after the alignment.
            let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let words: &[u32; 10] = desc[..10].try_into().unwrap_or(&[0; 10]);
            if *unordered {
                buffer_uav(address, len, uav_desc(words), at)
            } else {
                buffer_srv(address, len, srv_desc(words), at)
            }
        }
    }
}

/// Whether `view` is a view of a texture the title placed in memory itself.
fn is_placed_texture(view: &View) -> bool {
    matches!(view, View::Placed(_, resource, _) if resource[0] != 1)
}

/// Whether a view's slot holds a host texture the heap keeps resident while
/// it views it (`crate::bindless`): a placed texture's, or a shader view of
/// a title resource with a host texture.
fn holds_texture(view: &View) -> bool {
    is_placed_texture(view)
        || matches!(view, View::Shader(r, _) if crate::resource::has_host_texture(*r as crate::object::This))
}

/// A shader view of a texture the title placed in memory itself, as a view
/// of the resource made for that memory (on first use).
pub(crate) fn placed_texture(view: &View) -> Option<View> {
    const BUFFER: u32 = 1;
    let View::Placed(false, resource, desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let texture = crate::resource::texture_at(address, resource)?;
    Some(View::Shader(texture as usize, desc[..10].try_into().ok()))
}

/// A null view of the kind `view` is, for a slot whose view the host
/// cannot make: unordered access (to a buffer or a 2D texture) or a shader
/// view. Writes to it are dropped, reads give zeros.
fn null_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    // Unordered views: whether a buffer, and the title's view dimension.
    let (buffer, dimension) = match view {
        View::Unordered(r, _, desc) => (
            is_buffer(r) || desc.is_some_and(|d| d[1] == 1),
            desc.map(|d| d[1]),
        ),
        View::Placed(true, resource, desc) => (resource[0] == 1, Some(desc[1])),
        // Shader views of buffers read nothing through a null buffer view:
        // a null 2D view where the shader expects a buffer is a mismatch
        // the hardware does not survive in general (GPU-based validation
        // reports it).
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => {
            return null_buffer_view(at);
        }
        View::Placed(false, resource, _) if resource[0] == 1 => return null_buffer_view(at),
        // Textures: a null view of the title's dimension (1D, arrays, 3D,
        // cubes), not always 2D.
        View::Shader(_, Some(desc)) => return null_like(desc, at),
        View::Placed(false, _, desc) => {
            return null_like(desc[..10].try_into().unwrap_or(&[0; 10]), at);
        }
        // Read as raw buffers, as made (`make`).
        View::Constant(..) => return null_buffer_view(at),
        _ => return null_view(at),
    };
    let desc = if buffer {
        D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            ..Default::default()
        }
    } else {
        null_uav_desc(dimension)
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
}

/// A null texture UAV of the title's view dimension (1D, 1D or 2D arrays,
/// 3D), 2D if it names none: a 2D null view where the shader writes a 3D
/// texture is a mismatch GPU-based validation reports (a 3D compute write
/// in the world).
fn null_uav_desc(dimension: Option<u32>) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    match dimension.map(|d| D3D12_UAV_DIMENSION(d as i32)) {
        Some(D3D12_UAV_DIMENSION_TEXTURE1D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D;
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
            desc.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            desc.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE3D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
            desc.Anonymous.Texture3D = D3D12_TEX3D_UAV {
                WSize: u32::MAX,
                ..Default::default()
            };
        }
        _ => {}
    }
    desc
}

/// A buffer view that reads zeros (raw, as translated shaders mostly read
/// buffers).
fn null_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                NumElements: 1,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A texture view that reads zeros with the dimension (and mip and array
/// counts) of the title's description `words`; 2D if it names none.
fn null_like(words: &[u32; 10], at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    const TEXTURES: std::ops::RangeInclusive<u32> = 2..=10;
    if !TEXTURES.contains(&words[1]) {
        return null_view(at);
    }
    let Some(host) = host() else { return };
    // One mip, one slice or cube, plane 0: fields a null view still checks.
    let mut w = [0u32; 10];
    w[1] = words[1];
    match words[1] {
        6 => {}
        7 => w[5] = 1,
        3 | 5 | 10 => (w[5], w[7]) = (1, 1),
        _ => w[5] = 1,
    }
    let mut desc = srv_desc(&w);
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A view that reads zeros, for slots whose view the host cannot make.
/// shortcut: slots with no view at all (kind unknown) get this null 2D
/// view; null buffer views there did not stop the world's low-address
/// page faults in a world run, so they are not the cause.
fn null_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An acceleration structure view (no resource) gives its location as
    /// the slot's view address, as programs that walk it read it.
    #[test]
    fn an_acceleration_structure_view_gives_its_location() {
        let mut desc = [0u32; 10];
        desc[1] = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
        (desc[4], desc[5]) = (0x8765_4300, 0x12);
        let mut out = [0xffff_ffffu32; 4];
        let data = out.as_mut_ptr() as usize;
        write_address(data, 1, Some(&View::Shader(0, Some(desc))));
        assert_eq!(out, [0xffff_ffff, 0xffff_ffff, 0x8765_4300, 0x12]);
        // Another kind of view of no resource has no address.
        desc[1] = D3D12_SRV_DIMENSION_TEXTURE2D.0 as u32;
        write_address(data, 0, Some(&View::Shader(0, Some(desc))));
        assert_eq!(out[..2], [0, 0]);
    }

    /// While a slot is made, its view and its bindless entry share one
    /// copy lookup; outside that, nothing is kept.
    #[test]
    fn a_slot_asks_for_its_copy_once() {
        if host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let p = crate::watch::tests::pool(1) as u64;
        let found = Found::new().expect("kept by default");
        let a = for_view(p + 64, 256, 16).expect("a copy");
        FOUND.with(|f| assert_eq!(f.borrow().as_ref().and_then(|m| m.0), Some((p + 64, 256, 16))));
        let b = for_view(p + 64, 256, 16).expect("a copy");
        assert!(std::sync::Arc::ptr_eq(&a.0, &b.0));
        drop(found);
        FOUND.with(|f| assert!(f.borrow().is_none(), "kept only while a slot is made"));
        assert!(for_view(p + 64, 256, 16).is_some());
        FOUND.with(|f| assert!(f.borrow().is_none()));
        drop((a, b));
        crate::watch::tests::free(p as usize);
    }

    std::thread_local! {
        /// Slots `HostHeap::mirror` made (again) on this thread.
        pub(super) static MADE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    /// Records a placed texture view `n` (its description word 1) at `handle`.
    fn place(handle: u64, n: u32) {
        let mut resource = [0u32; 14];
        resource[0] = 2;
        let mut desc = [0u32; 16];
        desc[1] = n;
        super::super::record(handle, View::Placed(false, resource, desc));
    }

    /// Give-back takes slots holding any host texture: a placed texture's
    /// view (shader or unordered) and a shader view of a title resource with
    /// one; never a placed buffer's, nor a view of a resource without one.
    #[test]
    fn slots_holding_a_host_texture_are_the_ones_give_back_takes() {
        let mut texture = [0u32; 14];
        texture[0] = 4;
        let mut buffer = [0u32; 14];
        buffer[0] = 1;
        assert!(holds_texture(&View::Placed(false, texture, [0; 16])));
        assert!(holds_texture(&View::Placed(true, texture, [0; 16])));
        assert!(!holds_texture(&View::Placed(false, buffer, [0; 16])));
        assert!(!holds_texture(&View::Shader(0, None)), "no resource");
        if host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        use crate::resource::tests::{committed, texture as desc};
        let made = committed(&desc(64, 64, 28, 1), 0);
        assert!(holds_texture(&View::Shader(made as usize, None)), "a title texture with a host one");
        let buffer = committed(&crate::resource::tests::buffer(4096), 0);
        assert!(!holds_texture(&View::Shader(buffer as usize, None)), "a buffer has none");
        assert_eq!(crate::object::release(made), 0);
        assert_eq!(crate::object::release(buffer), 0);
    }

    /// A slot made with a placed texture's view that shaders did not read
    /// for `UNREAD_FRAMES` is given back: null, waiting in the queue again,
    /// no longer viewed; one a shader read lately stays, and so does one a
    /// table ever read (a list may run again).
    #[test]
    fn unread_placed_slots_are_given_back_unless_a_table_read_them() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let mut slots = vec![[0u32; 8]; 4];
        let base = slots.as_mut_ptr() as u64;
        let handle = |i: u32| base + u64::from(i) * 32;
        let frame = crate::frame::current() + 1000;
        for i in 1..4 {
            place(handle(i), 4);
        }
        heap.sync(0, 4, handle);
        {
            // As if made (these views have no memory: none is): slot 1 read
            // by nothing, slot 2 by a table, slot 3 by a shader lately.
            let mut m = heap.made.lock().unwrap();
            for i in 1..4u32 {
                m.postponed[i as usize] = false;
                m.queue.remove(&i);
                m.textures_made.insert(i, handle(i));
            }
            // Slot 2 read by a table long ago.
            heap.tabled[2].store((frame as u32).wrapping_sub(UNREAD_FRAMES * 4), Relaxed);
            m.read_at[3] = (frame as u32).wrapping_sub(UNREAD_FRAMES / 2);
        }
        heap.give_back_unread(frame);
        let m = heap.made.lock().unwrap();
        assert!(m.postponed[1] && m.queue.get(&1).is_some_and(|w| w.due == u64::MAX && !w.read), "slot 1 given back");
        assert!(!m.textures_made.contains_key(&1));
        for i in [2, 3] {
            assert!(!m.postponed[i as usize] && m.textures_made.contains_key(&i), "slot {i} kept");
        }
    }

    /// A postponed slot waits in the queue and is tried once a frame by
    /// `serve_textures` (as a draw would make it), not twice in a frame; one
    /// the host cannot make waits `RETRY_FRAMES` again; a slot a draw read
    /// through a table waits `TABLED_GRACE` frames when written again; the
    /// newest write is tried first. These views have no memory, so none is
    /// made: `bindless`'s `placed_textures_picked_by_index_are_read` reads a
    /// made one.
    #[test]
    fn the_queue_makes_postponed_slots_for_shaders() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let mut slots = vec![[0u32; 8]; 4];
        let base = slots.as_mut_ptr() as u64;
        let handle = |i: u32| base + u64::from(i) * 32;
        let made = || MADE.with(std::cell::Cell::get);
        let frame = crate::frame::current();
        let postponed = |i: usize| heap.made.lock().unwrap().postponed[i];
        heap.without_read_marks();

        place(handle(1), 4);
        heap.sync(0, 4, handle);
        assert!(postponed(1));
        assert_eq!(heap.queued(), 1);
        let before = made();
        assert_eq!(heap.serve_textures(frame), 1);
        assert_eq!(made() - before, 1, "tried by the queue");
        assert!(postponed(1), "not made: it waits again");
        assert_eq!(heap.made.lock().unwrap().queue[&1].due, frame + RETRY_FRAMES);
        assert_eq!(heap.tabled[1].load(Relaxed), 0, "the queue is not a table read");

        // Once a frame: a slot written after the frame's pass waits.
        place(handle(2), 4);
        heap.sync(0, 4, handle);
        assert_eq!(heap.serve_textures(frame), 0);
        assert_eq!(heap.queued(), 2);
        assert_eq!(heap.serve_textures(frame + 1), 1, "slot 2; slot 1 not due again yet");

        // A table's slot written again waits for the draw that reads it.
        heap.mirror(3, handle(3), true);
        place(handle(3), 5);
        heap.sync(0, 4, handle);
        assert!(postponed(3));
        let due = heap.made.lock().unwrap().queue[&3].due;
        assert_eq!(due, frame + TABLED_GRACE);
        assert_eq!(heap.serve_textures(frame + 2), 0, "not due yet");
        // Newest first: slot 1 written after slot 3.
        place(handle(1), 6);
        heap.sync(0, 4, handle);
        let order = {
            let m = heap.made.lock().unwrap();
            (m.queue[&1].write, m.queue[&3].write)
        };
        assert!(order.0 > order.1);
        assert_eq!(heap.serve_textures(frame + TABLED_GRACE), 2, "slots 1 and 3");
        assert_eq!(heap.queued(), 3, "all wait again, none made");
    }

    /// A slot holding a view of a texture the title placed is left null for
    /// draws to make; syncing its page again with the record unchanged makes
    /// nothing (it made a null view each time, tens of ms per world frame),
    /// a draw makes it, and a new record is made again.
    #[test]
    fn unchanged_slots_are_not_made_again_by_a_sync() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let mut slots = vec![[0u32; 8]; 4];
        let base = slots.as_mut_ptr() as u64;
        let handle = |i: u32| base + u64::from(i) * 32;
        let made = || MADE.with(std::cell::Cell::get);
        // A 2D texture (not a buffer) placed by the title at an address
        // where none is: made as a null view when a draw reads it.
        let mut resource = [0u32; 14];
        resource[0] = 2;
        let mut desc = [0u32; 16];
        desc[1] = 4;
        super::super::record(handle(1), View::Placed(false, resource, desc));
        let before = made();
        heap.sync(0, 4, handle);
        assert_eq!(made() - before, 1, "made (left for draws) once");
        assert!(heap.made.lock().unwrap().postponed[1]);
        heap.sync(0, 4, handle);
        heap.mirror(1, handle(1), false);
        assert_eq!(made() - before, 1, "unchanged: not made again");
        assert!(heap.mirror(1, handle(1), true).is_some());
        assert_eq!(made() - before, 2, "a draw makes it");
        assert!(!heap.made.lock().unwrap().postponed[1]);
        heap.mirror(1, handle(1), true);
        heap.sync(0, 4, handle);
        assert_eq!(made() - before, 2, "made for draws: not again");
        desc[1] = 5;
        super::super::record(handle(1), View::Placed(false, resource, desc));
        heap.sync(0, 4, handle);
        assert_eq!(made() - before, 3, "a new record is made");
        // The title clears the slot: no view, made null once.
        slots[1] = [0; 8];
        heap.sync(0, 4, handle);
        assert_eq!(heap.made.lock().unwrap().keys[1], 0);
        // SAFETY: a plain device query.
        assert!(unsafe { host().unwrap().device.GetDeviceRemovedReason() }.is_ok());
    }

    /// A view of memory whose host copy does not put it on a multiple of its
    /// element is made all the same, on the copy draws bring up to date, and
    /// that copy holds the memory it views.
    #[test]
    fn views_start_on_an_element_of_a_host_copy() {
        if host().is_none() {
            return; // no host GPU
        }
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let memory = crate::watch::tests::owned_window(1024);
        let at = (memory as u64).next_multiple_of(32);
        for (address, element) in [(at, 32), (at + 16, 32), (at + 20, 48), (at + 4, 12)] {
            // Four elements from the second on, of a buffer of sixteen.
            let mut resource = [0u32; 14];
            (resource[0], resource[4]) = (1, 16 * element);
            let mut desc = [0u32; 16];
            (desc[1], desc[2]) = (1, 0x1688);
            (desc[4], desc[6], desc[7]) = (1, 4, element);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            let view = View::Placed(false, resource, desc);
            let (start, len, align) = buffer_view(&view).unwrap();
            let size = u64::from(element);
            assert_eq!((start, len, align), (address + size, 4 * size, RAW_ALIGNMENT));
            let (shadow, _) = crate::shadow::for_view(start, len, align).unwrap();
            assert!(shadow.offset(start).is_multiple_of(align));
            let (drawn, ..) = view_copy(&view).unwrap();
            assert!(std::sync::Arc::ptr_eq(&shadow, &drawn));
            assert_eq!(shadow.update(start as usize, len as usize), len as usize);
            let mut data = std::ptr::null_mut();
            // SAFETY: a mappable buffer, the range inside it and the memory.
            unsafe {
                shadow.buffer.Map(0, None, Some(&mut data)).unwrap();
                let bytes = |p: *const u8| std::slice::from_raw_parts(p, len as usize);
                let copy = data.cast::<u8>().add(shadow.offset(start) as usize);
                assert_eq!(bytes(copy), bytes(start as *const u8));
            }
            assert!(make(&view, heap.cpu(0)).is_some());
        }
        // SAFETY: a plain device query.
        assert!(unsafe { host().unwrap().device.GetDeviceRemovedReason() }.is_ok());
    }

    /// The world's 16-byte view of 0 elements removed the device.
    #[test]
    fn empty_and_overlong_buffer_views_are_refused() {
        assert!(within(64, 0, 4, 16));
        assert!(within(64, 3, 1, 16));
        assert!(!within(64, 0, 0, 16));
        assert!(!within(64, 3, 2, 16));
        assert!(!within(64, u64::MAX, 1, 16));
    }

    /// A copy of a single view, placed on a 64 KiB heap block, takes views
    /// as far as its length rounded up to 256 (as a buffer of its own did),
    /// not into the rest of the block, where an older copy's bytes are.
    #[test]
    fn views_past_a_placed_copy_are_refused() {
        let _placing = crate::shadow::tests::PLACING.lock().unwrap_or_else(|e| e.into_inner());
        let p = crate::watch::tests::pool(1);
        crate::shadow::register(p, p as u64, crate::watch::PAGE as u64);
        let Some((copy, true)) = crate::shadow::for_view(p as u64 + 4, 3000, 16) else {
            crate::shadow::unregister(p, p as u64);
            eprintln!("skipped: no host GPU");
            return;
        };
        assert!(in_buffer(&copy, 0, 3072 / 4, 4), "its length rounded up to 256");
        assert!(!in_buffer(&copy, 0, 3072 / 4 + 1, 4), "past it");
        assert!(!in_buffer(&copy, 1, 3072 / 4, 4), "past it");
        drop(copy);
        crate::shadow::unregister(p, p as u64);
    }

    /// An unordered view is checked in the format it is made in: the view's
    /// own on a typeless or castable texture, the texture's otherwise (a
    /// B5G5R5A1 texture viewed as B5G5R5A1 is checked as B5G5R5A1, #1754).
    #[test]
    fn unordered_views_are_checked_in_the_format_they_are_made_in() {
        const B5G5R5A1: u32 = 86;
        const R16_TYPELESS: u32 = 53;
        const R16_UINT: u32 = 57;
        assert_eq!(viewed_format(B5G5R5A1, B5G5R5A1, false, false), B5G5R5A1);
        assert_eq!(viewed_format(B5G5R5A1, 0, false, false), B5G5R5A1);
        assert_eq!(viewed_format(R16_TYPELESS, R16_UINT, true, false), R16_UINT);
        assert_eq!(viewed_format(R16_UINT, B5G5R5A1, false, true), B5G5R5A1);
        assert_eq!(viewed_format(R16_UINT, 56, false, false), R16_UINT);
    }

    /// An unordered view in no format (no description, or UNKNOWN) of a
    /// typed texture is made in the texture's format, so that format is
    /// checked too: a B5G5R5A1 texture so viewed was let through (#1754).
    #[test]
    fn unordered_views_in_no_format_check_the_textures() {
        const B5G5R5A1: u32 = 86;
        const R16_TYPELESS: u32 = 53;
        const R16_UINT: u32 = 57;
        assert_eq!(stored_format(B5G5R5A1, 0, false, false, true), Some(B5G5R5A1));
        assert_eq!(stored_format(B5G5R5A1, B5G5R5A1, false, false, true), Some(B5G5R5A1));
        assert_eq!(stored_format(R16_TYPELESS, R16_UINT, true, false, true), Some(R16_UINT));
        assert_eq!(stored_format(R16_TYPELESS, 0, true, false, true), None);
        assert_eq!(stored_format(B5G5R5A1, 0, false, false, false), None);
    }

    /// A null texture UAV keeps the title's dimension (3D for the world's
    /// wind field), and is 2D when the title names none.
    #[test]
    fn null_uavs_keep_the_titles_dimension() {
        let d = null_uav_desc(Some(8));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE3D);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture3D.WSize }, u32::MAX);
        let d = null_uav_desc(Some(5));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE2DARRAY);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture2DArray.ArraySize }, 1);
        let dimension = |d| null_uav_desc(d).ViewDimension;
        assert_eq!(dimension(Some(2)), D3D12_UAV_DIMENSION_TEXTURE1D);
        assert_eq!(dimension(Some(4)), D3D12_UAV_DIMENSION_TEXTURE2D);
        assert_eq!(dimension(None), D3D12_UAV_DIMENSION_TEXTURE2D);
        // Multisampled UAVs need a cap; they stay 2D.
        assert_eq!(dimension(Some(6)), D3D12_UAV_DIMENSION_TEXTURE2D);
    }

    /// A null 3D UAV made on the real device leaves it alive.
    #[test]
    fn null_3d_uav_is_accepted_by_the_device() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let view = View::Unordered(0, 0, Some([28, 8, 0, 0, 0, 0, 0, 0, 0, 0]));
        null_for(&view, heap.cpu(0));
        // SAFETY: a plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// Dynamic slots stay taken until given back, and runs do not wrap.
    #[test]
    fn title_slots_past_a_capped_heap_take_pool_slots() {
        use victory_shader::emit::VIEW_TABLE_HEADER;
        // A title heap of 140,000 slots, a host that takes the title's first 4.
        let limit = MIN_DYNAMIC + REMAP_SLOTS + LIST_SLOTS + NULL_VIEWS + 4;
        let Some(heap) = HostHeap::with_limit(false, 140_000, Some(limit)) else {
            return; // no host GPU
        };
        assert_eq!((heap.count, heap.title_count, heap.total), (4, 140_000, limit));
        let (_, table) = heap.strides.as_ref().unwrap();
        // SAFETY: dwords of the mapped table: the header, a stride per
        // slot, a remap entry per title slot from 4 on.
        let word = |k: u32| unsafe { (*table as *const u32).add(k as usize).read_volatile() };
        let remap = |title: u32| word(VIEW_TABLE_HEADER + limit + title - 4);
        assert_eq!((word(2), word(3)), (4, 139_996), "title slots 4 on remapped");
        assert!((4..12).all(|t| remap(t) == limit - 1), "all null at first");
        // The title's heap, and a buffer view recorded at its slot 9.
        let mut slots = vec![[0u32; 8]; 12];
        let handle = |slots: &mut [[u32; 8]], i: usize| slots[i].as_mut_ptr() as u64;
        let memory = crate::watch::tests::owned_window(1024);
        let at = (memory as u64).next_multiple_of(32);
        let mut resource = [0u32; 14];
        (resource[0], resource[4]) = (1, 16 * 32);
        let mut desc = [0u32; 16];
        (desc[1], desc[2]) = (1, 0x1688);
        (desc[4], desc[6], desc[7]) = (1, 4, 32);
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        super::super::record(handle(&mut slots, 9), View::Placed(false, resource, desc));
        assert!(heap.mirror(9, handle(&mut slots, 9), false).is_some());
        let slot = remap(9);
        assert_eq!(slot, heap.count + heap.dynamic - 1, "a dynamic slot, from the top");
        assert!(heap.kept.lock().unwrap()[slot as usize].is_some(), "made there");
        assert_eq!(word(VIEW_TABLE_HEADER + slot), 32, "its stride (32-byte elements)");
        // The title rewrites slot 9 with no view: the pool slot goes back.
        slots[9] = [0; 8];
        assert!(heap.mirror(9, handle(&mut slots, 9), false).is_none());
        assert_eq!(remap(9), limit - 1, "null again");
        assert!(heap.retired.lock().unwrap().iter().any(|&(_, s)| s == slot), "given back");
        super::super::record(handle(&mut slots, 11), View::Placed(false, resource, desc));
        assert!(heap.mirror(11, handle(&mut slots, 11), false).is_some());
        assert_ne!(remap(11), limit - 1, "taken");
        assert_ne!(remap(11), slot, "not the one given back while GPU work may still read it");
    }

    /// A pool slot given back is taken again only after GPU work running
    /// then has run (a running shader may still read it by index).
    #[test]
    fn pool_slots_given_back_wait_for_the_work_in_flight() {
        let Some(heap) = capped() else {
            return; // no host GPU
        };
        let slot = heap.take(1, true).unwrap();
        let quiet = crate::host::quiet_points();
        heap.retired.lock().unwrap().push((quiet, slot));
        assert!(heap.take(1, false).is_some());
        // Other tests' submissions make quiet points of their own.
        let taken = heap.next.lock().unwrap().1[(slot - heap.count) as usize];
        assert!(taken || crate::host::quiet_points() != quiet, "still taken");
        crate::host::quiet_point();
        assert!(heap.take(1, false).is_some());
        assert!(!heap.next.lock().unwrap().1[(slot - heap.count) as usize], "given back after");
    }

    /// The search from the top goes on down from where it ended, wraps to
    /// the top, finds runs crossing where it starts, and no run across the
    /// range's ends.
    #[test]
    fn the_search_from_the_top_wraps_and_finds_runs_across_its_start() {
        let Some(heap) = capped() else {
            return; // no host GPU
        };
        let (c, end) = (heap.count, heap.dynamic);
        assert_eq!(heap.take(end, false), Some(c), "all taken");
        heap.release(c, 1);
        heap.release(c + end - 1, 1);
        assert_eq!(heap.take(2, true), None, "no run across the ends");
        assert_eq!(heap.take(1, true), Some(c + end - 1), "from the top");
        assert_eq!(heap.take(1, true), Some(c), "on down");
        heap.release(c + 10, 2);
        heap.next.lock().unwrap().2 = 10;
        assert_eq!(heap.take(2, true), Some(c + 10), "a run across where it starts");
        heap.release(c + 20, 1);
        assert_eq!(heap.take(1, true), Some(c + 20), "wrapped to the top and down again");
    }

    /// Title slots past a capped heap's own that draws read through tables
    /// (made afresh in the lists' slots) give their pool slots back and take
    /// none when written again; the lists have the pool's room. The title
    /// rewrites thousands of such slots a frame: made in the pool when
    /// written, they took all of it, and lists had 65,536 slots in all.
    #[test]
    fn title_slots_read_through_tables_take_no_pool_slots() {
        use victory_shader::emit::VIEW_TABLE_HEADER;
        let Some(heap) = capped() else {
            return; // no host GPU
        };
        let (_, table) = heap.strides.as_ref().unwrap();
        // SAFETY: remap entries of the mapped table, one per title slot from 4 on.
        let remap = |title: u32| unsafe {
            (*table as *const u32).add((VIEW_TABLE_HEADER + heap.total + title - 4) as usize).read_volatile()
        };
        let null = heap.total - 1;
        let mut slots = vec![[0u32; 8]; 12];
        let handle = |slots: &mut [[u32; 8]], i: usize| slots[i].as_mut_ptr() as u64;
        let memory = crate::watch::tests::owned_window(1024);
        let at = (memory as u64).next_multiple_of(32);
        let mut resource = [0u32; 14];
        (resource[0], resource[4]) = (1, 16 * 32);
        let mut desc = [0u32; 16];
        (desc[1], desc[2]) = (1, 0x1688);
        (desc[4], desc[6], desc[7]) = (1, 4, 32);
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        super::super::record(handle(&mut slots, 9), View::Placed(false, resource, desc));
        assert!(heap.mirror(9, handle(&mut slots, 9), false).is_some());
        let slot = remap(9);
        assert_ne!(slot, null, "written before any table read it: a pool slot");
        // A draw reads title slots 8 to 11 through a table.
        heap.tabled(8, 4);
        assert_eq!(remap(9), null, "given back");
        assert!(heap.retired.lock().unwrap().iter().any(|&(_, s)| s == slot));
        // Written again (another view): still none.
        desc[6] = 2;
        super::super::record(handle(&mut slots, 9), View::Placed(false, resource, desc));
        assert!(heap.mirror(9, handle(&mut slots, 9), false).is_some());
        assert_eq!(remap(9), null, "a table's slot takes no pool slot");
        // A slot no table reads still takes one.
        super::super::record(handle(&mut slots, 11), View::Placed(false, resource, desc));
        heap.mirror(11, handle(&mut slots, 11), false);
        assert_eq!(remap(11), null, "11 was in the table too");
        super::super::record(handle(&mut slots, 7), View::Placed(false, resource, desc));
        heap.mirror(7, handle(&mut slots, 7), false);
        assert_ne!(remap(7), null);
        // Lists have the pool's free room too.
        assert_eq!(heap.dynamic, MIN_DYNAMIC + REMAP_SLOTS + LIST_SLOTS);
        assert!(heap.dynamic(MIN_DYNAMIC + REMAP_SLOTS / 2).is_some());
    }

    /// A heap the host caps after the title's first 4 slots: the smaller
    /// dynamic range with the pool's room, no pair slots.
    fn capped() -> Option<HostHeap> {
        HostHeap::with_limit(false, 140_000, Some(MIN_DYNAMIC + REMAP_SLOTS + LIST_SLOTS + NULL_VIEWS + 4))
    }

    /// A slot made in full from a record is ready with that record's key
    /// (table reads then take no lock); a new record there, or none, is
    /// never answered from the old one.
    #[test]
    fn a_slot_is_ready_only_with_the_record_it_was_made_from() {
        let Some(heap) = HostHeap::with_limit(false, 16, None) else {
            return; // no host GPU
        };
        let mut slots = vec![[0u32; 8]; 4];
        let handle = |slots: &mut [[u32; 8]], i: usize| slots[i].as_mut_ptr() as u64;
        let key = |slots: &[[u32; 8]], i: usize| u64::from(slots[i][2]) << 32 | u64::from(slots[i][1]);
        let memory = crate::watch::tests::owned_window(1024);
        let at = (memory as u64).next_multiple_of(32);
        let (mut resource, mut desc) = ([0u32; 14], [0u32; 16]);
        (resource[0], resource[4]) = (1, 16 * 32);
        (desc[1], desc[2]) = (1, 0x1688);
        (desc[4], desc[6], desc[7]) = (1, 4, 32);
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        super::super::record(handle(&mut slots, 2), View::Placed(false, resource, desc));
        let first = heap.mirror(2, handle(&mut slots, 2), true).expect("a view");
        assert_eq!(heap.ready[2].load(Relaxed), key(&slots, 2), "ready once made");
        assert!(heap.mirror(2, handle(&mut slots, 2), true).is_some_and(|v| v == first), "read again: the same view");
        // The title writes another view there: made from it, ready with it.
        (desc[4], desc[6]) = (2, 8);
        super::super::record(handle(&mut slots, 2), View::Placed(false, resource, desc));
        let second = heap.mirror(2, handle(&mut slots, 2), true).expect("a view");
        assert!(second != first, "the new record's view");
        assert_eq!(heap.ready[2].load(Relaxed), key(&slots, 2), "ready with the new record");
        // No view there any more: nothing read; read again, nothing to undo.
        slots[2] = [0; 8];
        assert!(heap.mirror(2, handle(&mut slots, 2), true).is_none());
        assert_eq!(heap.ready[2].load(Relaxed), EMPTY);
        assert!(heap.mirror(2, handle(&mut slots, 2), true).is_none());
        // A view written there again is made, not taken for the empty slot.
        super::super::record(handle(&mut slots, 2), View::Placed(false, resource, desc));
        assert!(heap.mirror(2, handle(&mut slots, 2), true).is_some());
        assert_eq!(heap.ready[2].load(Relaxed), key(&slots, 2));
    }

    /// A capped heap's host-copy view pairs, held for a copy's life, come
    /// from the dynamic range's top end, apart from the lists' slots.
    #[test]
    fn pairs_of_a_capped_heap_come_from_the_top() {
        let Some(heap) = capped() else {
            return; // no host GPU
        };
        let top = heap.count + heap.dynamic;
        assert_eq!(heap.memory_views(), Some(top - MEMORY_VIEWS));
        assert_eq!(heap.memory_views(), Some(top - 4), "two slots each: a heap this full leaves lists few");
        assert_eq!(heap.dynamic(4), Some(heap.count), "lists' from the bottom");
        heap.free_memory_views(top - MEMORY_VIEWS);
        for slot in top - MEMORY_VIEWS..top {
            assert!(!heap.next.lock().unwrap().1[(slot - heap.count) as usize], "{slot} given back");
        }
        let next = heap.memory_views();
        assert_eq!(next, Some(top - 3 * MEMORY_VIEWS), "the search goes on down from where it ended");
    }

    /// The count of taken dynamic slots keeps up with the bitmap: takes,
    /// releases, and a pool slot given back once the GPU work in flight
    /// has run.
    #[test]
    fn the_taken_count_keeps_up_with_the_bitmap() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        let count = |heap: &HostHeap| {
            let guard = heap.next.lock().unwrap();
            (guard.3, guard.1.iter().filter(|&&t| t).count() as u32)
        };
        assert_eq!(count(&heap), (0, 0), "none at first");
        let first = heap.dynamic(10).unwrap();
        assert_eq!(count(&heap), (10, 10));
        let second = heap.dynamic(1).unwrap();
        heap.release(first, 10);
        assert_eq!(count(&heap), (1, 1), "{second} still taken");
        let quiet = crate::host::quiet_points();
        heap.retired.lock().unwrap().push((quiet, second));
        crate::host::quiet_point();
        assert_eq!(heap.take(heap.dynamic, false), Some(heap.count), "the retired slot free again: all fit");
        assert_eq!(count(&heap), (heap.dynamic, heap.dynamic), "its freeing counted");
        heap.release(heap.count, heap.dynamic);
        assert_eq!(count(&heap), (0, 0));
    }

    /// An uncapped heap (the host takes the larger dynamic range on top of
    /// every title slot) gives the full dynamic range, and host copies'
    /// view pairs come past it, not from it.
    #[test]
    fn an_uncapped_heap_gives_the_full_dynamic_range_and_pair_slots() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        if heap.dynamic != DYNAMIC {
            return; // a host that caps even this small a heap
        }
        assert_eq!(heap.total, heap.count + DYNAMIC + PAIR_SLOTS + NULL_VIEWS);
        assert_eq!(heap.pairs_end, heap.count + DYNAMIC + PAIR_SLOTS);
        let pair = heap.memory_views().unwrap();
        assert!(
            (heap.count + heap.dynamic..heap.pairs_end).contains(&pair),
            "past the dynamic slots, not in them"
        );
    }

    #[test]
    fn dynamic_slots_are_held_until_released() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        // Every index a translated shader can reach exists (clamped to the
        // view-stride table's limit, below `HEAP_SAMPLERS`).
        // SAFETY: plain queries of live heaps, and the mapped table.
        unsafe {
            let total = heap.heap.GetDesc().NumDescriptors;
            assert_eq!(total, heap.pairs_end + NULL_VIEWS);
            assert!(heap.pairs_end >= heap.count + heap.dynamic);
            let (_, table) = heap.strides.as_ref().unwrap();
            let header = |k| (*table as *const u32).add(k).read_volatile();
            assert_eq!((header(0), header(1)), (total - 1, total - 1), "limit and null SRV");
            // Not capped: indices from the heap's end on read the null SRV,
            // as the clamp makes them.
            let entry = header((victory_shader::emit::VIEW_TABLE_HEADER + total) as usize);
            assert_eq!((header(2), header(3), entry), (total, 1, total - 1), "nothing remapped");
            let samplers = HostHeap::new(true, 128).unwrap();
            assert!(samplers.heap.GetDesc().NumDescriptors >= victory_shader::emit::HEAP_SAMPLERS);
        }
        // A slot that stops viewing a resource leaves it alive until the GPU
        // work in flight has run (a read of a freed host texture otherwise).
        // SAFETY: a plain committed buffer; one reference taken and given back.
        unsafe {
            let host = host().unwrap();
            let mut buffer: Option<ID3D12Resource> = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .unwrap();
            let buffer = buffer.unwrap();
            let references = |b: &ID3D12Resource| {
                let raw = windows::core::Interface::as_raw(b);
                let unknown = &*(raw as *const *const windows::core::IUnknown_Vtbl);
                ((**unknown).AddRef)(raw);
                ((**unknown).Release)(raw)
            };
            let slot = heap.count + 2;
            heap.raw_view_at(slot, Some(&buffer), 0, 256, false);
            assert_eq!(references(&buffer), 2, "ours and the slot's");
            heap.make_null(slot);
            assert!(references(&buffer) >= 2, "the slot's, retired");
            crate::host::release_retired();
            assert_eq!(references(&buffer), 1, "ours");
        }
        let a = heap.dynamic(heap.dynamic - 100).unwrap();
        let b = heap.dynamic(60).unwrap();
        assert_eq!((a, b), (4, 4 + heap.dynamic - 100));
        // 40 left at the end: 50 do not fit until something is given back.
        assert_eq!(heap.dynamic(50), None);
        heap.release(a, 50);
        assert_eq!(heap.dynamic(50), Some(4));
        assert_eq!(heap.dynamic(40), Some(4 + heap.dynamic - 40));
    }

    #[test]
    fn dynamic_search_can_find_a_run_across_the_cursor() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("no host descriptor heap; skipped");
            return;
        };
        let first = heap.dynamic(1).unwrap();
        let left = heap.dynamic(2).unwrap();
        let right = heap.dynamic(2).unwrap();
        let rest = heap.dynamic(heap.dynamic - 5).unwrap();
        assert_eq!((first, left, right, rest), (4, 5, 7, 9));

        // Reallocating the left half puts the cursor back in the middle.
        heap.release(left, 2);
        assert_eq!(heap.dynamic(2), Some(left));
        heap.release(left, 2);
        heap.release(right, 2);
        assert_eq!(heap.dynamic(4), Some(left));
        assert_eq!(heap.dynamic(1), None);

        // A free slot at each physical end does not form a two-slot range.
        heap.release(first, 1);
        let last = first + heap.dynamic - 1;
        heap.release(last, 1);
        assert_eq!(heap.dynamic(2), None);
    }

    /// A slot made over memory the GPU uses in place, which the runtime then
    /// remaps (it lets the copy go first): made again before the next
    /// submission, over a copy of what the address shows now, not the
    /// section's old pages (a shader writing through the old one wrote
    /// memory mapped elsewhere since).
    #[test]
    fn a_slot_over_memory_remapped_is_made_again() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
            UnmapViewOfFile,
        };
        if host().is_none() {
            eprintln!("skipped: no host GPU");
            return;
        }
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        // A committed pagefile view, as the runtime maps physical pages.
        let len = 2usize << 20;
        // SAFETY: a pagefile section mapped once; the view keeps it.
        let at = unsafe {
            let section =
                CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            CloseHandle(section);
            assert_ne!(at, 0);
            at
        };
        let mut slots = vec![[0u32; 8]; 4];
        let base = slots.as_mut_ptr() as u64;
        let handle = |i: u32| base + u64::from(i) * 32;
        // Four 16-byte elements in the view.
        let address = (at + 0x1000) as u64;
        let mut resource = [0u32; 14];
        (resource[0], resource[4]) = (1, 64);
        let mut desc = [0u32; 16];
        (desc[1], desc[2]) = (1, 0x1688);
        (desc[4], desc[6], desc[7]) = (1, 4, 16);
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        crate::inplace::FORM.set(Some(crate::caps::ExistingHeaps::Part));
        super::super::record(handle(1), View::Placed(false, resource, desc));
        heap.sync(0, 4, handle);
        // The host resource the slot views, and the copy holding the view.
        let viewed = |heap: &HostHeap| heap.kept.lock().unwrap()[1].as_ref().map(|k| windows::core::Interface::as_raw(&k.0) as usize);
        let (copy, _) = crate::shadow::for_view(address + 16, 64, 16).expect("a copy");
        if !copy.in_place() {
            crate::inplace::FORM.set(None);
            eprintln!("skipped: the device does not open title memory in place");
            return;
        }
        assert_eq!(viewed(&heap), Some(windows::core::Interface::as_raw(&copy.buffer) as usize), "the slot views it");
        assert_eq!(heap.remake_let_go(handle), 0, "nothing let go yet");
        // The runtime is about to remap the view.
        crate::shadow::let_go(at as u64, len as u64);
        assert_eq!(heap.remake_let_go(handle), 1, "the slot over it is made again");
        let (now, _) = crate::shadow::for_view(address + 16, 64, 16).expect("a copy");
        crate::inplace::FORM.set(None);
        assert!(!std::sync::Arc::ptr_eq(&copy, &now) && !now.is_let_go());
        assert_eq!(viewed(&heap), Some(windows::core::Interface::as_raw(&now.buffer) as usize), "the slot views what the address shows now");
        assert!(heap.viewed.let_go_slots().is_empty());
        assert_eq!(heap.remake_let_go(handle), 0, "nothing new let go");
        // Remade over the view in place again. The title clears the slot
        // (its record is no longer a view), then the view is let go: the
        // slot goes null, not left over the old pages.
        assert!(now.in_place(), "remade in place: the view is still mapped");
        slots[1] = [0; 8];
        crate::shadow::let_go(at as u64, len as u64);
        assert_eq!(heap.remake_let_go(handle), 1, "the slot is made null");
        assert_eq!(viewed(&heap), None, "views nothing");
        assert!(heap.viewed.let_go_slots().is_empty(), "no longer listed");
        assert_eq!(heap.made.lock().unwrap().keys[1], 0);
        drop((copy, now, heap));
        // Slot resources given up are retired until the GPU's next quiet
        // point, and an opened heap pins the view until then: the unmap may
        // fail, leaving the view (test memory).
        // SAFETY: our view; nothing of ours reads it after.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut _ }) };
    }

    /// A capped view heap gives lists room beyond the minimum and the
    /// pool's, and every slot of the cap is the title's, a list's or one of
    /// the null views.
    #[test]
    fn a_capped_heap_gives_lists_room_beyond_the_pool() {
        let limit = 1_000_000;
        let (own, dynamic) = capped_split(limit);
        assert!(dynamic > MIN_DYNAMIC + REMAP_SLOTS, "lists' own room: {dynamic}");
        assert_eq!(own + dynamic + NULL_VIEWS, limit);
    }
}
