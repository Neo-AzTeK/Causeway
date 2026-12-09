//! Draws on the host GPU. A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicU64, Ordering};

use victory_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;

/// The native depth target's format (`VK_FORMAT_D32_SFLOAT`).
const DEPTH_FORMAT: ash::vk::Format = ash::vk::Format::D32_SFLOAT;
use crate::pipeline::host::HostPipeline;

/// Vertex buffer bindings: `(slot, buffer, offset)`.
type VertexBindings = Vec<(u32, ash::vk::Buffer, u64)>;
/// Cache of non-fresh table entries: `(slot, table_addr, offset_dwords, kind)` -> `(header_words, table_gen)`.
type TableCache = std::collections::HashMap<(u8, u64, u32, u8), ([u32; 3], u64)>;
/// One logged SRV binding.
type BindLogEntry = (u32, u8, u32, Option<usize>, bool, Option<(u32, u32, ash::vk::Format)>, bool);

/// Where the root view's address lies in the copy its raw view shows, else
/// why a draw or dispatch reading it must be dropped.
fn root_view_offset(root: Option<&Root>) -> Result<u32, &'static str> {
    let address = match root {
        Some(&Root::View(0)) => return Err("root view offset: a null root view"),
        Some(&Root::View(address)) => address,
        None | Some(Root::None) => return Err("root view offset: the title set no root argument"),
        Some(_) => return Err("root view offset: the root argument is not a view"),
    };
    let shadow = crate::shadow::find(address, 1).ok_or("root view offset: outside title buffers")?;
    u32::try_from(shadow.offset(address)).map_err(|_| "root view offset: 4 GiB or more into its copy")
}

/// A root argument as the title set it.
#[derive(Debug, Clone, Default)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

impl Root {
    /// The address a shader reading this root parameter as a root view
    /// takes: a root view's.
    /// shortcut: titles also set root constants whose first two dwords are
    /// an address where their shader reads a root view (a world compute
    /// pass's slot 8: ~370 dispatches a frame dropped, "root view offset:
    /// no root view set"). Reading those addresses drew them, but they lie
    /// in title memory outside buffers, at ring positions: each root view
    /// refreshed its 4 MiB window to the end (0.7-2.2 GB of copies a frame,
    /// +300-700 ms preparing) and the windows, never freed, ran system
    /// memory out after 8 minutes (mesh-emu-5). Take them once copies of
    /// such memory are bounded to what the shader reads and freed.
    fn address(&self) -> Option<u64> {
        match self {
            Root::View(address) => Some(*address),
            _ => None,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    pipeline: usize,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    depth: usize,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// What the host list has: pipeline, root signature, heaps.
    host_pipeline: usize,
    /// Graphics, compute.
    host_roots: [usize; 2],
    host_heaps: [usize; 2],
    /// The bound sampler heap's table of reserved immediate samplers
    /// (`crate::pipeline::samplers`), if it has them, and whether heaps
    /// were bound since the host list began (a title binding none still
    /// gets our sampler heap).
    sampler_table: Option<D3D12_GPU_DESCRIPTOR_HANDLE>,
    heaps_bound: bool,
    /// Tables made afresh that this list reads: (title heap, the record
    /// words (tag, view index, generation) of its title slots) → first
    /// dynamic slot. Views made from the same records are the same.
    fresh_tables: std::collections::HashMap<(usize, Box<[u32]>), u32>,
    /// The dynamic slots the list holds: title heap, first, count, what
    /// for; given back when the list is reset or released.
    dynamic: Vec<(usize, u32, u32, Use)>,
    /// When the list first took dynamic slots of a title heap (the usage
    /// line, `descriptor::host::held`).
    #[cfg(feature = "diagnostics")]
    holding_since: Option<std::time::Instant>,
    /// Times the list was executed since it was made or reset.
    #[cfg(feature = "diagnostics")]
    executions: u32,
    /// A fresh table of the stage being bound could not be made.
    table_failed: bool,
    /// The title-memory page table made for this list (`crate::memory`)
    /// and its view heap.
    memory: Option<(usize, crate::memory::Map)>,
    /// Views made for root SRVs and UAVs in this list ([`State::root_view`]):
    /// (view heap, host copy, unordered access) → dynamic slot.
    root_slots: std::collections::HashMap<(usize, usize, bool), u32>,
    /// The run of dynamic slots root views take from (view heap, next
    /// slot, end): taken [`ROOT_VIEW_RUN`] at a time, so that single slots
    /// do not break up the runs fresh tables need.
    root_run: (usize, u32, u32),
    /// Binding an emulated mesh pipeline's compute pass: a compute
    /// pipeline whose root arguments are the title's graphics ones.
    mesh_pass: bool,
    /// The thread counts of the dispatch being bound, where it is counted in
    /// threads ([`State::dispatch_threads`]).
    thread_totals: Option<[u32; 3]>,
    /// Generation bumped whenever render targets, external state, or UAVs
    /// invalidate cached `table_entry` / `readable` work within this list.
    table_gen: u64,
    /// Per-list cache of non-fresh table entries already mirrored & made
    /// readable at `table_gen`: `(slot, table_addr, offset_dwords, kind)` ->
    /// `(header_words, table_gen)`.
    table_cache: TableCache,
    /// Per-list cache of `read_through_table` calls: `(slot, table_addr, n)` -> `table_gen`.
    read_table_cache: std::collections::HashMap<(u8, u64, u32), u64>,
    /// Emulated indirect mesh calls waiting to run together
    /// ([`State::flush_mesh`]).
    mesh_queue: Vec<MeshCall>,
    /// The title's stencil reference (0 at the list's start, as the
    /// host's): kept with each waiting mesh call, so setting it does not
    /// end their batch ([`State::set_stencil_ref`]).
    stencil_ref: u32,
}

/// An emulated indirect mesh call left for [`State::flush_mesh`]: the
/// title state its passes bind with, and its records.
struct MeshCall {
    pipeline: usize,
    heaps: [usize; 2],
    graphics: Vec<Root>,
    stencil_ref: u32,
    args: (u64, Option<u64>),
    records: (u32, u32),
}

/// Most emulated mesh calls run together: their groups share the scratch
/// (`crate::mesh::run_batch`).
const MESH_BATCH: usize = 64;

impl Drop for State {
    fn drop(&mut self) {
        let mut title_heaps = false;
        for &(heap, first, n, what) in &self.dynamic {
            match (heap, crate::memory::heap()) {
                (MEMORY_HEAP, Some(ours)) => ours.release(first, n),
                _ => {
                    title_heaps = true;
                    held::add(what, -i64::from(n));
                    crate::descriptor::release_dynamic(heap, first, n);
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        for ((heap, words), &first) in &self.fresh_tables {
            let _ = first;
            held::twin(false, &(*heap, words.clone()), words.len() as u32 / 3);
        }
        let used = self.root_slots.keys().filter(|&&(heap, _, _)| heap != MEMORY_HEAP).count();
        held::add(Use::RootUsed, -(used as i64));
        if title_heaps {
            held::add(Use::Lists, -1);
        }
        #[cfg(feature = "diagnostics")]
        if self.executions == 0 {
            held::pending(-self.title_slots());
        }
        #[cfg(feature = "diagnostics")]
        if let Some(since) = self.holding_since {
            held::given_back(since.elapsed().as_millis() as u64);
        }
    }
}

impl State {
    /// The list's submission has run.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn executed(&mut self) {
        self.executions += 1;
        if self.executions == 1 {
            held::pending(-self.title_slots());
        }
        if self.executions == 2 {
            held::AGAIN.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Takes note that the list holds `n` dynamic slots from `first` of view
    /// heap `heap` (a title heap's key, or [`MEMORY_HEAP`]) for `what`.
    fn hold(&mut self, heap: usize, first: u32, n: u32, what: Use) {
        if heap != MEMORY_HEAP {
            if !self.dynamic.iter().any(|&(h, ..)| h != MEMORY_HEAP) {
                held::add(Use::Lists, 1);
                #[cfg(feature = "diagnostics")]
                {
                    self.holding_since = Some(std::time::Instant::now());
                }
            }
            held::add(what, i64::from(n));
            #[cfg(feature = "diagnostics")]
            if self.executions == 0 {
                held::pending(i64::from(n));
            }
        }
        self.dynamic.push((heap, first, n, what));
    }

    /// The dynamic slots of title heaps the list holds.
    #[cfg(feature = "diagnostics")]
    fn title_slots(&self) -> i64 {
        self.dynamic.iter().filter(|&&(h, ..)| h != MEMORY_HEAP).map(|&(_, _, n, _)| i64::from(n)).sum()
    }
}

use crate::descriptor::host::held::{self, Use};

/// The key of our own view heap (`crate::memory::heap`) among the title's.
const MEMORY_HEAP: usize = crate::memory::OURS;

/// Dynamic slots taken at a time for root views: a run each list holds
/// until it is reset, so no longer than a list's root views fill in most
/// lists, and about as long as the tables taken between them (a capped heap
/// runs short of slots, not of long runs, when runs are this size).
const ROOT_VIEW_RUN: u32 = 32;

/// Dynamic slots taken for root views ([`State::root_view`]) since the last
/// call.
pub(crate) fn take_root_view_slots() -> u64 {
    ROOT_VIEW_SLOTS.swap(0, Ordering::Relaxed)
}
static ROOT_VIEW_SLOTS: AtomicU64 = AtomicU64::new(0);

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: AtomicU64 = AtomicU64::new(0);

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since the last call.
pub(crate) fn take_dropped() -> u64 {
    DROPPED.swap(0, Ordering::Relaxed)
}
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Marks the last traced draw as not run on the host, counts it by why
/// (the reason [`not_run`] gave, if its pipeline has a host one) and notes
/// it in the list, with what it would have written (`bound`) (diagnostics).
#[cfg(feature = "diagnostics")]
fn dropped(list: &HostList, pipeline: usize, kind: &str, bound: &str) {
    // A skip or a missing host pipeline is the pipeline's own reason.
    let own = crate::pipeline::is_skipped(pipeline as This)
        || crate::pipeline::host_pipeline(pipeline as This).is_none();
    let why = if own {
        NOT_RUN.with(|w| w.set(""));
        ""
    } else {
        take_not_run()
    };
    if own {
        crate::pipeline::note_drop(pipeline as This);
    } else {
        crate::pipeline::note_why(format!("{kind}: {why}"));
    }
    list.note_op(|| format!("DROPPED {kind} ({why}) {}{bound}", crate::pipeline::shaders_of(pipeline as This)));
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// Why the draw or dispatch this thread last prepared cannot run.
    static NOT_RUN: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
}

/// Takes the reason [`not_run`] last gave, so that no later drop inherits it
/// (diagnostics).
#[cfg(feature = "diagnostics")]
fn take_not_run() -> &'static str {
    match NOT_RUN.with(|w| w.replace("")) {
        "" => "reason not named",
        why => why,
    }
}

/// Why an indirect mesh call through an emulated pipeline did not run, as
/// its note and count give it (diagnostics).
#[cfg(feature = "diagnostics")]
fn emulated_mesh_why() -> String {
    format!("emulated mesh: {}", take_not_run())
}

/// Notes `why` unless a more specific reason was noted already.
fn not_run_unless_named(why: &'static str) {
    #[cfg(feature = "diagnostics")]
    if NOT_RUN.with(|w| w.get().is_empty()) {
        not_run(why);
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = why;
}

/// Notes why the draw or dispatch being prepared cannot run (diagnostics).
fn not_run(why: &'static str) {
    #[cfg(feature = "diagnostics")]
    NOT_RUN.with(|w| w.set(why));
    #[cfg(not(feature = "diagnostics"))]
    let _ = why;
}

/// Dispatches run on the host so far.
static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// The host address of a root view: its buffer's host copy, or for a
/// constant buffer not 256-byte aligned there (the console needs 16) a
/// copy in upload memory. What shaders write through a root UAV goes back
/// to title memory after the submission.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB,
/// other views as 1 MiB (both cut at their buffer's end).
fn root_view(list: &HostList, address: u64, srv: bool, uav: bool) -> Option<u64> {
    let shadow = if uav {
        crate::shadow::for_writes(|| crate::shadow::find(address, 1))?
    } else {
        crate::shadow::find(address, 1)?
    };
    let len = shadow
        .left(address)
        .min(if srv || uav { 1 << 20 } else { 1 << 16 });
    let gpu = shadow.gpu(address);
    if srv || uav || gpu % 256 == 0 {
        shadow.refresh(list, address, len);
        if uav {
            // A host root descriptor: no heap view, so its writes are not
            // marked.
            shadow.gpu_writes(list, address, len, false);
        }
        return Some(gpu);
    }
    let (gpu, to) = list.scratch(len)?;
    list.defer_fill(to, address as *const u8, len as usize);
    Some(gpu)
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

fn set(roots: &mut Vec<Root>, slot: u32, root: Root) {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    roots[slot] = root;
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        *self = State::default();
        self.pipeline = pipeline as usize;
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        self.topology = topology;
        let host = match topology {
            RECTANGLES => 4,
            TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
                once!(topology, "console topology drawn as a triangle list");
                4
            }
            t => t,
        };
        // SAFETY: an open list.
        unsafe {
            list.list
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
        };
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        self.pipeline = pipeline as usize;
    }

    /// Others recorded into the host list (`crate::external`): its heaps,
    /// root signatures and pipeline are set again before the next draw or
    /// dispatch.
    pub(crate) fn host_state_lost(&mut self) {
        // No title heaps (0) differ from what the host list has, too.
        (self.host_pipeline, self.host_roots, self.host_heaps) = (0, [0; 2], [usize::MAX; 2]);
        self.heaps_bound = false;
        self.table_gen = self.table_gen.wrapping_add(1);
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        self.heaps = [0; 2];
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                self.heaps[usize::from(samplers)] = h as usize;
            }
        }
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        set(self.roots(compute), slot, Root::Table(handle));
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
        set(self.roots(compute), slot, Root::View(address));
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let roots = self.roots(compute);
        let s = slot as usize;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            set(roots, slot, Root::Constants(Vec::new()));
        }
        if let Root::Constants(c) = &mut roots[s] {
            let end = offset as usize + values.len();
            if c.len() < end {
                c.resize(end, 0);
            }
            c[offset as usize..end].copy_from_slice(values);
        }
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        for (i, v) in views.iter().enumerate() {
            if let Some(slot) = self.vertex.get_mut(start as usize + i) {
                *slot = *v;
            }
        }
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        for slot in self.vertex.iter_mut().skip(start as usize).take(count as usize) {
            *slot = VertexView::default();
        }
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        self.index = view.copied().unwrap_or_default();
    }

    /// Render targets and depth, set on the host list at once.
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        self.table_gen = self.table_gen.wrapping_add(1);
        let Some(host) = crate::host::host() else {
            return;
        };
        self.targets.clear();
        let mut rtvs = Vec::new();
        for &h in handles {
            let Some(record) = crate::descriptor::rtv_record(h) else {
                once!(
                    handle = format_args!("{h:#x}"),
                    "render target without a recorded view"
                );
                continue;
            };
            let Some(texture) = crate::resource::host_resource(record.resource) else {
                continue;
            };
            // shortcut: left out, as a target without a host copy is above:
            // later targets move up a slot.
            if !crate::resource::renderable(texture) {
                once!("render target in a format the host cannot render to");
                continue;
            }
            self.targets.push(record.resource as usize);
            {
                use windows::core::Interface;
                let raw = texture.as_raw() as usize;
                if crate::queue::is_shown_plane(record.resource as usize) || crate::queue::is_shown_host(raw) {
                    static SET_TARGET_PLANE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                    if SET_TARGET_PLANE.fetch_add(1, Ordering::Relaxed) < 10 {
                        tracing::info!(
                            rt = record.resource as usize,
                            same_this = crate::queue::is_shown_plane(record.resource as usize),
                            same_host = crate::queue::is_shown_host(raw),
                            raw,
                            "swapchain plane bound via set_targets"
                        );
                    }
                }
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(list, record.resource);
            rtvs.push(host.rtv(texture, record.desc().as_ref()));
        }
        self.depth = 0;
        let dsv = crate::descriptor::dsv_record(depth).and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            self.depth = record.resource as usize;
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(list, record.resource);
            Some(host.dsv(texture, record.depth_desc().as_ref()))
        });
        // SAFETY: an open list; the views were just made.
        unsafe {
            list.list.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
    }

    /// The user-data dword `u` where no table was made afresh for it, else
    /// why the draw or dispatch reading it must be dropped.
    fn user_dword(
        &mut self,
        list: &HostList,
        compute: bool,
        u: &victory_shader::emit::UserData,
    ) -> Result<u32, &'static str> {
        // `dword` marks a view's entry only on a root descriptor: of root
        // constants it is the dword's number, 4 as good as any.
        if u.root == RootType::Descriptor && u.dword == victory_shader::emit::ROOT_VIEW_OFFSET {
            // Where the root address lies in the copy its view shows.
            return root_view_offset(self.roots_ref(compute).get(usize::from(u.slot)));
        }
        if is_root_view(u) {
            let uav = u.dword == victory_shader::emit::ROOT_UAV_VIEW;
            return self.root_view(list, compute, u.slot, uav).map(|(slot, _)| slot);
        }
        Ok(self.user_value(compute, u.slot, u.root, u.dword))
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value, a root
    /// view's address (title memory).
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::View(address)), RootType::Descriptor) if dword < 2 => {
                (address >> (32 * dword)) as u32
            }
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table outside the bound heaps"
                    );
                    0
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            _ => {
                once!(
                    slot,
                    ?root,
                    "a shader reads a root argument the title did not set"
                );
                0
            }
        }
    }

    /// The host addresses of the bound view heap's title-memory page table
    /// and the list's page bitmap for it, set up on first use (the table
    /// names every host copy at each submission).
    fn memory_map(&mut self, list: &HostList) -> Option<(u64, u64)> {
        let heap = match self.heaps[0] {
            0 => MEMORY_HEAP,
            h => h,
        };
        if let Some((h, map)) = &self.memory
            && *h == heap
        {
            return Some((map.table, map.dirty));
        }
        let map = crate::memory::bind(list, heap)?;
        let out = (map.table, map.dirty);
        self.memory = Some((heap, map));
        Some(out)
    }

    /// The bound heap holding `handle`.
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        self.heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| h.index(handle).is_some())
    }

    /// Brings the host list up to date for a draw; false if the draw cannot
    /// run on the host.
    fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
        self.prepare_for(list, indexed, false)
    }

    /// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
    fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        #[cfg(feature = "diagnostics")]
        let looking = crate::copystat::rec(crate::copystat::Rec::Pipeline);
        let found = crate::pipeline::host_pipeline(self.pipeline as This);
        #[cfg(feature = "diagnostics")]
        drop(looking);
        let Some(p) = found else {
            return false;
        };
        if p.compute || p.mesh != mesh {
            once!(mesh, "a draw or mesh dispatch with another kind of pipeline");
            not_run("another kind of pipeline");
            return false;
        }
        // The Vulkan backend's draws do not get here: those it cannot run
        // are refused (`vk::refused`), and a native-only pipeline has no D3D12
        // state to fall back on.
        if crate::vk::active() || p.native_only {
            crate::vk::refused::draw();
            not_run("refused by the Vulkan backend");
            return false;
        }
        #[cfg(feature = "diagnostics")]
        list.note_writer(|| self.writer_text("draw"));
        if !self.bind(list, p, false) {
            return false;
        }
        if p.fallback {
            crate::pipeline::fallback_drew();
        }
        let l = &list.list;
        // Vertex buffers the input layout reads.
        let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
        let mut count = 0;
        for (slot, (view, &v)) in views.iter_mut().zip(&self.vertex).enumerate() {
            if p.slots & 1 << slot == 0 {
                continue;
            }
            count = slot + 1;
            if v.address == 0 || v.size == 0 {
                continue;
            }
            let Some(shadow) = crate::shadow::find(v.address, u64::from(v.size)) else {
                continue;
            };
            shadow.refresh(list, v.address, u64::from(v.size));
            *view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size,
                StrideInBytes: v.stride,
            };
        }
        // SAFETY: an open list; the views name live host buffers.
        unsafe {
            if count > 0 {
                l.IASetVertexBuffers(0, Some(&views[..count]));
            }
        }
        if indexed {
            let v = self.index;
            let Some(shadow) = crate::shadow::find(v.address, u64::from(v.size)) else {
                not_run("index buffer outside title buffers");
                return false;
            };
            shadow.refresh(list, v.address, u64::from(v.size));
            let view = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size,
                Format: DXGI_FORMAT(v.format as i32),
            };
            // SAFETY: an open list; the view names a live host buffer.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
        }
        const RENDER_TARGET: u32 = 0x4;
        const DEPTH_WRITE: u32 = 0x10;
        for &t in &self.targets {
            crate::list::ensure_state(list, t as This, RENDER_TARGET);
        }
        if self.depth != 0 {
            crate::list::ensure_state(list, self.depth as This, DEPTH_WRITE);
        }
        // A depth copy of ours (`crate::twin`) ran a compute pipeline.
        if list.take_rebind() {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(p.pso.as_ref().unwrap()) };
            (self.host_pipeline, self.host_roots[1]) = (p.pso.as_ref().unwrap().as_raw() as usize, 0);
        }
        true
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if the draw or dispatch must not run: a table it reads could
    /// not be made.
    fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        #[cfg(feature = "diagnostics")]
        let _part = crate::copystat::rec(crate::copystat::Rec::Bind);
        let l = &list.list;
        // A depth copy of ours (`crate::twin`) since the last one ran a
        // compute pipeline.
        if list.take_rebind() {
            (self.host_pipeline, self.host_roots[1]) = (0, 0);
        }
        // Heaps first: a root signature with directly indexed heaps must be
        // set after them. Title memory's views need a view heap: ours where
        // the title binds none (the BVH builder's dispatches may not).
        let memory_heap = self.heaps[0] == 0
            && p.stages.iter().any(|s| s.memory.is_some() || has_root_views(&s.translated().host));
        self.bind_heaps(list, memory_heap);
        // A native-only pipeline has no D3D12 root; the caller substitutes the
        // lazy fallback before this. Skip if still missing.
        let Some(root_sig) = p.root.as_ref() else {
            return false;
        };
        let root = root_sig.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            // SAFETY: an open list and a live root signature.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(p.root.as_ref().unwrap());
                } else {
                    l.SetGraphicsRootSignature(p.root.as_ref().unwrap());
                }
            }
            self.host_roots[usize::from(compute)] = root;
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        if self.host_pipeline != p.pso.as_ref().unwrap().as_raw() as usize {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(p.pso.as_ref().unwrap()) };
            self.host_pipeline = p.pso.as_ref().unwrap().as_raw() as usize;
            list.used_pipeline(&p.name);
            // The title may release the pipeline before it submits the list.
            list.keep(p.pso.as_ref().unwrap());
            list.keep(p.root.as_ref().unwrap());
        }
        #[cfg(feature = "diagnostics")]
        crate::capture::binding(&p.name);
        // The bound view heap's mark table and the bitmap shaders mark
        // their writes through views in (`crate::shadow::copy_back_marks`).
        if let Some((table_param, bitmap_param)) = p.marks {
            let heap = match self.heaps[0] {
                0 => crate::memory::heap(),
                h => crate::descriptor::heap(h as This).host(),
            };
            let (Some(table), Some(bitmap)) = (heap.and_then(|h| h.marks()), crate::shadow::view_writes(list)) else {
                once!("a shader marking its writes without a view heap: dropped");
                not_run("write marks without a view heap");
                return false;
            };
            list.keep(table);
            // SAFETY: an open list; the table lives while the list holds it,
            // the bitmap for good.
            unsafe {
                let table = table.GetGPUVirtualAddress();
                if compute {
                    l.SetComputeRootShaderResourceView(table_param, table);
                    l.SetComputeRootUnorderedAccessView(bitmap_param, bitmap);
                } else {
                    l.SetGraphicsRootShaderResourceView(table_param, table);
                    l.SetGraphicsRootUnorderedAccessView(bitmap_param, bitmap);
                }
            }
        }
        // Shaders taking views from the heap itself read (or write) views no
        // table names: everything the bound heap's views reach is brought up
        // to date at submission (`crate::bindless`).
        if p.stages.iter().any(|s| s.translated().host.heap) {
            let writes = p.stages.iter().any(|s| s.translated().host.heap_writes);
            // Writes through views taken from the heap declare no range
            // (`crate::overlap`); those through tables and root views do.
            if writes {
                list.note_view_writes();
            }
            if let Some(host) = (self.heaps[0] != 0)
                .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
                .flatten()
            {
                // Textures shaders pick by index that no table made yet:
                // made now, so that the submission uploads them.
                #[cfg(feature = "diagnostics")]
                let _part = crate::copystat::rec(crate::copystat::Rec::HeapTextures);
                host.serve_textures(crate::frame::current());
                list.defer_heap(&host.viewed);
            }
            crate::bindless::note_draw(writes);
        }
        let writes_tables = p.stages.iter().any(|s| {
            let t = s.translated();
            t.host.heap_writes || t.used.iter().any(|u| u.kind == ResourceType::Uav)
        });
        for stage in &p.stages {
            let t = stage.translated();
            self.table_failed = false;
            let made = self.tables(list, &t.used, compute);
            // A depth copy of ours made readable a texture the tables hold
            // (`crate::twin`), with a compute pipeline: this one's again
            // (root arguments are set below).
            if list.take_rebind() {
                // SAFETY: an open list, a live root signature and pipeline.
                unsafe {
                    if compute {
                        l.SetComputeRootSignature(p.root.as_ref().unwrap());
                    }
                    l.SetPipelineState(p.pso.as_ref().unwrap());
                }
                self.host_pipeline = p.pso.as_ref().unwrap().as_raw() as usize;
                self.host_roots[1] = if compute { root } else { 0 };
            }
            if self.table_failed {
                static DROPPED_TABLES: AtomicU64 = AtomicU64::new(0);
                let n = DROPPED_TABLES.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::warn!(
                        dropped = n,
                        "a draw or dispatch dropped: no dynamic slots for its tables"
                    );
                }
                not_run("no dynamic slots for its tables");
                return false;
            }
            // Its immediate samplers: the bound sampler heap's reserved part.
            if let Some(param) = stage.samplers {
                let Some(table) = self.sampler_table else {
                    once!("immediate samplers without a sampler heap holding them: dropped");
                    not_run("no reserved samplers in the bound sampler heap");
                    return false;
                };
                // SAFETY: an open list; the bound heap's slots.
                unsafe {
                    if compute {
                        l.SetComputeRootDescriptorTable(param, table);
                    } else {
                        l.SetGraphicsRootDescriptorTable(param, table);
                    }
                }
            }
            // Root views a shader reads as title memory: the copies holding
            // their addresses go into the page table.
            let mut roots = Vec::new();
            if let Some((param, dwords)) = stage.user_data {
                // Root UAVs first: a copy an SRV of the same memory shares
                // is made for shaders' writes.
                for u in &t.host.user_data {
                    let uav = t.used.iter().any(|r| {
                        r.slot == u.slot && r.root == RootType::Descriptor && r.kind == ResourceType::Uav
                    });
                    if u.root == RootType::Descriptor
                        && ((uav && u.dword == 0) || u.dword == victory_shader::emit::ROOT_UAV_VIEW)
                        && let Some(address) =
                            self.roots_ref(compute).get(usize::from(u.slot)).and_then(Root::address)
                    {
                        crate::shadow::for_writes(|| crate::shadow::find(address, 1));
                    }
                }
                let mut values = vec![0u32; dwords as usize];
                for u in &t.host.user_data {
                    if u.root == RootType::Descriptor
                        && u.dword == 0
                        && let Some(address) =
                            self.roots_ref(compute).get(usize::from(u.slot)).and_then(Root::address)
                        && let Some(shadow) = crate::shadow::find(address, 1)
                    {
                        let uav = t.used.iter().any(|r| {
                            r.slot == u.slot
                                && r.root == RootType::Descriptor
                                && r.kind == ResourceType::Uav
                        });
                        roots.push((address, uav.then_some(shadow)));
                    }
                    let fresh = made
                        .iter()
                        .find(|m| m.0 == u.slot && u.root == RootType::Table);
                    values[u.index as usize] = match fresh {
                        Some(&(_, offset)) => offset,
                        None => match self.user_dword(list, compute, u) {
                            Ok(value) => value,
                            Err(why) => {
                                once!(slot = u.slot, pipeline = p.name, "{why}: dropped");
                                not_run(why);
                                return false;
                            }
                        },
                    };
                }
                // A program made for dispatches counted in threads reads
                // the counts after the title's dwords.
                if let Some(at) = t.host.thread_totals {
                    let totals = self.thread_totals.unwrap_or([u32::MAX; 3]);
                    values[at as usize..][..totals.len()].copy_from_slice(&totals);
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe {
                    if compute {
                        l.SetComputeRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    } else {
                        l.SetGraphicsRoot32BitConstants(param, dwords, values.as_ptr().cast(), 0);
                    }
                }
            }
            // UAVs first: a copy views of the same memory share is made for
            // shaders' writes.
            for (views, kind) in [(&stage.root_uavs, 2), (&stage.root_cbvs, 0), (&stage.root_srvs, 1)] {
                for &(slot, param) in views {
                    if kind == 1 && slot == victory_shader::emit::VIEW_STRIDES {
                        // The bound view heap's stride table; without one
                        // the shader would read an unbound root view.
                        let heap = (self.heaps[0] != 0)
                            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
                            .flatten();
                        let Some(table) = heap.and_then(|h| h.strides()) else {
                            once!("a shader reads view strides without a view heap: dropped");
                            not_run("view strides without a view heap");
                            return false;
                        };
                        list.keep(table);
                        // SAFETY: an open list; the table lives while the list
                        // holds it.
                        unsafe {
                            let gpu = table.GetGPUVirtualAddress();
                            if compute {
                                l.SetComputeRootShaderResourceView(param, gpu);
                            } else {
                                l.SetGraphicsRootShaderResourceView(param, gpu);
                            }
                        }
                        continue;
                    }
                    let Some(address) = self.roots_ref(compute).get(usize::from(slot)).and_then(Root::address)
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        continue;
                    };
                    let Some(gpu) = root_view(list, address, kind == 1, kind == 2) else {
                        continue;
                    };
                    // SAFETY: an open list; the address is in live memory.
                    unsafe {
                        match (compute, kind) {
                            (false, 0) => l.SetGraphicsRootConstantBufferView(param, gpu),
                            (false, 1) => l.SetGraphicsRootShaderResourceView(param, gpu),
                            (false, _) => l.SetGraphicsRootUnorderedAccessView(param, gpu),
                            (true, 0) => l.SetComputeRootConstantBufferView(param, gpu),
                            (true, 1) => l.SetComputeRootShaderResourceView(param, gpu),
                            (true, _) => l.SetComputeRootUnorderedAccessView(param, gpu),
                        }
                    }
                }
            }
            if let Some(param) = stage.view_addresses {
                let gpu = (self.heaps[0] != 0)
                    .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
                    .flatten()
                    .and_then(|h| h.view_addresses());
                let Some(gpu) = gpu else {
                    once!("a shader reading a view's address dropped: no view heap");
                    not_run("view addresses without a view heap");
                    return false;
                };
                // SAFETY: an open list; the heap's buffer lives with the heap.
                unsafe {
                    if compute {
                        l.SetComputeRootShaderResourceView(param, gpu);
                    } else {
                        l.SetGraphicsRootShaderResourceView(param, gpu);
                    }
                }
            }
            if let Some(param) = stage.memory {
                let Some((table, dirty)) = self.memory_map(list) else {
                    once!("a shader reading title memory dropped: no view heap or page table");
                    not_run("title memory without a view heap or page table");
                    return false;
                };
                crate::memory::note_use(&p.name);
                #[cfg(feature = "diagnostics")]
                let dirty = self.memory.as_ref().map_or(dirty, |(_, map)| map.program_dirty(list, &p.name));
                // What shaders write through a root UAV goes back by its
                // bytes, as through root views ([`root_view`]).
                for (address, shadow) in &roots {
                    if let (Some(shadow), Some((_, map))) = (shadow, &self.memory) {
                        let len = shadow.left(*address).min(1 << 20);
                        shadow.refresh(list, *address, len);
                        shadow.gpu_writes(list, *address, len, false);
                        map.precise(*address, len);
                    }
                }
                // SAFETY: an open list; list memory alive until it is reset.
                unsafe {
                    if compute {
                        l.SetComputeRootShaderResourceView(param, table);
                    } else {
                        l.SetGraphicsRootShaderResourceView(param, table);
                    }
                    if let Some(param) = stage.memory_dirty {
                        list.note_table_writes();
                        if compute {
                            l.SetComputeRootUnorderedAccessView(param, dirty);
                        } else {
                            l.SetGraphicsRootUnorderedAccessView(param, dirty);
                        }
                    }
                }
            }
            // A probed program that reads no title memory still writes its
            // records to its own bitmap (`VICTORY_PROBE_PLACES`).
            #[cfg(feature = "diagnostics")]
            if stage.memory.is_none()
                && let Some(param) = stage.memory_dirty
                && crate::memory::miss_probe::on()
                && self.memory_map(list).is_some()
                && let Some((_, map)) = &self.memory
            {
                let dirty = map.program_dirty(list, &p.name);
                // SAFETY: an open list; the bitmap lives with the memory map.
                unsafe {
                    if compute {
                        l.SetComputeRootUnorderedAccessView(param, dirty);
                    } else {
                        l.SetGraphicsRootUnorderedAccessView(param, dirty);
                    }
                }
            }
        }
        if writes_tables {
            self.table_gen = self.table_gen.wrapping_add(1);
        }
        #[cfg(feature = "diagnostics")]
        crate::capture::binding("");
        true
    }

    /// The heap index of a raw view (`uav`: unordered access) of the host
    /// copy holding the root view the title set at root parameter `slot`,
    /// and the root address's byte offset in it, else why the draw must be
    /// dropped. The index is a dynamic slot of the view
    /// heap the shader indexes, made once per list and copy; the range from
    /// the root address brought up to date at submission
    /// (`victory_shader::emit`, "Root SRVs and root UAVs").
    /// The copy is brought up to date from the root address to its end: a
    /// shader reaches wherever data its root view leads to lie (a vertex
    /// fetch's streams sit at offsets in the root view's own header).
    /// shortcut: what shaders write through a root UAV goes back to title
    /// memory as declared here: to the copy's end where its view writes are
    /// marked, else 1 MiB from the address.
    fn root_view(
        &mut self,
        list: &HostList,
        compute: bool,
        slot: u8,
        uav: bool,
    ) -> Result<(u32, u32), &'static str> {
        let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) else {
            once!(slot, "a shader reads a root view the title did not set: dropped");
            return Err("root view not set by the title");
        };
        let found = if uav {
            crate::shadow::for_writes(|| crate::shadow::find(address, 1))
        } else {
            crate::shadow::find(address, 1)
        };
        let Some(shadow) = found else {
            return Err("root view outside title buffers");
        };
        let Ok(offset) = u32::try_from(shadow.offset(address)) else {
            return Err("root view 4 GiB or more into its copy");
        };
        shadow.refresh(list, address, shadow.left(address));
        if uav {
            // Writes through the view are marked wherever they land in the
            // copy; else declared for 1 MiB.
            let len = if shadow.marked() { shadow.left(address) } else { shadow.left(address).min(1 << 20) };
            shadow.gpu_writes(list, address, len, true);
        }
        let (key, host) = match self.heaps[0] {
            0 => match crate::memory::heap() {
                Some(host) => (MEMORY_HEAP, host),
                None => return Err("root views: no title-memory heap"),
            },
            h => (
                std::ptr::from_ref(crate::descriptor::heap(h as This)) as usize,
                match crate::descriptor::heap(h as This).host() {
                    Some(host) => host,
                    None => return Err("root views: the bound view heap has no host heap"),
                },
            ),
        };
        let copy = std::sync::Arc::as_ptr(&shadow) as usize;
        if let Some(&index) = self.root_slots.get(&(key, copy, uav)) {
            return Ok((index, offset));
        }
        let (run_heap, next, end) = self.root_run;
        if run_heap != key || next >= end {
            let Some(first) = host.dynamic(ROOT_VIEW_RUN) else {
                once!("no dynamic slots for root views: dropped");
                return Err("no dynamic slots for root views");
            };
            self.hold(key, first, ROOT_VIEW_RUN, Use::RootRuns);
            self.root_run = (key, first, first + ROOT_VIEW_RUN);
        }
        let index = self.root_run.1;
        self.root_run.1 += 1;
        ROOT_VIEW_SLOTS.fetch_add(1, Ordering::Relaxed);
        if key != MEMORY_HEAP {
            held::add(Use::RootUsed, 1);
        }
        host.raw_view_at(index, Some(&shadow.buffer), 0, shadow.range().1 & !3, uav);
        if uav {
            host.set_mark(index, shadow.mark_entry(shadow.range().0));
        }
        self.root_slots.insert((key, copy, uav), index);
        Ok((index, offset))
    }

    /// Gives the host list the title's heaps if it has others.
    fn bind_heaps(&mut self, list: &HostList, memory_heap: bool) {
        let want = if memory_heap {
            [MEMORY_HEAP, self.heaps[1]]
        } else {
            self.heaps
        };
        if self.host_heaps != want || !self.heaps_bound {
            let mut heaps: Vec<Option<ID3D12DescriptorHeap>> = self
                .heaps
                .iter()
                .filter(|&&h| h != 0)
                .filter_map(|&h| crate::descriptor::heap(h as This).host())
                .map(|h| Some(h.heap.clone()))
                .collect();
            if memory_heap && let Some(h) = crate::memory::heap() {
                heaps.insert(0, Some(h.heap.clone()));
            }
            // The title's sampler heap, else ours: immediate samplers are
            // read from its reserved part.
            let title_samplers = (self.heaps[1] != 0)
                .then(|| crate::descriptor::heap(self.heaps[1] as This).host())
                .flatten();
            self.sampler_table = match title_samplers {
                Some(h) => h.sampler_table(),
                None => crate::pipeline::samplers::own_heap().and_then(|h| {
                    heaps.push(Some(h.clone()));
                    crate::pipeline::samplers::table(h)
                }),
            };
            heaps.iter().flatten().for_each(|h| list.keep(h));
            // SAFETY: an open list and shader-visible heaps.
            unsafe { list.list.SetDescriptorHeaps(&heaps) };
            self.host_heaps = want;
            self.heaps_bound = true;
            self.host_roots = [0; 2];
        }
    }

    /// `ClearUnorderedAccessViewUint` or `...Float` (`float`): the view the
    /// title made at `cpu` (its CPU handle; the GPU one names the same view
    /// in the bound heap) cleared to `values` on the host, through a
    /// dynamic slot of the bound view heap that the list holds until reset.
    pub(crate) fn clear_unordered(
        &mut self,
        list: &HostList,
        cpu: u64,
        values: [u32; 4],
        float: bool,
        rects: &[RECT],
    ) {
        let Some(view) = crate::descriptor::view(cpu) else {
            once!("an unordered access clear of a slot without a view");
            return;
        };
        let heap = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This));
        let (Some(heap), Some(host)) = (heap, crate::host::host()) else {
            once!("an unordered access clear without a bound view heap");
            return;
        };
        let Some(visible) = heap.host() else { return };
        let Some(slot) = visible.dynamic(1) else {
            return;
        };
        self.hold(std::ptr::from_ref(heap) as usize, slot, 1, Use::Clears);
        visible.make_at(slot, &view);
        let at = host.cpu_view();
        let Some(resource) = crate::descriptor::host::make_view(&view, at) else {
            once!("an unordered access clear of a view the host cannot make");
            return;
        };
        let written = UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        #[cfg(feature = "diagnostics")]
        list.note_writer(|| "unordered access clear".to_string());
        readable(list, &written, &view, false);
        self.bind_heaps(list, false);
        list.keep(&resource);
        let gpu = visible.gpu(slot);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("clear uav {values:x?} float {float}: {}", describe(Some(&view))));
        // SAFETY: an open list; both slots view the live resource.
        list.gpu_op();
        // SAFETY: `list` is open; `resource`, the descriptor handles and `values` outlive the call.
        unsafe {
            if float {
                let values = values.map(f32::from_bits);
                list.list
                    .ClearUnorderedAccessViewFloat(gpu, at, &resource, &values, rects);
            } else {
                list.list
                    .ClearUnorderedAccessViewUint(gpu, at, &resource, &values, rects);
            }
        }
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32) {
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            dropped(list, self.pipeline, "dispatch", &self.written_text());
            return;
        }
        #[cfg(feature = "diagnostics")]
        let looking = crate::copystat::rec(crate::copystat::Rec::Pipeline);
        let found = crate::pipeline::host_pipeline(self.pipeline as This);
        #[cfg(feature = "diagnostics")]
        drop(looking);
        let Some(p) = found else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "dispatch", &self.written_text());
            return;
        };
        self.dispatch_with(list, p, [x, y, z]);
    }

    /// A dispatch counted in threads: the groups of the bound program's
    /// group size covering `threads`. Where the last group is not whole, the
    /// pipeline made for such dispatches runs it, with its lanes past the
    /// counts in no mask (`victory_shader::emit`, "Dispatches counted in
    /// threads"). Without the group size (its host pipeline not made yet,
    /// or none) it is dropped, as a dispatch without its pipeline is: taken
    /// as groups, its counts would run far past the threads.
    pub(crate) fn dispatch_threads(&mut self, list: &HostList, threads: [u32; 3]) {
        let Some(group) = self.compute_group() else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch counted in threads without its program's group size dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "dispatch", &self.written_text());
            return;
        };
        let groups = crate::list::thread_groups(threads, group);
        if !crate::list::part_group(threads, group) {
            let [x, y, z] = groups;
            self.dispatch(list, x, y, z);
            return;
        }
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            dropped(list, self.pipeline, "dispatch", &self.written_text());
            return;
        }
        let Some(p) = crate::pipeline::counted_pipeline(self.pipeline as This) else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch counted in threads without its host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "dispatch", &self.written_text());
            return;
        };
        self.thread_totals = Some(threads);
        self.dispatch_with(list, p, groups);
        self.thread_totals = None;
    }

    /// Attempts to run a `Caps`-eligible compute dispatch directly on native
    /// Vulkan (`victory_gpu::vk`) via SPIR-V `PhysicalStorageBuffer64`.
    fn try_dispatch_native_vulkan(&self, p: &HostPipeline, groups: [u32; 3]) -> Result<(), &'static str> {
        let Some(vk) = crate::vk::global() else {
            return Err("no VkContext");
        };
        if crate::vk::lost() {
            return Err("device lost");
        }
        if crate::vk::sparse().is_none_or(|s| s.bda_base == 0) {
            return Err("no sparse BDA backend");
        }
        if self.thread_totals.is_some() {
            return Err("thread totals");
        }
        if p.stages.len() != 1 {
            return Err("not one stage");
        }
        let shader = &p.stages[0].shader;
        let Some(t) = shader.translated() else {
            return Err("not translated");
        };
        if !t
            .host
            .user_data
            .iter()
            .all(|u| matches!(u.root, RootType::Constants | RootType::Descriptor | RootType::Table))
        {
            once!(pipeline = p.name, "native Vulkan compute skipped: unsupported root type");
            return Err("unsupported root type");
        }
        let Some(spv) = shader.spirv() else {
            once!(pipeline = p.name, "native Vulkan compute skipped: SPIR-V unsupported");
            return Err("no SPIR-V");
        };
        let mut push = [0u32; 20];
        // (map start, map len, copy start, copy len, uav): the whole shadow
        // region is MAPPED so every tile the shader may touch is defined, but
        // only a 64 KiB window around the used address is COPIED from title
        // memory (regions of 182 MB made each dispatch walk tens of thousands
        // of pages and memcpy the whole buffer).
        let mut root_ranges: Vec<(u64, usize, u64, usize, bool)> = Vec::new();
        for u in &t.host.user_data {
            if u.root == RootType::Constants || u.root == RootType::Table {
                if (u.index as usize) < 16 {
                    push[u.index as usize] = self.user_value(true, u.slot, u.root, u.dword);
                }
            } else if u.root == RootType::Descriptor && u.dword < 2 {
                let Some(Root::View(addr)) = self.roots_ref(true).get(usize::from(u.slot)) else {
                    return Err("root descriptor not bound");
                };
                if (u.index as usize) < 16 {
                    push[u.index as usize] = (*addr >> (32 * u.dword)) as u32;
                }
                if u.dword == 0 {
                    let Some(shadow) = crate::shadow::find(*addr, 1) else {
                        return Err("root descriptor without shadow");
                    };
                    let uav = t.used.iter().any(|r| {
                        r.slot == u.slot
                            && r.root == RootType::Descriptor
                            && r.kind == ResourceType::Uav
                    });
                    let end = shadow.start + shadow.len;
                    // shortcut: only a 64 KiB window around the root
                    // descriptor is copied, not the whole shadow region: a
                    // root CBV the shader reads past the window (larger than
                    // 64 KiB) takes those bytes from whatever an earlier copy
                    // left in the sparse mirror.
                    let win = ((*addr).clamp(shadow.start, end - 1) & !0xFFFF).max(shadow.start);
                    let win_end = (win + 65536).min(end);
                    root_ranges.push((shadow.start, shadow.len as usize, win, (win_end - win) as usize, uav));
                }
            }
        }
        for r in t.used.iter().filter(|r| r.root == RootType::Table) {
            if r.kind == ResourceType::Sampler {
                continue;
            }
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(r.slot)) else {
                return Err("table not bound");
            };
            let desc_addr = table + u64::from(r.table_offset_dwords) * 4;
            if let Some(desc_shadow) = crate::shadow::find(desc_addr, 32) {
                let end = desc_shadow.start + desc_shadow.len;
                // The same 64 KiB window, but it always covers the 32-byte
                // descriptor itself: its offset is 4-byte granular, so it can
                // straddle the window's 64 KiB edge.
                let win = (desc_addr.clamp(desc_shadow.start, end - 1) & !0xFFFF).max(desc_shadow.start);
                let win_end = (win + 65536).min(end).max(desc_addr + 32);
                root_ranges.push((desc_shadow.start, desc_shadow.len as usize, win, (win_end - win) as usize, false));
            }
            let Some(raw_view) = crate::descriptor::view(desc_addr) else {
                return Err("table descriptor unreadable");
            };
            let view = crate::descriptor::host::placed_texture(&raw_view).unwrap_or(raw_view);
            let range = match view {
                View::Constant(addr, size) => Some((addr, u64::from(size))),
                ref v => crate::descriptor::host::buffer_range(v),
            };
            // Texture SRV/UAV (no buffer range): skip, do not drop the dispatch;
            // these bind via the 2D image loop below.
            if range.is_none()
                && matches!(view, View::Shader(..) | View::Unordered(..))
            {
                continue;
            }
            let Some((addr, len)) = range else {
                return Err("table view without buffer range");
            };
            let Some(shadow) = crate::shadow::find(addr, 1) else {
                return Err("table view without shadow");
            };
            // Copy exactly the view's range (addr, len), not the whole shadow.
            root_ranges.push((shadow.start, shadow.len as usize, addr, len as usize, r.kind == ResourceType::Uav));
            if r.kind == ResourceType::Uav
                && let View::Unordered(res, _, _) = view
                && crate::queue::is_shown_plane(res)
            {
                crate::queue::record_compute_plane_write(res, addr, len as usize);
            }
        }
        if !root_ranges.is_empty() {
            let Some(sparse) = crate::vk::sparse() else {
                return Err("no sparse backend");
            };
            push[16] = sparse.bda_base as u32;
            push[17] = (sparse.bda_base >> 32) as u32;
            // Upper 32 bits of the descriptor-heap base for 32-bit Table ptrs.
            push[18] = self
                .compute
                .iter()
                .find_map(|r| match *r {
                    Root::Table(addr) if addr != 0 => Some((addr >> 32) as u32),
                    _ => None,
                })
                .or_else(|| {
                    (self.heaps[0] != 0)
                        .then(|| (crate::descriptor::heap(self.heaps[0] as This).start >> 32) as u32)
                })
                .unwrap_or(0);
            let mut vt = Some(std::time::Instant::now());
            let mut copied = 0usize;
            for &(mstart, mlen, cstart, clen, _) in &root_ranges {
                if mlen == 0 {
                    continue;
                }
                // Map the whole region (no faults on tiles the shader touches),
                // copy only the needed window.
                if !sparse.ensure_mapped(mstart, mlen) {
                    return Err("sparse map failed");
                }
                if clen == 0 {
                    continue;
                }
                if !Self::copy_committed_to_sparse(sparse, cstart, clen, true) {
                    return Err("copy to sparse failed");
                }
                copied += clen;
            }
            Self::vk_mark("dispatch-copies", &mut vt);
            if copied > 0 && Self::vk_timing_on() {
                tracing::info!(copied, "vk timing: dispatch copied bytes");
            }
            // Patch only the table descriptors actually used by this compute
            // shader (32 bytes each) so it never dereferences a raw "vVIE"
            // handle and triggers a TCP GPUVM fault, without scanning the whole
            // 64 KiB table.
            for r in &t.used {
                if r.root == RootType::Table
                    && r.kind != ResourceType::Sampler
                    && let Some(&Root::Table(table)) = self.compute.get(usize::from(r.slot))
                    && table != 0
                {
                    let desc_addr = table + u64::from(r.table_offset_dwords) * 4;
                    Self::patch_vvie_descriptors(sparse, desc_addr, 32);
                }
            }
        }
        // UAV write-back still covers the whole mapped region: the shader may
        // have written anywhere in it.
        let uav_readbacks: Vec<(u64, usize)> = root_ranges
            .iter()
            .filter_map(|&(mstart, mlen, _, _, uav)| (uav && mlen > 0).then_some((mstart, mlen)))
            .collect();
        if let Some(dir) = std::env::var_os("VICTORY_CAPTURE") {
            let spv_dir = std::path::PathBuf::from(dir).join("spirv");
            let path = spv_dir.join(format!("{}.spv", shader.hash));
            if !path.exists() {
                let _ = std::fs::create_dir_all(&spv_dir);
                let bytes: Vec<u8> = spv.words.iter().flat_map(|w| w.to_le_bytes()).collect();
                let _ = std::fs::write(&path, &bytes);
            }
        }
        // Bind 2D SRVs (0..15) and a storage-image UAV (32) from the compute
        // root tables/descriptors, resolving render targets (incl. the shown
        // swapchain plane) and detiled sampled images. `(binding, view, image, is_uav)`.
        let mut images: Vec<crate::vk::DispatchImage> = Vec::new();
        let max_per_stage = vk.caps.max_per_stage_descriptor_sampled_images;
        let max_storage = vk.caps.max_per_stage_descriptor_storage_images;
        let mut srv_count = 0u32;
        let mut uav_bound = false;
        'scan: for root in &self.compute {
            let Root::Table(base) = *root else { continue };
            for offset in 0..64u64 {
                let desc_addr = base.wrapping_add(offset * 32);
                let Some(raw_view) = crate::descriptor::view(desc_addr) else { continue };
                let view = crate::descriptor::host::placed_texture(&raw_view).unwrap_or(raw_view);
                let res_key = match view {
                    View::Shader(r, _) | View::Unordered(r, _, _) => r,
                    _ => continue,
                };
                let is_uav = matches!(view, View::Unordered(..));
                if is_uav {
                    if uav_bound || (max_storage != 0 && srv_count >= max_storage) {
                        continue;
                    }
                    // The shown swapchain plane UAV: resolve to its VkRenderTarget
                    // image (never a null BDA write) and record for present().
                    if let (Some(img), Some(v)) = (
                        vk.render_target_image(res_key),
                        vk.render_target_view(res_key),
                    ) {
                        images.push((32, v, img, true));
                        uav_bound = true;
                        vk.bump_render_target_generation(res_key);
                        crate::queue::record_compute_plane_write(res_key, 0, 0);
                        if crate::queue::is_shown_plane(res_key) {
                            crate::queue::record_compute_plane_write(res_key, desc_addr, 32);
                        }
                        continue;
                    }
                    // Non-render-target UAV: skip (BDA path handles buffers).
                    continue;
                }
                // SRV
                if max_per_stage != 0 && srv_count >= max_per_stage {
                    break 'scan;
                }
                if let Some(v) = vk.render_target_view(res_key)
                    && let Some(img) = vk.render_target_image(res_key)
                {
                    images.push((srv_count, v, img, false));
                    srv_count += 1;
                    continue;
                }
                if let Some((tw, th, vk_fmt, linear)) = crate::resource::detile_mip0(res_key as This)
                    && let Some(v) = vk.get_or_upload_sampled_image_fmt(res_key, tw, th, vk_fmt, &linear)
                {
                    // Sampled images are not render targets; no image handle to
                    // transition (they are created in SHADER_READ_ONLY layout).
                    images.push((srv_count, v, ash::vk::Image::null(), false));
                    srv_count += 1;
                }
            }
        }
        vk.alloc_current_desc_set();
        vk.queue_compute_dispatch_images(
            shader.container_hash,
            &spv.words,
            &push[..spv.push_constant_dwords as usize],
            groups,
            spv.required_subgroup_size,
            &uav_readbacks,
            &images,
        )?;
        once!(pipeline = p.name, "dispatched compute shader natively via Vulkan SPIR-V");
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn user_value_vk(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        if root == RootType::Table
            && let Some(Root::Table(handle)) = self.roots_ref(compute).get(usize::from(slot))
            && dword < 2
        {
            return (*handle >> (32 * dword)) as u32;
        }
        self.user_value(compute, slot, root, dword)
    }

    /// Maps `[addr, addr + len)` in `sparse` and copies only the committed,
    /// readable sub-ranges from title memory (skipping uncommitted or guarded
    /// holes so streamed/partially-committed allocations cannot fault).
    fn copy_committed_to_sparse(
        sparse: &crate::vk::VkSparseBackend<'_>,
        addr: u64,
        len: usize,
        import: bool,
    ) -> bool {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
        };
        if len == 0 {
            return true;
        }
        if import {
            sparse.ensure_host_imported(addr, len);
        }
        if !sparse.ensure_mapped(addr, len) {
            return false;
        }
        let mut p = addr as usize;
        let Some(end) = p.checked_add(len) else {
            return false;
        };
        while p < end {
            // SAFETY: `MEMORY_BASIC_INFORMATION` is plain data; all-zero is valid.
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: `VirtualQuery` only inspects the address and writes `info`, which is live.
            let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
            if n == 0 {
                break;
            }
            let next = (info.BaseAddress as usize)
                .saturating_add(info.RegionSize)
                .min(end);
            if next <= p {
                break;
            }
            let readable = info.State == MEM_COMMIT
                && info.Protect != 0
                && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0;
            if readable {
                let chunk = next - p;
                // SAFETY: `VirtualQuery` just confirmed `[p, p + chunk)` is `MEM_COMMIT` and readable.
                let src = unsafe { std::slice::from_raw_parts(p as *const u8, chunk) };
                if !sparse.write_mapped(p as u64, src) {
                    return false;
                }
            }
            p = next;
        }
        true
    }

    /// Rewrites "vVIE" (0x45495676) synthetic descriptor handles in the sparse
    /// BDA copy of `[addr, addr + len)` into real GFX10 V# descriptors (for
    /// buffer views) or zeros (for textures/other), and uploads the target
    /// buffer range so a native shader reads live data instead of a dangling
    /// "vVIE" VA that would GPUVM-fault. Only the sparse copy is patched; live
    /// title memory keeps "vVIE" so `descriptor::view()` still resolves it.
    fn patch_vvie_descriptors(sparse: &crate::vk::VkSparseBackend<'_>, addr: u64, len: usize) {
        const VVIE: u32 = u32::from_le_bytes(*b"vVIE");
        let mut buf = vec![0u8; len];
        if !sparse.read_mapped(addr, &mut buf) {
            return;
        }
        let dwords = len / 4;
        let mut patched = false;
        for i in 0..dwords.saturating_sub(2) {
            if u32::from_le_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap()) != VVIE {
                continue;
            }
            let handle = addr + (i * 4) as u64;
            let words: [u32; 4] = match crate::descriptor::view(handle) {
                Some(View::Constant(a, s)) => {
                    let _ = Self::upload_title_range(sparse, a, s as usize, true);
                    [a as u32, ((a >> 32) as u32) & 0xffff | (16 << 16), s, 0]
                }
                Some(ref v) => {
                    if let Some((a, l)) = crate::descriptor::host::buffer_range(v) {
                        let _ = Self::upload_title_range(sparse, a, l as usize, true);
                        let stride = crate::descriptor::host::view_stride(v).max(1);
                        let num = (l / stride as u64).max(1) as u32;
                        [a as u32, ((a >> 32) as u32) & 0xffff | (stride << 16), num, 0]
                    } else {
                        [0, 0, 0, 0]
                    }
                }
                None => [0, 0, 0, 0],
            };
            for (k, w) in words.iter().enumerate() {
                buf[i * 4 + k * 4..i * 4 + k * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            patched = true;
        }
        if patched {
            let _ = sparse.write_mapped(addr, &buf);
        }
    }

    /// Whether the 64 KiB root-table range at `addr` was already uploaded into
    /// the sparse buffer during the current presented frame. Caches the last
    /// upload per table address, so a frame's draws do not re-copy and re-scan
    /// the same 64 KiB table (and its "vVIE" patch) on every draw.
    ///
    /// shortcut: a table the title rewrites between two draws of the same
    /// presented frame is not re-uploaded; the later draws keep reading the
    /// frame's first copy of it.
    fn table_uploaded_this_frame(addr: u64) -> bool {
        use std::sync::Mutex;
        static LAST: Mutex<Option<(u64, std::collections::HashMap<u64, u64>)>> = Mutex::new(None);
        let frame = crate::queue::presented();
        let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let (last_frame, map) = g.get_or_insert_with(|| (frame, std::collections::HashMap::new()));
        if *last_frame != frame {
            map.clear();
            *last_frame = frame;
        }
        match map.get(&addr) {
            Some(&f) => f == frame,
            None => {
                map.insert(addr, frame);
                false
            }
        }
    }

    /// Maps and fills the sparse-buffer range holding the shadowed title
    /// memory region that covers `addr` (at least `len` bytes, if the region
    /// is that long), so native shaders read the title's bytes instead of
    /// zeros. Returns whether the range is mapped.
    fn upload_title_range(sparse: &crate::vk::VkSparseBackend<'_>, addr: u64, len: usize, import: bool) -> bool {
        if addr == 0 {
            return false;
        }
        let Some(s) = crate::shadow::find(addr, 1).filter(|s| s.len > 0) else {
            // Not shadowed: map it so reads are defined (zeros).
            return sparse.ensure_mapped(addr, len.max(1));
        };
        let end = (addr + len.max(1) as u64).min(s.start + s.len);
        if end <= addr {
            return sparse.ensure_mapped(addr, 1);
        }
        let n = (end - addr) as usize;
        Self::copy_committed_to_sparse(sparse, addr, n, import)
    }

    /// Compiles and caches native Vulkan Vertex+Pixel SPIR-V pipelines when
    /// Counts the distinct sampled-image (SRV) views the graphics root tables
    /// reference, so the caller can fall back to D3D12 when the device's
    /// `maxPerStageDescriptorSampledImages` is exceeded.
    fn required_sampled_images(&self) -> u32 {
        let mut seen: Vec<u32> = Vec::new();
        'outer: for root in &self.graphics {
            let Root::Table(base) = *root else { continue };
            // Same range the binder scans (offset 0..64); cap at the table size.
            for offset in 0..64u64 {
                if seen.len() as u32 >= crate::vk::GRAPHICS_MAX_SAMPLED_IMAGES {
                    break 'outer;
                }
                let view = crate::descriptor::view(base.wrapping_add(offset * 32));
                let res_key = match view {
                    Some(crate::descriptor::View::Shader(r, _))
                    | Some(crate::descriptor::View::Unordered(r, _, _)) => r,
                    _ => continue,
                };
                let k = res_key as u32;
                if !seen.contains(&k) {
                    seen.push(k);
                }
            }
        }
        seen.len() as u32
    }

    /// the backend is native Vulkan.
    fn try_prepare_native_vulkan_graphics(
        &self,
        p: &HostPipeline,
        color_format: ash::vk::Format,
        depth_format: ash::vk::Format,
    ) -> Option<(ash::vk::PipelineLayout, ash::vk::Pipeline)> {
        let vk = crate::vk::global()?;
        if crate::vk::sparse().is_none_or(|s| s.bda_base == 0) {
            return None;
        }
        if p.compute || p.stages.len() != 2 {
            return None;
        }
        // Fall back to D3D12 if the pipeline needs more sampled images than the
        // device exposes per stage or per descriptor set.
        let required_srvs = self.required_sampled_images();
        let max_per_stage = vk.graphics_max_per_stage_sampled_images();
        let max_per_set = vk.graphics_max_descriptor_set_sampled_images();
        let over = (max_per_stage != 0 && required_srvs > max_per_stage)
            || (max_per_set != 0 && required_srvs > max_per_set);
        if over {
            once!(pipeline = p.name, "native Vulkan graphics: more sampled images than the device exposes; falling back to D3D12");
            return None;
        }
        let vs = &p.stages[0].shader;
        let ps = &p.stages[1].shader;
        if vs.stage != "vertex" || ps.stage != "pixel" {
            return None;
        }
        let vs_spv = vs.spirv()?;
        let ps_spv = ps.spirv()?;
        if let Some(dir) = std::env::var_os("VICTORY_CAPTURE") {
            let spv_dir = std::path::PathBuf::from(dir).join("spirv");
            for (sh, spv) in [(vs, &vs_spv), (ps, &ps_spv)] {
                let path = spv_dir.join(format!("{}_{}.spv", sh.stage, sh.hash));
                if !path.exists() {
                    let _ = std::fs::create_dir_all(&spv_dir);
                    let bytes: Vec<u8> = spv.words.iter().flat_map(|w| w.to_le_bytes()).collect();
                    let _ = std::fs::write(&path, &bytes);
                }
            }
        }
        let _ = vk.ensure_descriptor_heap_bda(64 * 1024);
        let mut attrs: Vec<crate::vk::VertexAttr> = Vec::with_capacity(p.inputs.len());
        let mut bindings: Vec<crate::vk::VertexBinding> = Vec::new();
        // The vertex shader's SPIR-V assigns each input a `Location` equal
        // to its signature row (spirv.rs:1392), and the container's `ISG1`
        // signature names the semantic of each row. Bind each input
        // element to that row by semantic name (case-insensitive, as D3D12
        // matches) and semantic index — the index alone is not the row:
        // POSITION0, COLOR0 and TEXCOORD0 all have index 0 — skipping
        // elements the vertex shader does not read (their `Location` is
        // not in its SPIR-V) and ones that would repeat a `Location`.
        // Fall back to the enumeration index only when the signature is
        // unavailable.
        let vs_inputs = p
            .stages
            .first()
            .and_then(|s| s.shader.translated())
            .map(|t| t.vs_inputs.as_slice())
            .unwrap_or(&[]);
        let semantics = vs.vs_input_semantics();
        let mut ins: Vec<String> = Vec::with_capacity(p.inputs.len());
        for (loc, inp) in p.inputs.iter().enumerate() {
            let location = if semantics.is_empty() {
                loc as u32
            } else {
                let Some((_, _, row)) = semantics.iter().find(|(name, index, _)| {
                    name.eq_ignore_ascii_case(&inp.semantic) && *index == inp.semantic_index
                }) else {
                    continue;
                };
                if !vs_inputs.is_empty()
                    && !vs_inputs.iter().any(|vi| u32::from(vi.row) == *row)
                {
                    continue;
                }
                *row
            };
            if attrs.iter().any(|a| a.location == location) {
                continue;
            }
            let vk_fmt = crate::vk::dxgi_to_vk_format(crate::resource::pc_format(inp.format))
                .map_or(ash::vk::Format::R32G32B32A32_SFLOAT, |(f, _, _)| f);
            attrs.push(crate::vk::VertexAttr {
                location,
                binding: inp.slot,
                format: vk_fmt,
                offset: inp.offset,
            });
            ins.push(format!(
                "loc{location} slot{} off{} fmt{}->vk{} inst{}",
                inp.slot, inp.offset, inp.format, vk_fmt.as_raw(), inp.per_instance
            ));
            if !bindings.iter().any(|b| b.binding == inp.slot) {
                let stride = self
                    .vertex
                    .get(inp.slot as usize)
                    .map_or(0, |v| v.stride);
                bindings.push(crate::vk::VertexBinding {
                    binding: inp.slot,
                    stride,
                    per_instance: inp.per_instance,
                });
            }
        }
        // D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP = 5; everything else draws as a list.
        let vk_topology = if self.topology == 5 {
            ash::vk::PrimitiveTopology::TRIANGLE_STRIP
        } else {
            ash::vk::PrimitiveTopology::TRIANGLE_LIST
        };
        static PREP_LOGGED: std::sync::Mutex<Vec<[u8; 32]>> = std::sync::Mutex::new(Vec::new());
        let mut pl = PREP_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        if !pl.contains(&vs.container_hash) {
            pl.push(vs.container_hash);
            let binds: Vec<String> = bindings
                .iter()
                .map(|b| format!("binding{} stride{}", b.binding, b.stride))
                .collect();
            tracing::info!(pipeline = %p.name, inputs = ?ins, bindings = ?binds, "native Vulkan pipeline inputs");
        }
        let desc = crate::vk::GraphicsPipelineDesc {
            color_format,
            depth_format,
            topology: vk_topology,
            state: p.vk_state,
            bindings,
            attrs,
            push_dwords: 34,
        };
        vk.get_or_compile_graphics_pipeline(vs.container_hash, ps.container_hash, &vs_spv.words, &ps_spv.words, &desc)
    }

    /// Whether `VICTORY_VK_TIMING` is on (env-gated stopwatch for the native
    /// hot path, so a slow frame can be broken down without a profiler).
    fn vk_timing_on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| crate::switch::on("VICTORY_VK_TIMING"))
    }

    /// Logs each labelled section's milliseconds (first 200 marks only).
    fn vk_mark(label: &'static str, t: &mut Option<std::time::Instant>) {
        if !Self::vk_timing_on() {
            return;
        }
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if N.fetch_add(1, Ordering::Relaxed) >= 200 {
            return;
        }
        if let Some(t0) = t.take() {
            tracing::info!(label, ms = t0.elapsed().as_secs_f64() * 1000.0, "vk timing");
        }
        *t = Some(std::time::Instant::now());
    }

    /// Executes a graphics draw natively via `execute_graphics_pass`
    /// on sparse 2D color/depth `VkImageView`s.
    fn try_execute_native_vulkan_graphics(
        &self,
        p: &HostPipeline,
        vertices: u32,
        instances: u32,
        indexed_params: Option<(u32, i32, u32)>,
        first_vertex: u32,
    ) -> bool {
        let mut vt = Some(std::time::Instant::now());
        // The first 10 reasons a draw is refused (`vk::refused` counts them).
        let native_reason = |why: &str| {
            static NATIVE_REASON: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if NATIVE_REASON.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 10 {
                tracing::warn!(pipeline = p.name, reason = why, "native Vulkan draw refused");
            }
        };
        let Some(vk) = crate::vk::global() else {
            native_reason("no VkContext");
            return false;
        };
        if crate::vk::lost() {
            native_reason("device lost");
            return false;
        }
        if cfg!(feature = "diagnostics") {
            // `VICTORY_VK_SKIP_DRAW=<text>`: draws whose pipeline name holds it are dropped.
            static SKIP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
            let skip = SKIP.get_or_init(|| std::env::var("VICTORY_VK_SKIP_DRAW").ok().filter(|s| !s.is_empty()));
            if skip.as_deref().is_some_and(|t| p.name.contains(t)) {
                return true;
            }
        }
        let Some(&rt_key) = self.targets.first() else {
            native_reason("no render target");
            return false;
        };
        // Refuse a draw that needs more sampled images than the device
        // exposes per stage or per descriptor set (0 = unknown, do not block).
        let max_per_stage = vk.graphics_max_per_stage_sampled_images();
        let max_per_set = vk.graphics_max_descriptor_set_sampled_images();
        let req = self.required_sampled_images();
        if (max_per_stage != 0 && req > max_per_stage) || (max_per_set != 0 && req > max_per_set) {
            native_reason(&format!("SRV limit: req={req} per_stage={max_per_stage} per_set={max_per_set}"));
            return false;
        }
        // D3D12X RECTLIST (topology 17): expand 3 corner vertices into 6
        // (two triangles) in a sparse scratch buffer, mirroring the D3D12
        // fallback's `rectangles()` expansion.
        let rect_scratch: Option<(VertexBindings, u32)> = if self.topology == RECTANGLES
            && indexed_params.is_none()
        {
            let p_inputs: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            let rects = vertices / 3;
            let mut out: Vec<(u32, ash::vk::Buffer, u64)> = Vec::new();
            let mut ok = rects > 0;
            // Ring allocator for the expanded scratch: round each allocation up
            // to 64 bytes inside 0x2000..0xF000, flushing the graphics batch and
            // resetting when the next slot would overflow, so batched RECTLIST
            // draws / multiple slots never overwrite each other. The cursor is a
            // static so it persists across batched draws.
            static RECT_SCRATCH_NEXT: AtomicU64 = AtomicU64::new(0x2000);
            for slot in 0..32usize {
                let elems: Vec<(u32, u32)> = p
                    .inputs
                    .iter()
                    .filter(|e| e.slot as usize == slot && !e.per_instance)
                    .map(|e| (e.offset, e.format))
                    .collect();
                if elems.is_empty() {
                    continue;
                }
                let v = self.vertex[slot];
                let stride = u64::from(v.stride);
                let from = v.address + u64::from(first_vertex) * stride;
                if v.address == 0
                    || stride == 0
                    || u64::from(first_vertex + vertices) * stride > u64::from(v.size)
                {
                    ok = false;
                    break;
                }
                let Some(sp) = crate::vk::sparse() else {
                    ok = false;
                    break;
                };
                let src_len = (u64::from(rects) * 3 * stride) as usize;
                let dst_len = (u64::from(rects) * 6 * stride) as usize;
                let alloc = (dst_len as u64).div_ceil(64) * 64;
                if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_VK_RECT_BUFFER") {
                    // A plain host-visible vertex buffer instead of the sparse one.
                    let mut src = vec![0u8; src_len];
                    if !Self::upload_title_range(sp, from, src_len, true) || !sp.read_mapped(from, &mut src) {
                        ok = false;
                        break;
                    }
                    let mut dst = vec![0u8; dst_len];
                    crate::primitive::expand_rects(&src, &mut dst, stride as usize, &elems);
                    let Some((buf, off)) = vk.rect_ring_write(&dst) else {
                        ok = false;
                        break;
                    };
                    out.push((slot as u32, buf, off));
                    continue;
                }
                let mut next = RECT_SCRATCH_NEXT.load(Ordering::Relaxed);
                if next + alloc > 0xF000 {
                    let _ = vk.flush_graphics_batch();
                    next = 0x2000;
                }
                let begin = next;
                next += alloc;
                RECT_SCRATCH_NEXT.store(next, Ordering::Relaxed);
                let mut src = vec![0u8; src_len];
                if !Self::upload_title_range(sp, from, src_len, true) {
                    ok = false;
                    break;
                }
                if !sp.read_mapped(from, &mut src) {
                    ok = false;
                    break;
                }
                let mut dst = vec![0u8; dst_len];
                crate::primitive::expand_rects(&src, &mut dst, stride as usize, &elems);
                if !sp.ensure_mapped(begin, dst_len) {
                    ok = false;
                    break;
                }
                if !sp.write_mapped(begin, &dst) {
                    ok = false;
                    break;
                }
                out.push((slot as u32, sp.buffer, begin));
            }
            let _ = p_inputs;
            if ok { Some((out, rects * 6)) } else { None }
        } else {
            None
        };
        // A RECTLIST draw that could not be expanded must not run with raw,
        // unexpanded vertices.
        if self.topology == RECTANGLES && indexed_params.is_none() && rect_scratch.is_none() {
            native_reason("rectlist expansion failed");
            return false;
        }
        // Merge the scratch overrides with any remaining (e.g. instanced) slots
        // from `vbufs` rather than discarding the non-overridden ones.
        let (vertices, vbufs_override): (u32, Option<VertexBindings>) = match &rect_scratch {
            Some((scratch, count)) => {
                let mut merged: VertexBindings = scratch.clone();
                if let Some(sparse) = crate::vk::sparse() {
                    let overridden: std::collections::HashSet<u32> =
                        scratch.iter().map(|&(s, _, _)| s).collect();
                    for (slot, v) in self.vertex.iter().enumerate() {
                        let slot = slot as u32;
                        if overridden.contains(&slot) {
                            continue;
                        }
                        if v.address != 0
                            && v.size != 0
                            && Self::upload_title_range(sparse, v.address, v.size as usize, true)
                        {
                            merged.push((slot, sparse.buffer, v.address));
                        }
                    }
                }
                (*count, Some(merged))
            }
            None => (vertices, None),
        };
        let (w, h, color_fmt) = crate::resource::host_resource(rt_key as crate::object::This)
            .map(|r| {
                // SAFETY: valid D3D12 resource handle.
                let d = unsafe { r.GetDesc() };
                let vk_fmt = crate::vk::dxgi_to_vk_format(crate::resource::pc_format(d.Format.0 as u32))
                    .map_or(ash::vk::Format::R8G8B8A8_UNORM, |(f, _, _)| f);
                (d.Width.max(1) as u32, d.Height.max(1), vk_fmt)
            })
            .unwrap_or((1280, 720, ash::vk::Format::R8G8B8A8_UNORM));
        let Some((view, vw, vh)) = vk.get_or_create_render_target(rt_key, w, h, color_fmt) else {
            let fmt = color_fmt.as_raw();
            once!("native Vulkan graphics: no render target ({w}x{h} fmt {fmt})");
            native_reason(&format!("no Vk render target {w}x{h} fmt {fmt}"));
            return false;
        };
        let depth_view = if self.depth != 0 {
            vk.get_or_create_depth_target(self.depth, vw, vh, DEPTH_FORMAT).map(|(v, _, _)| v)
        } else {
            None
        };
        let depth_format = if depth_view.is_some() { DEPTH_FORMAT } else { ash::vk::Format::UNDEFINED };
        let Some((layout, pso)) = self.try_prepare_native_vulkan_graphics(p, color_fmt, depth_format) else {
            once!(pipeline = p.name, "native Vulkan graphics: pipeline not prepared");
            native_reason("pipeline not prepared (try_prepare returned None)");
            return false;
        };
        // Bind every live SRV texture from the graphics root tables into
        // DescriptorSet 0 sampled-image array (bindings 0..N-1) and the shared
        // sampler into the sampler array (bindings N..2N-1), detiling GFX10-
        // tiled memory safely via `texture::committed` + `victory_formats`.
        // N = min(GRAPHICS_MAX_SAMPLED_IMAGES, maxPerStageDescriptorSampledImages).
        let cap = {
            let per_stage = vk.graphics_max_per_stage_sampled_images();
            let per_set = vk.graphics_max_descriptor_set_sampled_images();
            let n = crate::vk::GRAPHICS_MAX_SAMPLED_IMAGES;
            let mut c = n;
            if per_stage != 0 {
                c = c.min(per_stage);
            }
            if per_set != 0 {
                c = c.min(per_set);
            }
            c
        };
        let mut bound: u32 = 0;
        let fallback_view = vk.fallback_image_view();
        // Fresh descriptor set for this draw so its image writes do not clobber
        // other draws recorded earlier in the same batch.
        vk.alloc_current_desc_set();
        let mut sampled_rt_images: Vec<ash::vk::Image> = Vec::new();
        let mut sampled_rt_keys: Vec<usize> = Vec::new();
        let mut bind_log: Vec<BindLogEntry> = Vec::new();
        // Bind SRVs in the shader's translated resource order (t.used), which
        // matches spirv.rs's ascending-rsrc binding 0..N-1, not raw table offset.
        let mut used_tex: Vec<&victory_shader::UsedResource> = p
            .stages
            .get(1)
            .and_then(|s| s.shader.translated())
            .map(|t| {
                t.used
                    .iter()
                    .filter(|u| {
                        u.root == victory_shader::RootType::Table
                            && u.kind != victory_shader::ResourceType::Sampler
                            && u.kind != victory_shader::ResourceType::Cbv
                    })
                    .collect()
            })
            .unwrap_or_default();
        used_tex.sort_by_key(|u| (u.user_data, u.table_offset_dwords));
        // A texture sampled multiple times occupies only 1 binding slot.
        used_tex.dedup_by_key(|u| (u.slot, u.table_offset_dwords));
        let mut slot = 0u32;
        Self::vk_mark("bind-srvs-prep", &mut vt);
        for u in used_tex {
            if slot >= cap {
                break;
            }
            let Some(&Root::Table(base)) = self.graphics.get(usize::from(u.slot)) else { continue };
            let off = u64::from(u.table_offset_dwords) * 4;
            let raw_view = crate::descriptor::view(base.wrapping_add(off));
            let view = raw_view
                .as_ref()
                .and_then(crate::descriptor::host::placed_texture)
                .or(raw_view);
            let res_key = match view {
                Some(crate::descriptor::View::Shader(r, _))
                | Some(crate::descriptor::View::Unordered(r, _, _)) => Some(r),
                _ => None,
            };
            // Buffers are read via BDA, not image slots; skip without consuming a slot.
            if view.as_ref().is_some_and(|v| crate::descriptor::host::buffer_range(v).is_some()) {
                continue;
            }
            let mut placed = false;
            if let Some(res_key) = res_key {
                if let Some(rt_view) = vk.render_target_view(res_key) {
                    vk.bind_sampled_image(slot, rt_view);
                    sampled_rt_keys.push(res_key);
                    if res_key != rt_key
                        && let Some(img) = vk.render_target_image(res_key)
                    {
                        sampled_rt_images.push(img);
                    }
                    placed = true;
                } else if let Some((tw, th, vk_fmt, linear)) = crate::resource::detile_mip0(res_key as This)
                    && let Some(srv_view) = vk.get_or_upload_sampled_image_fmt_ex(
                        res_key, tw, th, vk_fmt, &linear,
                        crate::texture::title_written_key(res_key),
                    )
                {
                    vk.bind_sampled_image(slot, srv_view);
                    placed = true;
                    // VICTORY_DUMP_VK_RTS: the detiled bytes a texture was
                    // uploaded from, one PPM per resource per run (4-byte
                    // RGBA-like formats only), so a wrong-channel video frame
                    // can be told apart from a wrong write into the target it
                    // lands in (docs/TODO/vk-intro-present.md).
                    if std::env::var("VICTORY_DUMP_VK_RTS").ok().as_deref() == Some("1")
                        && matches!(
                            vk_fmt,
                            ash::vk::Format::R8G8B8A8_UNORM
                                | ash::vk::Format::R8G8B8A8_SRGB
                                | ash::vk::Format::B8G8R8A8_UNORM
                                | ash::vk::Format::B8G8R8A8_SRGB
                        )
                    {
                        static DUMPED: std::sync::OnceLock<
                            std::sync::Mutex<std::collections::HashSet<usize>>,
                        > = std::sync::OnceLock::new();
                        const MAX_DUMPS: usize = 64;
                        let dumped = DUMPED
                            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
                        let mut dumped = dumped.lock().unwrap_or_else(|e| e.into_inner());
                        if dumped.len() < MAX_DUMPS && dumped.insert(res_key) {
                            let fmt = vk_fmt.as_raw();
                            let path = format!("/tmp/vk_tex/{res_key}_{tw}x{th}_fmt{fmt}.ppm");
                            let mut ppm = Vec::with_capacity(linear.len() / 4 * 3 + 16);
                            ppm.extend_from_slice(format!("P6\n{tw} {th}\n255\n").as_bytes());
                            for px in linear.as_chunks::<4>().0 {
                                ppm.extend_from_slice(&px[..3]);
                            }
                            if std::fs::create_dir_all("/tmp/vk_tex").is_ok() {
                                let _ = std::fs::write(&path, &ppm);
                                tracing::info!(res_key, tw, th, vk_fmt = fmt, path, "dumped a detiled texture");
                            }
                        }
                    }
                }
            }
            if !placed && fallback_view != ash::vk::ImageView::null() {
                vk.bind_sampled_image(slot, fallback_view);
            }
            bind_log.push((
                slot,
                u.slot,
                u.table_offset_dwords,
                res_key,
                res_key.is_some_and(|k| vk.has_render_target(k)),
                res_key
                    .and_then(|k| crate::resource::detile_mip0(k as This).map(|(w, h, f, _)| (w, h, f))),
                placed,
            ));
            bound = bound.max(slot + 1);
            slot += 1;
        }
        Self::vk_mark("sampled-textures", &mut vt);
        // Once per pipeline: how each sampled-image slot resolved, to tell a
        // texture bound from title memory from one bound from a native
        // render-target image (an offscreen pass another draw wrote).
        {
            static BIND_LOGGED: std::sync::Mutex<Vec<[u8; 32]>> = std::sync::Mutex::new(Vec::new());
            let mut bl = BIND_LOGGED.lock().unwrap_or_else(|e| e.into_inner());
            let ps_hash = p.stages[1].shader.container_hash;
            if !bl.contains(&ps_hash) {
                bl.push(ps_hash);
                let binds: Vec<String> = bind_log
                    .iter()
                    .map(|&(slot, root, off, res, rt, detile, placed)| {
                        format!(
                            "slot{slot} root{root}+{off}x4 res {res:?} rt={} detile {:?} placed={placed}",
                            u8::from(rt),
                            detile
                        )
                    })
                    .collect();
                tracing::info!(pipeline = %p.name, slots = ?binds, "native Vulkan sampled-image slots");
            }
        }
        let mut push = [0u32; 34];
        if let Some(t) = p.stages[0].shader.translated() {
            for u in &t.host.user_data {
                if (u.index as usize) < 15 {
                    push[u.index as usize] = self.user_value_vk(false, u.slot, u.root, u.dword);
                }
            }
        }
        if let Some(t) = p.stages[1].shader.translated() {
            for u in &t.host.user_data {
                if (u.index as usize) < 15 {
                    push[15 + u.index as usize] = self.user_value_vk(false, u.slot, u.root, u.dword);
                }
            }
        }
        let indexed = if let Some((first_index, vertex_offset, first_instance)) = indexed_params {
            let Some(sparse) = crate::vk::sparse() else {
                return false;
            };
            if self.index.address == 0 || !Self::upload_title_range(sparse, self.index.address, self.index.size as usize, true) {
                return false;
            }
            // DXGI_FORMAT_R32_UINT (42), else 16-bit.
            let index_type =
                if self.index.format == 42 { ash::vk::IndexType::UINT32 } else { ash::vk::IndexType::UINT16 };
            Some(crate::vk::VkIndexedDraw {
                buffer: sparse.buffer,
                offset: self.index.address,
                index_type,
                first_index,
                vertex_offset,
                first_instance,
            })
        } else {
            None
        };
        let mut vbufs: Vec<(u32, ash::vk::Buffer, u64)> = Vec::new();
        if let Some(sparse) = crate::vk::sparse() {
            push[30] = sparse.bda_base as u32;
            push[31] = (sparse.bda_base >> 32) as u32;
            // Upper 32 bits of the descriptor-heap base for 32-bit Table ptrs.
            push[32] = self
                .graphics
                .iter()
                .find_map(|r| match *r {
                    Root::Table(addr) if addr != 0 => Some((addr >> 32) as u32),
                    _ => None,
                })
                .or_else(|| {
                    (self.heaps[0] != 0)
                        .then(|| (crate::descriptor::heap(self.heaps[0] as This).start >> 32) as u32)
                })
                .unwrap_or(0);
            Self::vk_mark("index+vertex", &mut vt);
            for root in &self.graphics {
                match *root {
                    Root::View(addr) | Root::Table(addr) if addr != 0 => {
                        // A 64 KiB root table already uploaded this frame is not
                        // re-copied/re-scanned per draw (cached per address).
                        if Self::table_uploaded_this_frame(addr) {
                            continue;
                        }
                        let _ = Self::upload_title_range(sparse, addr, 65536, false);
                        if matches!(root, Root::Table(_)) {
                            Self::patch_vvie_descriptors(sparse, addr, 65536);
                        }
                    }
                    _ => {}
                }
            }
            // Buffers the tables' descriptors name (constant buffers etc.):
            // the shaders read raw descriptors from title memory and follow
            // their addresses, so those bytes must be present too.
            for stage in &p.stages {
                let Some(t) = stage.shader.translated() else {
                    continue;
                };
                for r in t.used.iter().filter(|r| r.root == RootType::Table) {
                    if r.kind == ResourceType::Sampler {
                        continue;
                    }
                    let Some(Root::Table(table)) = self.graphics.get(usize::from(r.slot)) else {
                        continue;
                    };
                    let desc_addr = table + u64::from(r.table_offset_dwords) * 4;
                    let range = match crate::descriptor::view(desc_addr) {
                        Some(View::Constant(addr, size)) => Some((addr, u64::from(size))),
                        Some(ref v) => crate::descriptor::host::buffer_range(v),
                        None => None,
                    };
                    if let Some((addr, len)) = range {
                        let _ = Self::upload_title_range(sparse, addr, len as usize, true);
                        // The title's table holds our `vVIE` records, not
                        // hardware descriptors: patch the sparse copy with
                        // the address and size the shader decodes.
                        let words = [addr as u32, (addr >> 32) as u32 & 0xffff, len as u32, 0];
                        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                        let _ = sparse.write_mapped(desc_addr, &bytes);
                    }
                }
            }
            for (slot, v) in self.vertex.iter().enumerate() {
                if v.address != 0 && v.size != 0 && Self::upload_title_range(sparse, v.address, v.size as usize, true) {
                    vbufs.push((slot as u32, sparse.buffer, v.address));
                }
            }
        }
        Self::vk_mark("tables+cbv+vertex", &mut vt);
        static DBG_DRAWS: AtomicU64 = AtomicU64::new(0);
        if DBG_DRAWS.fetch_add(1, Ordering::Relaxed) < 6
            && let Some(sparse) = crate::vk::sparse()
        {
            let mut roots_text = String::new();
            for (i, r) in self.graphics.iter().enumerate() {
                use std::fmt::Write as _;
                let _ = match *r {
                    Root::View(a) => write!(roots_text, " [{i}] view {a:#x}"),
                    Root::Table(a) => write!(roots_text, " [{i}] table {a:#x}"),
                    _ => write!(roots_text, " [{i}] other"),
                };
            }
            let dump = |name: &str, addr: u64, len: usize| {
                let mut b = vec![0u8; len];
                let ok = sparse.read_mapped(addr, &mut b);
                let words: Vec<u32> = b.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
                tracing::info!(name, addr = format_args!("{addr:#x}"), ok, words = ?words, "native Vulkan graphics data");
                words
            };
            tracing::info!(roots = %roots_text, topology = self.topology, "native Vulkan graphics roots");
            let ps_addr = u64::from(push[23]) | (u64::from(push[24]) << 32);
            let w = dump("ps user table", ps_addr, 32);
            if w.len() >= 2 {
                let buf = u64::from(w[0]) | (u64::from(w[1] & 0xffff) << 32);
                dump("ps cbuffer +32", buf + 32, 32);
                let sh = crate::shadow::find(buf, 1).map(|s| (s.start, s.len));
                // Diagnostics only: skip null/zero buffers (the title may not have
                // filled the cbuffer yet).
                if buf != 0 {
                    // SAFETY: diagnostics only; `buf` is non-null title memory, read unaligned.
                    let raw: [u32; 24] = unsafe { (buf as *const [u32; 24]).read_unaligned() };
                    tracing::info!(buf = format_args!("{buf:#x}"), shadow = ?sh, raw = ?raw, "native Vulkan graphics cbuffer source");
                } else {
                    tracing::info!(buf = format_args!("{buf:#x}"), shadow = ?sh, "native Vulkan graphics cbuffer source (null)");
                }
            }
            for &(slot, _, addr) in &vbufs {
                tracing::info!(slot, "native Vulkan graphics vertex slot");
                dump("vertex buffer", addr, 64);
            }
            for i in &p.inputs {
                tracing::info!(slot = i.slot, offset = i.offset, format = i.format, "native Vulkan graphics input");
            }
        }
        Self::vk_mark("pre-execute", &mut vt);
        let ok = vk.execute_graphics_pass(&crate::vk::GraphicsPass {
            layout,
            pipeline: pso,
            color_view: view,
            depth_view,
            width: vw,
            height: vh,
            push_constants: &push,
            vertex_count: vertices,
            instance_count: instances,
            indexed,
            vertex_buffers: vbufs_override.as_ref().unwrap_or(&vbufs),
            sampled_rt_images: &sampled_rt_images,
        });
        Self::vk_mark("execute_graphics_pass", &mut vt);
        if ok {
            crate::vk::journal::draw(&p.name, rt_key);
        }
        // A draw that samples another pass's offscreen render target and
        // renders into a shown plane composes that target into the plane
        // (the Bink intro video into the swapchain plane). Make the transfer
        // explicit with a native blit as well, so the plane really receives
        // the content even where reading a native render target as a sampled
        // image does not produce it.
        // `VICTORY_VK_NO_COMPOSE_BLIT` (diagnostics) turns this blit off.
        if ok
            && !(cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_VK_NO_COMPOSE_BLIT"))
            && crate::queue::is_shown_plane(rt_key)
            && let Some(&src) = sampled_rt_keys
                .iter()
                .find(|&&k| k != rt_key && vk.has_render_target(k) && !crate::queue::is_shown_plane(k))
            && vk.render_target_dims(src) == Some((vw, vh))
        {
            let dfmt = vk.render_target_fmt(rt_key).unwrap_or(color_fmt);
            static COMPOSE_BLIT: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if vk.copy_render_target(src, rt_key, vw, vh, dfmt)
                && COMPOSE_BLIT.fetch_add(1, Ordering::Relaxed) < 20
            {
                Self::vk_mark("compose_blit", &mut vt);
                tracing::info!(
                    pipeline = %p.name,
                    src,
                    rt_key,
                    "native Vulkan offscreen RT blitted into the shown plane after a composing draw"
                );
            }
        }
        // Diagnostic: a draw that sampled another pass's render-target image
        // composes it; read the target back right after it, before later
        // draws of the frame cover it, to tell a broken sample from one a
        // later draw hides.
        if ok
            && !sampled_rt_images.is_empty()
            && std::env::var("VICTORY_DUMP_VK_RTS").ok().as_deref() == Some("1")
        {
            static COMPOSITE_DUMPS: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            // Sample at most once per 25 frames (250/275 stay covered) so a
            // dump run's per-draw flush + 33 MB readback does not dominate the
            // frame cost being measured.
            let sampled_frame = crate::queue::presented() >= 230 && crate::queue::presented().is_multiple_of(25);
            if sampled_frame && COMPOSITE_DUMPS.fetch_add(1, Ordering::Relaxed) < 300
            {
                let _ = vk.flush_graphics_batch();
                if let Some((rgba, w, h)) = vk.readback_render_target(rt_key) {
                    let lit = rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                        .count();
                    let colors = rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|p| (p[0], p[1], p[2]))
                        .collect::<std::collections::HashSet<_>>()
                        .len();
                    tracing::info!(
                        frame = crate::queue::presented(),
                        pipeline = %p.name,
                        depth = self.depth,
                        w,
                        h,
                        lit,
                        colors,
                        push = ?&push[..],
                        first = ?&rgba[..rgba.len().min(8)],
                        "native Vulkan target after composing draw"
                    );
                }
            }
        }
        if crate::queue::is_shown_plane(rt_key) && (24..=40).contains(&crate::queue::presented()) {
            let _ = vk.flush_graphics_batch();
            if let Some((rgba, w, h)) = vk.readback_render_target(rt_key) {
                let lit = rgba.as_chunks::<4>().0.iter().filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0).count();
                tracing::info!(
                    frame = crate::queue::presented(),
                    kind = "draw",
                    pipeline = %p.name,
                    topology = self.topology,
                    completes_rects = self.completes_rectangles(),
                    vertices,
                    w,
                    h,
                    lit,
                    first = ?&rgba[..rgba.len().min(8)],
                    "native Vulkan plane after draw"
                );
            }
        }
        static NATIVE_DRAWS: AtomicU64 = AtomicU64::new(0);
        if ok {
            crate::queue::set_last_graphics_rt(rt_key);
            vk.mark_render_target_dirty(rt_key);
        }
        let n = NATIVE_DRAWS.fetch_add(1, Ordering::Relaxed);
        if n < 20 || n.is_multiple_of(2000) {
            tracing::info!(
                n,
                ok,
                pipeline = %p.name,
                vertices,
                instances,
                vw,
                vh,
                vbufs = vbufs.len(),
                push = ?&push[..],
                "native Vulkan graphics draw"
            );
        }
        ok
    }

    /// Runs a dispatch of `x` by `y` by `z` groups with the host pipeline `p`.
    fn dispatch_with(&mut self, list: &HostList, p: &HostPipeline, [x, y, z]: [u32; 3]) {
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        let native = self.try_dispatch_native_vulkan(p, [x, y, z]);
        let Err(why) = native else {
            return;
        };
        if crate::vk::active() {
            crate::vk::refused::dispatch(&p.name, why);
            return;
        }
        // Diagnostic: identified the swapchain plane writer as compute pipeline
        // [compute 4763147331717b20] (dispatch 480x270, the FSR upscale/composite).
        // Disabled: `view()` dereferences the descriptor-table GPU VA, which can fault.
        // for root in &self.compute {
        //     if let Root::Table(table) = *root {
        //         for off in 0..8u64 {
        //             if let Some(crate::descriptor::View::Unordered(res, _, _)) =
        //                 crate::descriptor::view(table.wrapping_add(off * 32))
        //             {
        //                 if crate::queue::is_shown_plane(res as usize) {
        //                     static COMPUTE_PLANE: std::sync::atomic::AtomicUsize =
        //                         std::sync::atomic::AtomicUsize::new(0);
        //                     if COMPUTE_PLANE.fetch_add(1, Ordering::Relaxed) < 10 {
        //                         tracing::info!(res = res as usize, pipeline = %p.name, x, y, z, "swapchain plane bound as compute UAV");
        //                     }
        //                 }
        //             }
        //         }
        //     }
        // }
        #[cfg(feature = "diagnostics")]
        list.note_writer(|| self.writer_text(&format!("dispatch {x}x{y}x{z}")));
        if !self.bind(list, p, true) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "dispatch", &self.written_text());
            return;
        }
        #[cfg(feature = "diagnostics")]
        {
            let _part = crate::copystat::rec(crate::copystat::Rec::Probes);
            list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
            self.probe_small(list, true);
            self.probe_window(list);
            self.probe_count(list, [x, y, z], None, None, true);
            self.probe_when(list, true);
            self.probe_writers(list, true);
        }
        // SAFETY: an open list with everything set.
        list.gpu_op();
        // SAFETY: `list` is open with the pipeline and roots bound by `prepare_for`.
        unsafe { list.list.Dispatch(x, y, z) };
        #[cfg(feature = "diagnostics")]
        {
            let _part = crate::copystat::rec(crate::copystat::Rec::Probes);
            self.probe_written(list);
        }
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
    }

    /// Diagnostics: `kind` and the bound pipeline's shader hashes, the
    /// writer [`HostList::note_writer`] names. Unlike [`State::op_text`] it
    /// looks up no copies: it runs before `bind`, which may still refuse.
    #[cfg(feature = "diagnostics")]
    fn writer_text(&self, kind: &str) -> String {
        let hashes = crate::pipeline::host_pipeline(self.pipeline as This)
            .map(|p| p.stages.iter().map(|s| s.shader.hash.as_str()).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        format!("{kind} [{hashes}]")
    }

    /// The bound compute pipeline's thread-group size, from its program's
    /// container; `None` without one.
    pub(crate) fn compute_group(&self) -> Option<[u32; 3]> {
        let p = crate::pipeline::host_pipeline(self.pipeline as This).filter(|p| p.compute)?;
        victory_shader::emit::group_threads(&p.stages.first()?.translated().host.dxil)
    }

    /// The bound pipeline's name (its shaders), for diagnostics.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn pipeline_name(&self) -> String {
        crate::pipeline::host_pipeline(self.pipeline as This).map(|p| p.name.to_string()).unwrap_or_default()
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in t.host.user_data.iter().filter(|u| !is_root_view(u)) {
                let v = self.user_value(compute, u.slot, u.root, u.dword);
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                    // A slot the host never made: what the title's memory
                    // holds there (our record, zeros, or words it wrote itself).
                    if slot == "null" && self.heaps[0] != 0 {
                        let at = crate::descriptor::heap(self.heaps[0] as This).start + u64::from(index) * 32;
                        let mut words = [0u8; 32];
                        if crate::host::read_into(at as *const u8, &mut words) {
                            let w: Vec<u32> =
                                words.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                            let _ = write!(text, " (title words {w:x?}");
                            if let Some(view) = crate::descriptor::view(at) {
                                let _ = write!(text, ": {}", describe(Some(&view)));
                            }
                            let _ = write!(text, ")");
                        }
                    }
                }
            }
            let viewed = t.host.user_data.iter().filter(|u| is_root_view(u)).map(|u| u.slot);
            let slots: std::collections::BTreeSet<u8> =
                stage.root_cbvs.iter().chain(&stage.root_srvs).map(|r| r.0).chain(viewed).collect();
            for slot in slots {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    // Its first dwords (a vertex stream header, say).
                    let mut head = [0u8; 16];
                    let head = crate::host::read_into(*address as *const u8, &mut head)
                        .then(|| head.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect::<Vec<_>>());
                    let _ = write!(text, " root{slot}={address:#x} host {host:x?} head {head:x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute {
            text.push_str(&self.bound_text());
        }
        text
    }

    /// The render targets and depth bound now, each with its console memory
    /// (diagnostics).
    #[cfg(feature = "diagnostics")]
    fn bound_text(&self) -> String {
        let mem = |r: usize| crate::resource::texture_memory(r as This).map_or(0, |(p, _)| p as u64);
        let targets: Vec<String> = self.targets.iter().map(|&t| format!("{t:#x} mem {:#x}", mem(t))).collect();
        format!(" targets {targets:?} depth {:#x} mem {:#x}", self.depth, mem(self.depth))
    }

    /// In a listed frame, what a compute call that cannot run would have
    /// written: each unordered-access view its program reads from the bound
    /// compute roots, and the heap slots its table user data names. Empty in
    /// other frames; says so if no translation is made (diagnostics).
    #[cfg(feature = "diagnostics")]
    fn written_text(&self) -> String {
        use std::fmt::Write;
        if !crate::capture::listed(crate::queue::presented() + 1) {
            return String::new();
        }
        let Some((hash, t)) = crate::pipeline::compute_translation(self.pipeline as This) else {
            return " writes unknown (no compute translation made)".into();
        };
        let mut text = format!(" writes of {hash}:");
        for u in t.used.iter().filter(|u| u.kind == ResourceType::Uav) {
            let what = match (u.root, self.roots_ref(true).get(usize::from(u.slot))) {
                (RootType::Table, Some(Root::Table(table))) => {
                    describe(crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4).as_ref())
                }
                (_, root) => format!("{root:?}"),
            };
            let _ = write!(text, " [s{}+{}: {what}]", u.slot, u.table_offset_dwords);
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for u in t.host.user_data.iter().filter(|u| u.root == RootType::Table && !is_root_view(u)) {
            if !matches!(self.roots_ref(true).get(usize::from(u.slot)), Some(Root::Table(_))) {
                continue;
            }
            let index = self.user_value(true, u.slot, u.root, u.dword) / 32;
            if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                let _ = write!(text, " u{} [heap {index}: {slot}]", u.index);
            }
        }
        text
    }

    /// Runs a mesh dispatch of `x` groups on the host (the title's mesh
    /// programs are one-dimensional).
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, x: u32) {
        if let Some(&rt) = self.targets.first()
            && crate::queue::is_shown_plane(rt)
        {
            static MESH_PLANE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if MESH_PLANE.fetch_add(1, Ordering::Relaxed) < 10 {
                let pname = crate::pipeline::host_pipeline(self.pipeline as This).map(|p| p.name.as_str());
                tracing::info!(rt, x, ?pname, "swapchain plane drawn via dispatch_mesh");
            }
        }
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", x, 0);
        #[cfg(feature = "diagnostics")]
        if crate::budget::skip_draw(None) {
            return;
        }
        let emulated = crate::pipeline::host_pipeline(self.pipeline as This).and_then(|p| p.emulated.as_deref());
        let ran = if let Some(e) = emulated {
            let ran = self.dispatch_mesh_emulated(list, e, x);
            if ran {
                DRAWN.fetch_add(1, Ordering::Relaxed);
            }
            ran
        } else {
            self.prepare_for(list, false, true)
            // The pipeline may have become ready while it was bound: only a
            // native mesh pipeline takes `DispatchMesh` (on a host without
            // mesh shaders the call spoils the list, whose close then fails).
            && crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.mesh && p.emulated.is_none())
            && match list.list.cast::<ID3D12GraphicsCommandList6>() {
                Ok(l6) => {
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| self.op_text(format!("mesh {x}"), false));
                    // SAFETY: an open list with everything set.
                    list.gpu_op();
                    // SAFETY: `l6` is the open host list with the mesh pipeline bound.
                    unsafe { l6.DispatchMesh(x, 1, 1) };
                    DRAWN.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(_) => {
                    not_run("the host list has no DispatchMesh");
                    false
                }
            }
        };
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "mesh", &self.bound_text());
        }
    }

    /// A mesh dispatch of `x` groups through an emulated mesh pipeline
    /// (`pipeline::host`, module notes; [`crate::mesh::run_direct`]).
    fn dispatch_mesh_emulated(&mut self, list: &HostList, e: &crate::pipeline::host::EmulatedMesh, x: u32) -> bool {
        let (Some(scratch), Some(layout)) = (crate::mesh::scratch(), self.mesh_layout(e)) else {
            not_run("no mesh scratch or scratch parameters");
            return false;
        };
        // The most groups a mesh dispatch takes (as the indirect clamp's).
        const MOST: u32 = 65_535;
        if x > MOST {
            once!("a mesh dispatch of more than 65,535 groups cut to 65,535");
        }
        let per_chunk = crate::mesh::groups_per_chunk(e.stride, e.max_vertices, e.max_primitives);
        let ran = crate::mesh::run_direct(list, scratch, &layout, (x.min(MOST), per_chunk), |compute| {
            self.bind_mesh_pass(list, e, compute)
        });
        // The title's topology again, and its index buffer at its next
        // indexed draw (`prepare` sets that every time).
        self.set_topology(list, self.topology);
        ran
    }

    /// An emulated mesh pipeline's compute pass (`compute`: its title root
    /// arguments are the graphics ones) or draw pass, bound.
    fn bind_mesh_pass(&mut self, list: &HostList, e: &crate::pipeline::host::EmulatedMesh, compute: bool) -> bool {
        if !compute {
            return self.prepare_for(list, false, true);
        }
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        // Something of ours may have bound its own compute pipeline.
        (self.host_pipeline, self.host_roots[1]) = (0, 0);
        self.mesh_pass = true;
        #[cfg(feature = "diagnostics")]
        list.note_writer(|| self.writer_text("mesh pass"));
        let bound = self.bind(list, &e.compute, true);
        self.mesh_pass = false;
        #[cfg(feature = "diagnostics")]
        if bound {
            list.note_op(|| self.op_text("emulated mesh: compute pass".to_owned(), false));
        }
        bound
    }

    /// The scratch layout of the bound emulated mesh pipeline `e`.
    fn mesh_layout(&self, e: &crate::pipeline::host::EmulatedMesh) -> Option<crate::mesh::Layout> {
        let draw = crate::pipeline::host_pipeline(self.pipeline as This)?;
        let (&[vertices, triangles, first], &[drawn]) = (&e.compute.scratch[..], &draw.scratch[..]) else {
            return None;
        };
        Some(crate::mesh::Layout {
            stride: e.stride,
            max_vertices: e.max_vertices,
            max_primitives: e.max_primitives,
            compute: [vertices, triangles, first],
            draw: drawn,
        })
    }

    /// Indirect mesh dispatches through an emulated mesh pipeline
    /// ([`crate::mesh::run_indirect`], which bounds them): `max` records
    /// `stride` bytes apart at host address `args`, their count at `count`
    /// if given.
    fn execute_mesh_emulated(
        &mut self,
        list: &HostList,
        e: &crate::pipeline::host::EmulatedMesh,
        (args, count): (u64, Option<u64>),
        (stride, max): (u32, u32),
    ) -> bool {
        let (Some(scratch), Some(layout), Some((dispatches, draws))) =
            (crate::mesh::scratch(), self.mesh_layout(e), e.signatures.as_ref())
        else {
            not_run("no mesh scratch, scratch parameters or indirect signatures");
            return false;
        };
        // Timing probe: what the emulated mesh path costs the frame.
        #[cfg(feature = "diagnostics")]
        {
            static NONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            // Or `VICTORY_ALTERNATE=probe_mesh`, by turns.
            if *NONE.get_or_init(|| std::env::var("VICTORY_PROBE_NO_MESH").is_ok_and(|v| v.trim() == "1"))
                || !crate::switch::kept("probe_mesh")
            {
                return true;
            }
        }
        if crate::switch::kept("mesh_batch") {
            // Run with the calls after it, up to the next other command
            // (`State::flush_mesh`).
            let slots: u32 = self.mesh_queue.iter().map(|c| crate::mesh::slots(c.records.1)).sum();
            if self.mesh_queue.len() >= MESH_BATCH || slots + crate::mesh::slots(max) > crate::mesh::RECORDS {
                self.flush_mesh(list);
            }
            self.mesh_queue.push(MeshCall {
                pipeline: self.pipeline,
                heaps: self.heaps,
                graphics: self.graphics.clone(),
                stencil_ref: self.stencil_ref,
                args: (args, count),
                records: (stride, max),
            });
            return true;
        }
        let ran = crate::mesh::run_indirect(
            list,
            scratch,
            &layout,
            (dispatches, draws),
            (args, count),
            (stride, max),
            |compute| self.bind_mesh_pass(list, e, compute),
        );
        if let Err(e) = ran {
            not_run_unless_named(e);
        }
        self.set_topology(list, self.topology);
        ran.is_ok()
    }

    /// Runs the emulated indirect mesh calls left waiting
    /// ([`State::execute_mesh_emulated`]) as one batch
    /// (`crate::mesh::run_batch`), each pass bound with the title state of
    /// its call. Called before anything else is recorded into the list.
    #[track_caller]
    pub(crate) fn flush_mesh(&mut self, list: &HostList) {
        if self.mesh_queue.is_empty() {
            return;
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::mesh_flush(std::panic::Location::caller(), self.mesh_queue.len() as u64);
        let queue = std::mem::take(&mut self.mesh_queue);
        let Some(scratch) = crate::mesh::scratch() else {
            return;
        };
        let live = (self.pipeline, self.heaps, std::mem::take(&mut self.graphics));
        let mut found = Vec::with_capacity(queue.len());
        for (i, q) in queue.iter().enumerate() {
            self.pipeline = q.pipeline;
            let e = crate::pipeline::host_pipeline(q.pipeline as This).and_then(|p| p.emulated.as_deref());
            match (e, e.and_then(|e| self.mesh_layout(e)), e.and_then(|e| e.signatures.as_ref())) {
                (Some(e), Some(layout), Some(signatures)) => found.push((i, e, layout, signatures)),
                _ => not_run("no mesh scratch parameters or indirect signatures"),
            }
        }
        let calls: Vec<crate::mesh::Indirect> = found
            .iter()
            .map(|(i, _, layout, (dispatches, draws))| crate::mesh::Indirect {
                layout,
                signatures: (dispatches, draws),
                args: queue[*i].args,
                records: queue[*i].records,
            })
            .collect();
        let results = crate::mesh::run_batch(list, scratch, &calls, |k, compute| {
            let (i, e, ..) = found[k];
            let q = &queue[i];
            (self.pipeline, self.heaps) = (q.pipeline, q.heaps);
            self.graphics.clone_from(&q.graphics);
            if !compute {
                stencil_ref(list, q.stencil_ref);
            }
            self.bind_mesh_pass(list, e, compute)
        });
        for e in results.into_iter().filter_map(Result::err) {
            not_run_unless_named(e);
        }
        (self.pipeline, self.heaps, self.graphics) = live;
        stencil_ref(list, self.stencil_ref);
        // The converters bound a compute pipeline of their own.
        (self.host_pipeline, self.host_roots[1]) = (0, 0);
        self.set_topology(list, self.topology);
    }

    /// The title sets the stencil reference: recorded now, or, while
    /// emulated mesh calls wait, with them and after them
    /// ([`State::flush_mesh`]).
    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        self.stencil_ref = reference;
        if self.mesh_queue.is_empty() {
            stencil_ref(list, reference);
        }
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute && !self.mesh_pass {
            &self.compute
        } else {
            &self.graphics
        }
    }

    fn table_entry(&mut self, list: &HostList, u: &UsedResource, compute: bool) {
        let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return;
        };
        let table = *table;
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        // SAFETY: descriptor slot in title memory; checking the 12-byte header
        // avoids re-locking HEAPS/HostHeap/SHADOW when unchanged at `table_gen`.
        let hdr = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let kind_key: u8 = match u.kind {
            ResourceType::Cbv => 0,
            ResourceType::Srv => 1,
            ResourceType::Uav => 2,
            ResourceType::Sampler => 3,
            ResourceType::Other(n) => 4u8.saturating_add(n),
        };
        let key = (u.slot, table, u.table_offset_dwords, kind_key);
        if self.table_cache.get(&key) == Some(&(hdr, self.table_gen)) {
            return;
        }
        let Some(heap) = self.heap_of(handle) else {
            return;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
            return;
        };
        if let Some(view) = host.mirror(index, handle, true) {
            readable(list, u, &view, true);
            self.table_cache.insert(key, (hdr, self.table_gen));
        }
    }

    /// The descriptors a shader reads through tables, made from the
    /// title's slots. Constant buffers there are raw views of their data
    /// (translated shaders read them so: the host wants constant buffer
    /// views 256-byte aligned, the console only 16), brought up to date at
    /// submission like other buffer views. Returns the byte offsets of
    /// tables made afresh in dynamic slots, by root parameter.
    ///
    /// Within a list, the same table holding the same descriptors is made
    /// once.
    fn tables(&mut self, list: &HostList, used: &[UsedResource], compute: bool) -> Vec<(u8, u32)> {
        #[cfg(feature = "diagnostics")]
        let _part = crate::copystat::rec(crate::copystat::Rec::Tables);
        let tables = |u: &&UsedResource| u.root == RootType::Table;
        #[cfg(feature = "diagnostics")]
        let slots_part = crate::copystat::rec(crate::copystat::Rec::TablesSlots);
        let roots = self.roots_ref(compute);
        // Group table slots once instead of scanning `used` and locking `HEAPS`
        // three times per draw.
        let mut slots: [(u8, u64, u32, bool); 16] = [(0, 0, 0, false); 16];
        let mut slot_count = 0usize;
        let mut has_fresh = false;
        for u in used.iter().filter(tables) {
            let Some(&Root::Table(table)) = roots.get(usize::from(u.slot)) else {
                continue;
            };
            let entry_idx = u.table_offset_dwords / 8 + 1;
            let pos = slots[..slot_count].iter().position(|s| s.0 == u.slot);
            if let Some(i) = pos {
                if entry_idx > slots[i].2 {
                    slots[i].2 = entry_idx;
                }
            } else if slot_count < slots.len() {
                slots[slot_count] = (u.slot, table, entry_idx, false);
                slot_count += 1;
            }
        }
        if slot_count == 0 {
            return Vec::new();
        }
        for s in &mut slots[..slot_count] {
            let Some(heap) = self.heap_of(s.1) else {
                continue;
            };
            if let Some(host) = heap.host() {
                let end = s.1 + u64::from(s.2.saturating_sub(1)) * 32;
                if let Some(index) = heap.index(end)
                    && index >= host.count()
                {
                    #[cfg(feature = "diagnostics")]
                    crate::descriptor::host::census::PAST_TABLES
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    s.3 = true;
                    has_fresh = true;
                } else if let Some(base) = heap.index(s.1) {
                    let rkey = (s.0, s.1, s.2);
                    if self.read_table_cache.get(&rkey) != Some(&self.table_gen) {
                        host.read_through_table(base, s.2);
                        self.read_table_cache.insert(rkey, self.table_gen);
                    }
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        drop(slots_part);
        for u in used.iter().filter(tables) {
            let is_fresh = slots[..slot_count].iter().any(|s| s.0 == u.slot && s.3);
            if !is_fresh {
                #[cfg(feature = "diagnostics")]
                let _entry = crate::copystat::rec(crate::copystat::Rec::TablesEntries);
                self.table_entry(list, u, compute);
            }
        }
        if !has_fresh {
            return Vec::new();
        }
        #[cfg(feature = "diagnostics")]
        let _fresh_part = crate::copystat::rec(crate::copystat::Rec::TablesFresh);
        let mut fresh: Vec<u8> = slots[..slot_count]
            .iter()
            .filter(|s| s.3)
            .map(|s| s.0)
            .collect();
        fresh.sort_unstable();
        let mut made = Vec::new();
        for slot in fresh {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                continue;
            };
            let entries: Vec<&UsedResource> = used
                .iter()
                .filter(tables)
                .filter(|u| u.slot == slot)
                .collect();
            let Some(heap) = self.heap_of(table) else {
                continue;
            };
            let Some(host) = heap.host() else {
                continue;
            };
            let n = entries
                .iter()
                .map(|u| u.table_offset_dwords / 8 + 1)
                .max()
                .unwrap_or(1);
            // What the table's entries hold (record words), in the heap.
            let heap_key = std::ptr::from_ref(heap) as usize;
            let words: Box<[u32]> = (0..n)
                .flat_map(|k| {
                    let at = table + u64::from(k) * 32;
                    // SAFETY: a descriptor slot in title memory.
                    unsafe { (at as *const [u32; 3]).read_unaligned() }
                })
                .collect();
            if let Some(base) = heap.index(table) {
                #[cfg(feature = "diagnostics")]
                crate::descriptor::host::past::note(base, n, entries.len(), &words);
                host.tabled(base, n);
            }
            let key = (heap_key, words);
            if let Some(&first) = self.fresh_tables.get(&key) {
                for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                    let handle = table + u64::from(u.table_offset_dwords) * 4;
                    if let Some(view) = crate::descriptor::view(handle) {
                        readable(list, u, &view, true);
                    }
                }
                made.push((slot, first * 32));
                continue;
            }
            let Some(first) = host.dynamic(n) else {
                // Without its fresh table the shader would read the title's
                // slots, which for constant buffer tables hold no constant
                // view: a texture or null descriptor read as a buffer gives
                // a wild address on AMD and the device is removed (#59). The
                // draw or dispatch is dropped instead.
                self.table_failed = true;
                continue;
            };
            self.hold(heap_key, first, n, Use::Tables);
            #[cfg(feature = "diagnostics")]
            held::twin(true, &key, n);
            // The whole range: a shader may index past the entries its
            // used-resource list names (descriptor arrays).
            for k in 0..n {
                let index = first + k;
                let used = entries.iter().find(|u| u.table_offset_dwords / 8 == k);
                match crate::descriptor::view(table + u64::from(k) * 32) {
                    Some(view) => {
                        host.make_at(index, &view);
                        if let Some(u) = used {
                            readable(list, u, &view, true);
                        }
                    }
                    None => {
                        host.make_null(index);
                        if used.is_some() {
                            once!(slot, "a table entry without a view");
                        }
                    }
                }
            }
            self.fresh_tables.insert(key, first);
            made.push((slot, first * 32));
        }
        made
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_resource(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// In a listed frame: each small buffer (64 bytes at most) the draw's
    /// tables name, as title memory now and as its host copy when the list
    /// is submitted (before the GPU runs it) and after it has run.
    #[cfg(feature = "diagnostics")]
    fn probe_small(&self, list: &HostList, compute: bool) {
        if !crate::capture::listed(crate::queue::presented() + 1) {
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        for stage in &p.stages {
            for u in &stage.translated().used {
                let (RootType::Table, Some(Root::Table(table))) =
                    (u.root, self.roots_ref(compute).get(usize::from(u.slot)))
                else {
                    continue;
                };
                let Some(view) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                    continue;
                };
                let range = match view {
                    View::Constant(address, size) => Some((address, u64::from(size))),
                    ref v => crate::descriptor::host::buffer_range(v),
                };
                // Table buffers too, not only heap views (`describe`), for
                // `VICTORY_DUMP_BUFFERS=*:<bytes>`.
                if let Some((at, len)) = range {
                    crate::capture::note_buffer(at, len);
                }
                // Programs `VICTORY_PROBE_READS` lists: every table buffer,
                // summed up (`Shadow::peek_summary`).
                let listed = probed_reads(&stage.shader.hash);
                let most = if listed { 4096 } else { 64 };
                let Some((at, len)) = range.filter(|r| r.1 <= most || listed) else {
                    continue;
                };
                let Some(shadow) = crate::shadow::find(at, len.min(most)) else { continue };
                let who = format!("{} {:?} s{}+{} {at:#x}+{len}", stage.shader.hash, u.kind, u.slot, u.table_offset_dwords);
                let (s, w) = (shadow.clone(), who.clone());
                if listed {
                    list.defer_host(move || tracing::info!(target: "victory_gpu::trace", "read {w} at submission: {}", s.peek_summary(at, len)));
                    list.defer_after(move || tracing::info!(target: "victory_gpu::trace", "read {who} after the list: {}", shadow.peek_summary(at, len)));
                    continue;
                }
                list.defer_host(move || tracing::info!(target: "victory_gpu::trace", "small {w} at submission: {}", s.peek(at, len)));
                list.defer_after(move || tracing::info!(target: "victory_gpu::trace", "small {who} after the list: {}", shadow.peek(at, len)));
            }
        }
    }

}

/// Whether `VICTORY_PROBE_READS` (comma-separated shader hashes) lists
/// `hash` (diagnostics).
#[cfg(feature = "diagnostics")]
fn probed_reads(hash: &str) -> bool {
    static LISTED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LISTED
        .get_or_init(|| {
            std::env::var("VICTORY_PROBE_READS")
                .unwrap_or_default()
                .split(',')
                .map(|h| h.trim().to_owned())
                .filter(|h| !h.is_empty())
                .collect()
        })
        .iter()
        .any(|h| h == hash)
}

impl State {
    /// With `VICTORY_PROBE_WINDOW=<hash>:<user data index>[:big]`, in a listed
    /// frame: for a dispatch of that program, each table buffer over 64 bytes
    /// as title memory and as its host copy at the submission, at the byte
    /// offset the user data holds (the loop counts of `a1f6cdf8874960a9`
    /// live there). Words in hex. With `:big`, in every frame, and only for
    /// a dispatch whose loop counts (the dwords at +4 and +0x374) are over
    /// 4096 in the title or the copy, or whose window lies past the view.
    #[cfg(feature = "diagnostics")]
    fn probe_window(&self, list: &HostList) {
        use std::fmt::Write as _;
        // Read once: this runs before every dispatch.
        static SPEC: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let Some(spec) = SPEC.get_or_init(|| std::env::var("VICTORY_PROBE_WINDOW").ok()) else { return };
        let mut parts = spec.split(':');
        let (Some(hash), Some(index)) = (parts.next(), parts.next()) else { return };
        let big = parts.next() == Some("big");
        if !big && !crate::capture::listed(crate::queue::presented() + 1) {
            return;
        }
        let Ok(index) = index.trim().parse::<u32>() else { return };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        for stage in &p.stages {
            if stage.shader.hash != hash.trim() {
                continue;
            }
            let t = stage.translated();
            let Some(u) = t.host.user_data.iter().find(|u| u.index == index) else { continue };
            let off = u64::from(self.user_value(true, u.slot, u.root, u.dword));
            for used in &t.used {
                let (RootType::Table, Some(Root::Table(table))) =
                    (used.root, self.roots_ref(true).get(usize::from(used.slot)))
                else {
                    continue;
                };
                let Some(view) = crate::descriptor::view(table + u64::from(used.table_offset_dwords) * 4) else {
                    continue;
                };
                let range = match view {
                    View::Constant(address, size) => Some((address, u64::from(size))),
                    ref v => crate::descriptor::host::buffer_range(v),
                };
                let Some((at, len)) = range.filter(|r| r.1 > 64) else { continue };
                let past = off + 0x3d0 > len;
                if past && !big {
                    continue;
                }
                let Some(shadow) = crate::shadow::find(at, len) else { continue };
                let who = format!(
                    "{hash} {:?} s{}+{} {at:#x}+{len:#x} u{index}={off:#x} frame {} past={past}",
                    used.kind,
                    used.slot,
                    used.table_offset_dwords,
                    crate::queue::presented() + 1
                );
                let words = |bytes: &[u8]| -> String {
                    bytes.chunks(4).fold(String::new(), |mut s, c| {
                        let _ = write!(s, " {:x}", u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
                        s
                    })
                };
                // The loop counts: +4 (loop 1) and +0x374 (loop 2).
                let ranges = [(0u64, 0x20u64), (0x370, 0x40)];
                let counts = |r: &[Vec<u8>]| -> [u32; 2] {
                    let at = |v: &Vec<u8>| u32::from_le_bytes([v[4], v[5], v[6], v[7]]);
                    [at(&r[0]), at(&r[1])]
                };
                let title: Vec<Vec<u8>> = ranges
                    .iter()
                    .map(|&(o, n)| {
                        let mut b = vec![0u8; n as usize];
                        let _ = crate::host::read_into((at + off + o) as *const u8, &mut b);
                        b
                    })
                    .collect();
                let title_big = counts(&title).iter().any(|&c| c > 4096);
                let t2: Vec<String> =
                    ranges.iter().zip(&title).map(|(&(o, _), b)| format!("+{o:#x}:{}", words(b))).collect();
                let (s, w, t2) = (shadow.clone(), who.clone(), t2.join(" "));
                list.defer_host(move || {
                    let Some(copy) = ranges
                        .iter()
                        .map(|&(o, n)| s.peek_bytes(at + off + o, n))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return;
                    };
                    if big && !past && !title_big && !counts(&copy).iter().any(|&c| c > 4096) {
                        return;
                    }
                    let c2: Vec<String> =
                        ranges.iter().zip(&copy).map(|(&(o, _), b)| format!("+{o:#x}:{}", words(b))).collect();
                    tracing::info!(target: "victory_gpu::trace", "window {w} title [{t2}] copy [{}]", c2.join(" "));
                });
            }
        }
    }

    /// With `VICTORY_PROBE_COUNT=<hash>[,<hash>…]`, for each dispatch (indirect
    /// mesh calls too, with their count word) of those programs: the group count, the root constants, and the first 16 bytes
    /// (`VICTORY_PROBE_COUNT_BYTES`, up to 256) of each root view as title
    /// memory when recorded, and as title memory
    /// and as its host copy once the list has run (what the GPU read, unless
    /// a later command in the list wrote it). Tests whether a program that
    /// loops over a count it reads from memory got a sane count
    /// (`docs/memory.md`, H6.2). Words in hex. An indirect dispatch
    /// (`indirect`: its records' title address and bytes) also logs its
    /// records as title memory and as the host copy the GPU read them from,
    /// and the first 96 bytes at the address the first two root constants
    /// hold (a table of arguments some programs load).
    #[cfg(feature = "diagnostics")]
    fn probe_count(&self, list: &HostList, groups: [u32; 3], indirect: Option<(u64, u64)>, count: Option<u64>, compute: bool) {
        static SPEC: std::sync::OnceLock<Option<Vec<String>>> = std::sync::OnceLock::new();
        let Some(hashes) = SPEC.get_or_init(|| {
            std::env::var("VICTORY_PROBE_COUNT").ok().map(|s| s.split(',').map(|h| h.trim().to_owned()).collect())
        }) else {
            return;
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        let Some(stage) = p.stages.iter().find(|s| hashes.iter().any(|h| *h == s.shader.hash)) else { return };
        fn words(bytes: &[u8]) -> Vec<u32> {
            bytes.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
        }
        // `VICTORY_PROBE_COUNT_BYTES=<n>`: bytes shown per view (16 to 256).
        static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let bytes = *BYTES.get_or_init(|| {
            std::env::var("VICTORY_PROBE_COUNT_BYTES")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map_or(16, |n| n.clamp(16, 256) / 4 * 4)
        });
        fn head(address: u64, bytes: u64) -> Option<Vec<u32>> {
            let mut b = vec![0u8; bytes as usize];
            crate::host::read_into(address as *const u8, &mut b).then(|| words(&b))
        }
        let mut constants = Vec::new();
        let mut views = Vec::new();
        for root in self.roots_ref(compute) {
            match root {
                Root::Constants(c) => constants.push(c.iter().take(8).copied().collect::<Vec<_>>()),
                Root::View(address) => views.push((*address, head(*address, bytes))),
                _ => {}
            }
        }
        // A program that loads its arguments from a table its first two
        // root constants point at (a 40-bit address, as `s_and_b32 s3, s1,
        // 0xff` keeps it): the table's first 96 bytes, title memory when
        // recorded.
        let table = constants.first().filter(|c| c.len() >= 2).and_then(|c| {
            let at = u64::from(c[0]) | (u64::from(c[1] & 0xff) << 32);
            (at != 0).then(|| (at, head(at, 96)))
        });
        // `VICTORY_PROBE_BVH_NODES=1`: the box nodes a BVH builder pass
        // laid down (`XboxBvhBuilder` run-time programs whose first root
        // view is the BVH and whose first root constants are [node offset,
        // link offset, box base, flags]: 64 nodes of 128 bytes per group
        // from view + node offset, their first 4 dwords the children), read
        // once the list ran: children that are box nodes (`child & 6 == 4`)
        // outside the copy holding the BVH send their parent-link stores
        // elsewhere.
        static NODES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let nodes = (*NODES.get_or_init(|| crate::switch::on("VICTORY_PROBE_BVH_NODES")))
            .then(|| (views.first().map(|v| v.0), constants.first().filter(|c| c.len() >= 3).cloned()))
            .and_then(|(view, c)| {
                // Threads where the counts are threads: slots past them are
                // never written.
                let nodes = self.thread_totals.map_or(u64::from(groups[0]) * 64, |t| u64::from(t[0]));
                Some(bvh_nodes(view?, c?, nodes))
            });
        let who = match indirect {
            None => format!("{} groups {groups:?} frame {} constants {constants:x?}", stage.shader.hash, crate::queue::presented() + 1),
            Some((at, _)) => format!(
                "{} indirect at {at:#x} frame {} constants {constants:x?}",
                stage.shader.hash,
                crate::queue::presented() + 1
            ),
        };
        // An indirect dispatch's records: title memory when recorded.
        let records = indirect.map(|(at, len)| (at, len, head(at, len.clamp(16, 256) / 4 * 4)));
        // An indirect call's count word: title memory when recorded.
        let count = count.map(|at| (at, head(at, 4)));
        // `VICTORY_PROBE_FOLLOW`: pointers in records of a root view, to follow.
        let follow: Vec<(u64, u64, Vec<u64>, u64)> = follows()
            .iter()
            .filter(|f| f.hash == stage.shader.hash)
            .filter_map(|f| views.get(f.view).map(|(at, _)| (*at, f.stride, f.dwords.clone(), f.records)))
            .collect();
        list.defer_after(move || {
            let mut text = who.clone();
            use std::fmt::Write as _;
            if let Some((at, recorded)) = &table {
                let _ = write!(text, " | table {at:#x} recorded {recorded:x?}");
            }
            if let Some(n) = &nodes {
                let _ = write!(text, " | {}", n());
            }
            if let Some((at, len, recorded)) = &records {
                let len = (*len).clamp(16, 256) / 4 * 4;
                // What ExecuteIndirect read: the host copy holding the records.
                let copy = crate::shadow::find(*at, len).and_then(|s| s.peek_bytes(*at, len)).map(|b| words(&b));
                let _ = write!(
                    text,
                    " | records {at:#x} recorded {recorded:x?} title {:x?} copy {copy:x?} {}",
                    head(*at, len),
                    crate::shadow::holding(*at).unwrap_or_else(|| "held by no copy".to_owned())
                );
            }
            if let Some((at, recorded)) = &count {
                let copy = crate::shadow::find(*at, 4).and_then(|s| s.peek_bytes(*at, 4)).map(|b| words(&b));
                let _ = write!(
                    text,
                    " | count {at:#x} recorded {recorded:x?} title {:x?} copy {copy:x?} {}",
                    head(*at, 4),
                    crate::shadow::holding(*at).unwrap_or_else(|| "held by no copy".to_owned())
                );
            }
            for (address, recorded) in &views {
                let copy = crate::shadow::find(*address, 16).and_then(|s| s.peek_bytes(*address, bytes)).map(|b| words(&b));
                if let (Some(limit), Some(c)) = (arm_limit(), &copy)
                    && c.get(1).is_some_and(|w| w.wrapping_shl(6).wrapping_add(64) >= limit)
                {
                    arm_writers(*address & !0xFFFF, 0x2_0000);
                }
                let _ = write!(
                    text,
                    " | view {address:#x} recorded {recorded:x?} title {:x?} copy {copy:x?} {}",
                    head(*address, bytes),
                    crate::shadow::holding(*address).unwrap_or_else(|| "held by no copy".to_owned())
                );
            }
            for (base, stride, dwords, records) in &follow {
                for r in 0..*records {
                    for &d in dwords {
                        let at = base + r * stride + 4 * d;
                        let mut p = [0u8; 8];
                        if !crate::host::read_into(at as *const u8, &mut p) {
                            continue;
                        }
                        let pointer = u64::from_le_bytes(p) & 0xFFFF_FFFF_FFFF;
                        let _ = write!(text, " | record {r} dword {d} -> {pointer:#x} title {:x?}", head(pointer, bytes));
                        for (what, b) in crate::shadow::peek_every(pointer, bytes) {
                            let _ = write!(text, "; {what}: {:x?}", words(&b));
                        }
                    }
                }
            }
            tracing::info!(target: "victory_gpu::trace", "count {text}");
        });
    }

    /// With `VICTORY_RECORD_WHEN=root-word:<hash>:<where>:<dword>>=<value>`: once
    /// the list has run, the dword of the buffer this dispatch's roots name
    /// (a root view, or an address in two root constants), read from its host
    /// copy, is judged (`replay::when`).
    #[cfg(feature = "diagnostics")]
    fn probe_when(&self, list: &HostList, compute: bool) {
        use crate::replay::when;
        if !when::on() {
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        let hashes: Vec<String> = p.stages.iter().map(|s| s.shader.hash.clone()).collect();
        if !when::wants_root_word(&hashes.iter().map(String::as_str).collect::<Vec<_>>()) {
            return;
        }
        let (mut constants, mut views) = (Vec::new(), Vec::new());
        for root in self.roots_ref(compute) {
            match root {
                Root::Constants(c) => constants.extend_from_slice(c),
                Root::View(address) => views.push(*address),
                _ => {}
            }
        }
        list.defer_after(move || {
            let read = |at: u64| -> Option<u32> {
                let b = crate::shadow::find(at, 4).and_then(|s| s.peek_bytes(at, 4))?;
                Some(u32::from_le_bytes([*b.first()?, *b.get(1)?, *b.get(2)?, *b.get(3)?]))
            };
            when::root_word(&hashes.iter().map(String::as_str).collect::<Vec<_>>(), &constants, &views, &read);
        });
    }

    /// With `VICTORY_PROBE_WRITERS=<start>:<len>` (hex): notes this
    /// dispatch's or draw's program for [`probe_writers_flush`], with every
    /// pointer near the range in what its shaders use (root views, root
    /// constant pairs, table view words, each marked written or read, and
    /// the first 256 bytes of each used root view as title memory and in
    /// every copy holding them, read once the list has run). Names the
    /// program that writes a range when nothing in its views says so
    /// (writes through pointers in records).
    #[cfg(feature = "diagnostics")]
    fn probe_writers(&self, list: &HostList, compute: bool) {
        let Some((start, len)) = writers_range() else { return };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        let Some(first) = p.stages.first() else { return };
        let hash = if compute { first.shader.hash.clone() } else { p.stages.iter().map(|s| s.shader.hash.as_str()).collect::<Vec<_>>().join("+") };
        // Pointers this far below the range may be bases of views over it.
        const BELOW: u64 = 0x100_0000;
        let near = move |p: u64| p.wrapping_add(BELOW).wrapping_sub(start) < BELOW + len;
        let pairs = |w: &[u32]| -> Vec<u64> {
            w.windows(2).map(|p| (u64::from(p[0]) | u64::from(p[1]) << 32) & 0xFFFF_FFFF_FFFF).collect()
        };
        let roots = self.roots_ref(compute);
        let mut found: Vec<String> = Vec::new();
        let mut views = Vec::new();
        for u in p.stages.iter().flat_map(|s| s.translated().used.iter()) {
            let how = if u.kind == ResourceType::Uav { "written" } else { "read" };
            match (u.root, roots.get(usize::from(u.slot))) {
                (RootType::Descriptor, Some(Root::View(a))) => {
                    if near(*a) {
                        found.push(format!("{how} root view {} {a:#x}", u.slot));
                    }
                    if !views.contains(&(u.slot, *a)) {
                        views.push((u.slot, *a));
                    }
                }
                (RootType::Constants, Some(Root::Constants(c))) => {
                    found.extend(pairs(c).into_iter().filter(|a| near(*a)).map(|a| format!("constants {} {a:#x}", u.slot)));
                }
                (RootType::Table, Some(Root::Table(table))) => {
                    let view = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4);
                    // A view of a buffer object: the buffer's range (its GPU
                    // address is its title address).
                    if let Some(View::Shader(r, _) | View::Unordered(r, ..)) = &view
                        && let Some((data, size)) = crate::resource::buffer_bytes(*r as This)
                        && (data as u64) < start + len
                        && start < data as u64 + size
                    {
                        found.push(format!("{how} table {}+{} buffer {:#x}+{size:#x}", u.slot, u.table_offset_dwords, data as u64));
                    }
                    let words: Vec<u32> = match view {
                        Some(View::Placed(_, r, d)) => r.iter().chain(&d).copied().collect(),
                        Some(View::Shader(_, Some(w)) | View::Unordered(_, _, Some(w))) => w.to_vec(),
                        Some(View::Constant(a, _)) => vec![a as u32, (a >> 32) as u32],
                        _ => continue,
                    };
                    found.extend(pairs(&words).into_iter().filter(|a| near(*a)).map(|a| format!("{how} table {}+{} {a:#x}", u.slot, u.table_offset_dwords)));
                }
                _ => {}
            }
        }
        list.defer_after(move || {
            let mut found = found.clone();
            for (slot, at) in &views {
                let mut title = vec![0u8; 256];
                let mut seen: Vec<(String, Vec<u8>)> = Vec::new();
                if crate::host::read_into(*at as *const u8, &mut title) {
                    seen.push(("title".to_owned(), title));
                }
                seen.extend(crate::shadow::peek_every(*at, 256));
                for (what, bytes) in &seen {
                    let w: Vec<u32> = bytes.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                    for (i, a) in pairs(&w).into_iter().enumerate() {
                        if near(a) {
                            found.push(format!("view {slot} +{:#x} ({what}) {a:#x}", 4 * i));
                        }
                    }
                }
            }
            found.dedup();
            let mut state = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let e = state.programs.entry(hash.clone()).or_default();
            e.0 += 1;
            for f in found {
                if e.1.len() < 8 && !e.1.contains(&f) {
                    e.1.push(f);
                }
            }
        });
    }

    /// In a listed frame, right after a dispatch: each 1D or 3D texture it
    /// writes through a table, read back in the list itself (what the
    /// dispatch left there, before anything later in the frame).
    #[cfg(feature = "diagnostics")]
    fn probe_written(&self, list: &HostList) {
        if !crate::capture::listed(crate::queue::presented() + 1) {
            return;
        }
        let (Some(p), Some(host)) = (crate::pipeline::host_pipeline(self.pipeline as This), crate::host::host()) else {
            return;
        };
        for stage in &p.stages {
            for u in stage.translated().used.iter().filter(|u| u.kind == ResourceType::Uav) {
                let (RootType::Table, Some(Root::Table(table))) = (u.root, self.compute.get(usize::from(u.slot))) else {
                    continue;
                };
                let Some(View::Unordered(r, ..)) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                    continue;
                };
                let Some(t) = crate::resource::host_resource(r as This) else { continue };
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE1D && d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                    continue;
                }
                const COPY_SOURCE: u32 = 0x800;
                const UNORDERED: u32 = 0x8;
                // All UAV writes done before the copy.
                let all = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
                    },
                };
                list.gpu_op();
                // SAFETY: an open list.
                unsafe { list.list.ResourceBarrier(&[all]) };
                crate::list::ensure_state(list, r as This, COPY_SOURCE);
                let read = crate::capture::read_back(&host.device, &list.list, t);
                crate::list::ensure_state(list, r as This, UNORDERED);
                let Some((buffer, f)) = read else { continue };
                list.keep(&buffer);
                struct Readback(ID3D12Resource);
                // SAFETY: D3D12 objects are free-threaded.
                unsafe impl Send for Readback {}
                // SAFETY: as above.
                unsafe impl Sync for Readback {}
                let buffer = Readback(buffer);
                let who = format!("{} s{}+{} {r:#x} {}x{}x{} f{}", stage.shader.hash, u.slot, u.table_offset_dwords, d.Width, d.Height, d.DepthOrArraySize, d.Format.0);
                list.defer_after(move || {
                    let mut data = std::ptr::null_mut();
                    // SAFETY: the list has run; the mapping spans the first slice.
                    unsafe {
                        if buffer.0.Map(0, None, Some(&mut data)).is_err() {
                            return;
                        }
                        let n = (f.Footprint.RowPitch * f.Footprint.Height) as usize / 4;
                        let w = std::slice::from_raw_parts(data.cast::<u32>(), n);
                        let set = w.iter().filter(|&&x| x != 0).count();
                        let first: Vec<f32> = w.iter().take(8).map(|&x| f32::from_bits(x)).collect();
                        tracing::info!(target: "victory_gpu::trace", "written {who} right after the dispatch: {set} of {n} dwords set, first {first:?}");
                        buffer.0.Unmap(0, None);
                    }
                });
            }
        }
    }

    /// With `VICTORY_TRACE_BUFFERS=<hash>,...`, for the programs listed: the
    /// words (hex) of a buffer of at most 4 KiB that a table of theirs names,
    /// as title memory holds them when the command is recorded.
    #[cfg(feature = "diagnostics")]
    fn buffer_words(&self, hash: &str, u: &UsedResource, compute: bool) -> Option<String> {
        use std::fmt::Write;
        static HASHES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        let hashes = HASHES.get_or_init(|| {
            let list = std::env::var("VICTORY_TRACE_BUFFERS").unwrap_or_default();
            list.split(',').map(|h| h.trim().to_owned()).filter(|h| !h.is_empty()).collect()
        });
        if !hashes.iter().any(|h| h == hash) {
            return None;
        }
        let (RootType::Table, Some(Root::Table(table))) = (u.root, self.roots_ref(compute).get(usize::from(u.slot)))
        else {
            return None;
        };
        let view = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4)?;
        let (at, len) = match view {
            View::Constant(address, size) => (address, u64::from(size)),
            ref v => crate::descriptor::host::buffer_range(v)?,
        };
        let mut bytes = vec![0u8; usize::try_from(len).ok().filter(|&n| n <= 4096)?];
        if !crate::host::read_into(at as *const u8, &mut bytes) {
            return None;
        }
        let mut text = format!(" bytes at {at:#x}:");
        for c in bytes.as_chunks::<4>().0 {
            let _ = write!(text, " {:x}", u32::from_le_bytes(*c));
        }
        Some(text)
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        let view = crate::descriptor::view(handle);
                        let mut text = describe(view.as_ref());
                        // The title's view words, and whether the host slot
                        // the shader reads was made from a view.
                        if let Some(View::Shader(_, Some(w)) | View::Unordered(_, _, Some(w))) = &view {
                            text.push_str(&format!(" words {w:?}"));
                        }
                        let slot = (self.heaps[0] != 0)
                            .then(|| crate::descriptor::heap(self.heaps[0] as This))
                            .and_then(|h| {
                                let i = handle.checked_sub(h.start)? / 32;
                                h.host()?.describe_slot(u32::try_from(i).ok()?)
                            });
                        let current: String = view.as_ref().map(|v| format!("{v:?}")).unwrap_or_default().chars().take(120).collect();
                        text.push_str(match slot.as_deref() {
                            Some("null") => " slot null",
                            Some(s) if s.starts_with(&current) => " slot made",
                            Some(_) => " slot stale",
                            None => " slot unknown",
                        });
                        text
                    }
                    (root, _) => format!("{root:?}"),
                };
                let mut line = format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                );
                if let Some(words) = self.buffer_words(&stage.shader.hash, u, compute) {
                    line.push_str(&words);
                }
                out.push(line);
            }
        }
        out
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        #[cfg(feature = "diagnostics")]
        if crate::budget::skip_draw(Some(vertices.saturating_mul(instances))) {
            return;
        }
        // Rectangles: completed by the pipeline's geometry shader, else
        // expanded into vertex buffers of their own.
        let rects = self.topology == RECTANGLES && !self.completes_rectangles();
        if self.pipeline != 0
            && let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This)
            && self.try_execute_native_vulkan_graphics(p, vertices, instances, None, first)
        {
            DRAWN.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if crate::vk::active() {
            crate::vk::refused::draw();
            return;
        }
        if let Some(&rt) = self.targets.first()
            && crate::queue::is_shown_plane(rt)
        {
            static PLANE_FALLBACK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if PLANE_FALLBACK.fetch_add(1, Ordering::Relaxed) < 10 {
                let pname = crate::pipeline::host_pipeline(self.pipeline as This).map(|p| p.name.as_str());
                tracing::info!(rt, rects, topology = self.topology, ?pname, indexed = false, "swapchain plane drawn via D3D12 fallback");
            }
        }
        let ran = self.prepare(list, false)
            && (!rects || self.rectangles(list, vertices, first) || {
                not_run("rectangle vertices outside their buffer");
                false
            });
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            {
                let _part = crate::copystat::rec(crate::copystat::Rec::Probes);
                list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
                self.probe_small(list, false);
                self.probe_writers(list, false);
            }
            // SAFETY: an open list with everything set.
            list.gpu_op();
            // SAFETY: `list` is open with the pipeline and roots bound by `prepare`.
            unsafe {
                list.list
                    .DrawInstanced(count, instances, from, first_instance)
            };
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "draw", &self.bound_text());
        }
    }

    /// Whether the bound pipeline's geometry shader completes rectangles.
    fn completes_rectangles(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rectangles)
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let rects = u64::from(count / 3);
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            if v.address == 0
                || stride == 0
                || u64::from(first + count) * stride > u64::from(v.size)
                || crate::shadow::find(from, rects * 3 * stride).is_none()
            {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            }
            let Some((gpu, to)) = list.scratch(rects * 6 * stride) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, stride as usize);
            let n = rects as usize;
            list.defer_host(move || {
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded) and the scratch memory is the list's.
                let (src, dst) = unsafe {
                    (
                        std::slice::from_raw_parts(from as *const u8, n * 3 * stride),
                        std::slice::from_raw_parts_mut(to as *mut u8, n * 6 * stride),
                    )
                };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: (rects * 6 * stride as u64) as u32,
                StrideInBytes: v.stride,
            };
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        #[cfg(feature = "diagnostics")]
        if crate::budget::skip_draw(Some(indices.saturating_mul(instances))) {
            return;
        }
        let rects = self.topology == RECTANGLES && !self.completes_rectangles();
        if rects {
            once!("indexed rectangles not drawn");
            not_run("indexed rectangles");
        }
        if !rects
            && self.pipeline != 0
            && let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This)
            && self.try_execute_native_vulkan_graphics(p, indices, instances, Some((first, base, first_instance)), 0)
        {
            DRAWN.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if crate::vk::active() {
            crate::vk::refused::draw();
            return;
        }
        if let Some(&rt) = self.targets.first()
            && crate::queue::is_shown_plane(rt)
        {
            static PLANE_FALLBACK_IDX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            if PLANE_FALLBACK_IDX.fetch_add(1, Ordering::Relaxed) < 10 {
                let pname = crate::pipeline::host_pipeline(self.pipeline as This).map(|p| p.name.as_str());
                tracing::info!(rt, rects, topology = self.topology, ?pname, indexed = true, "swapchain plane drawn via D3D12 fallback");
            }
        }
        let ran = !rects && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            {
                let _part = crate::copystat::rec(crate::copystat::Rec::Probes);
                list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
                self.probe_writers(list, false);
            }
            // SAFETY: an open list with everything set.
            list.gpu_op();
            // SAFETY: `list` is open with the pipeline, roots and index buffer bound by `prepare`.
            unsafe {
                list.list
                    .DrawIndexedInstanced(indices, instances, first, base, first_instance)
            };
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(list, self.pipeline, "indexed", &self.bound_text());
        }
    }
}

impl State {
    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        #[cfg(feature = "diagnostics")]
        let _part = crate::copystat::rec(crate::copystat::Rec::Indirect);
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        // Waiting emulated mesh calls run before anything else is recorded
        // (`list::with_indirect_state`); another one joins them.
        let joins = kind == MESH
            && crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.emulated.is_some());
        if !joins {
            self.flush_mesh(list);
        }
        // As done: nothing is wrong with the call.
        #[cfg(feature = "diagnostics")]
        if kind != DISPATCH && crate::budget::skip_draw(None) {
            return true;
        }
        // What a dropped call would have written.
        #[cfg(feature = "diagnostics")]
        let bound = if kind == DISPATCH { self.written_text() } else { self.bound_text() };
        // Skip before the argument clamp can mutate the indirect buffer.
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            crate::pipeline::note_drop(self.pipeline as This);
            list.note_op(|| format!("DROPPED indirect kind {kind} (skipped) {}{bound}", crate::pipeline::shaders_of(self.pipeline as This)));
            return false;
        }
        #[cfg(feature = "diagnostics")]
        let pipeline = self.pipeline as This;
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| {
            crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
            list.note_op(|| format!("DROPPED indirect kind {kind} max {max} ({what}) {}{bound}", crate::pipeline::shaders_of(pipeline)));
        };
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        // No reason of an earlier call for this one.
        #[cfg(feature = "diagnostics")]
        NOT_RUN.with(|w| w.set(""));
        // A call with no host pipeline cannot run, and that is the common
        // case while the world builds its pipelines: #400 measures 1 400-1 750
        // indirect calls a frame dropped this way. Drop it here, before the
        // argument refresh and the clamp dispatch, which would otherwise copy
        // the arguments and dispatch a compute shader for records nothing
        // reads. Same order as the `is_skipped` check above, for the same
        // reason.
        if crate::pipeline::host_pipeline(self.pipeline as This).is_none() {
            // Counted once, under the pipeline's own reason.
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_indirect_drop(kind, self.pipeline as This);
                list.note_op(|| format!("DROPPED indirect kind {kind} max {max} (no host pipeline) {}{bound}", crate::pipeline::shaders_of(self.pipeline as This)));
            }
            return false;
        }
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = crate::shadow::find(arguments, len) else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match crate::shadow::find(at, 4) {
                Some(s) => Some((s, at)),
                None => {
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        // A mesh dispatch through an emulated mesh pipeline runs as compute
        // and a draw (`State::execute_mesh_emulated`): no mesh signature.
        let emulated = (kind == MESH)
            .then(|| crate::pipeline::host_pipeline(self.pipeline as This))
            .flatten()
            .and_then(|p| p.emulated.as_deref());
        let signature = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
            .then(|| host_signature(kind, stride))
            .flatten();
        if signature.is_none() && emulated.is_none() {
            why("no host signature");
            return false;
        }
        {
            #[cfg(feature = "diagnostics")]
            let _part = crate::copystat::rec(crate::copystat::Rec::IndirectRefresh);
            args.refresh(list, arguments, len);
            if let Some((s, at)) = &counter {
                s.refresh(list, *at, 4);
            }
        }
        // Bounded first: the clamp binds a compute pipeline of its own. An
        // emulated mesh dispatch's records are bounded by the pass that
        // converts them (`crate::indirect`, module notes), which reads them
        // as words.
        let bounded = if emulated.is_some() {
            args.gpu(arguments).is_multiple_of(4) && stride.is_multiple_of(4)
        } else {
            #[cfg(feature = "diagnostics")]
            let _part = crate::copystat::rec(crate::copystat::Rec::IndirectClamp);
            crate::indirect::bound(list, &args.buffer, args.gpu(arguments), (kind, stride, max))
        };
        if !bounded {
            why("not bounded (no clamp, or arguments not 4-byte aligned)");
            return false;
        }
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        if let Some(e) = emulated {
            #[cfg(feature = "diagnostics")]
            self.probe_count(list, [0; 3], Some((arguments, len)), counter.as_ref().map(|c| c.1), false);
            let count = counter.as_ref().map(|(s, at)| s.gpu(*at));
            let ran = self.execute_mesh_emulated(list, e, (args.gpu(arguments), count), (stride, max));
            #[cfg(feature = "diagnostics")]
            if !ran {
                #[cfg(feature = "diagnostics")]
                why(&emulated_mesh_why());
            }
            return ran;
        }
        let Some(signature) = signature else {
            return false;
        };
        let ran = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || self.completes_rectangles() || {
                    not_run("rectangles");
                    false
                }) && self.prepare(list, kind == INDEXED)
            }
            MESH => self.prepare_for(list, false, true),
            DISPATCH => match crate::pipeline::host_pipeline(self.pipeline as This) {
                Some(p) if p.compute => {
                    #[cfg(feature = "diagnostics")]
                    list.note_writer(|| self.writer_text("indirect dispatch"));
                    self.bind(list, p, true)
                }
                _ => {
                    not_run("another kind of pipeline");
                    false
                }
            },
            _ => false,
        };
        if !ran {
            crate::indirect::done(list, &args.buffer);
            #[cfg(feature = "diagnostics")]
            match crate::pipeline::host_pipeline(self.pipeline as This) {
                None => {
                    crate::pipeline::note_indirect_drop(kind, self.pipeline as This);
                    list.note_op(|| format!("DROPPED indirect kind {kind} (no host pipeline) {}{bound}", crate::pipeline::shaders_of(pipeline)));
                }
                Some(p) => why(&format!(
                    "prepare failed (compute {}, mesh {}): {}",
                    p.compute,
                    p.mesh,
                    take_not_run()
                )),
            }
            return false;
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
        });
        #[cfg(feature = "diagnostics")]
        if kind == DISPATCH || kind == MESH {
            self.probe_count(list, [0; 3], Some((arguments, len)), count, kind == DISPATCH);
        }
        #[cfg(feature = "diagnostics")]
        if kind == DISPATCH {
            self.probe_when(list, true);
        }
        #[cfg(feature = "diagnostics")]
        self.probe_small(list, kind == DISPATCH);
        #[cfg(feature = "diagnostics")]
        self.probe_writers(list, kind == DISPATCH);
        // SAFETY: an open list with everything set; the buffers are host
        // copies the list keeps alive (refresh), the signature is cached.
        list.gpu_op();
        // SAFETY: `list` is open; the signature and argument/counter buffers are live (kept by the list).
        unsafe {
            list.list.ExecuteIndirect(
                &signature,
                max,
                &args.buffer,
                args.offset(arguments),
                counter.as_ref().map(|(s, _)| &s.buffer),
                counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
            )
        };
        // A listed frame: what the records held (after the clamp).
        #[cfg(feature = "diagnostics")]
        if crate::capture::dump_on() {
            let count = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
            let name = crate::pipeline::shaders_of(pipeline);
            crate::capture::read_indirect(list, (&args.buffer, args.offset(arguments)), count, (kind, stride, max), name);
        }
        crate::indirect::done(list, &args.buffer);
        if kind == DISPATCH {
            DISPATCHED.fetch_add(1, Ordering::Relaxed);
        } else {
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        true
    }
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once.
fn host_signature(kind: u32, stride: u32) -> Option<ID3D12CommandSignature> {
    static MADE: std::sync::Mutex<Vec<((u32, u32), ID3D12CommandSignature)>> =
        std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = made.iter().find(|(k, _)| *k == (kind, stride)) {
        return Some(s.clone());
    }
    let argument = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: stride,
        NumArgumentDescs: 1,
        pArgumentDescs: &argument,
        NodeMask: 0,
    };
    let mut signature: Option<ID3D12CommandSignature> = None;
    // SAFETY: a description of one argument; no root arguments.
    let result = unsafe {
        crate::host::host()?.device.CreateCommandSignature(
            &desc,
            None::<&ID3D12RootSignature>,
            &mut signature,
        )
    };
    if let Err(e) = result {
        once!(error = %e, kind, stride, "host command signature refused");
        return None;
    }
    let signature = signature?;
    made.push(((kind, stride), signature.clone()));
    Some(signature)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need. `marked`: a shader's
/// writes through the view mark their pages (every translated shader's do);
/// the host's own (clears) do not.
fn readable(list: &HostList, u: &UsedResource, view: &View, marked: bool) {
    #[cfg(feature = "diagnostics")]
    let _part = crate::copystat::rec(crate::copystat::Rec::Readable);
    const SHADER_RESOURCE: u32 = 0x40 | 0x80;
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    // A placed view of memory the GPU writes through another title texture
    // reads that one's host copy.
    if let Some(View::Shader(b, _)) = &placed
        && let Some(a) = crate::resource::alias_source(*b as This)
    {
        crate::texture::alias_copy(list, a, *b as This);
    }
    let view = placed.as_ref().unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    // Constant buffers (raw views) to their copy's end at most; others in
    // the copy their host view reads.
    let range = match *view {
        View::Constant(address, size) => crate::shadow::find(address, 1).and_then(|s| {
            let len = u64::from(size).min(s.left(address));
            crate::shadow::find(address, len).map(|s| (s, address, len))
        }),
        _ => crate::descriptor::host::view_copy(view),
    };
    if let Some((shadow, address, len)) = range
        && len > 0
    {
        shadow.refresh(list, address, len);
        if u.kind == ResourceType::Uav {
            shadow.gpu_writes(list, address, len, marked);
        }
    }
    match (view, u.kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            if let Some(t) = crate::resource::host_resource(*resource as This)
                && crate::texture::title_written(t)
            {
                crate::texture::upload(list, *resource as This, t);
            }
            crate::list::ensure_state(list, *resource as This, SHADER_RESOURCE);
            #[cfg(feature = "diagnostics")]
            if let Some(t) = crate::resource::host_resource(*resource as This) {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(list, *resource as This);
            crate::list::ensure_state(list, *resource as This, UNORDERED_ACCESS);
        }
        _ => {}
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_resource(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            // Its console memory: another view of it (a placed one) is
            // another host texture.
            let at = crate::resource::texture_memory(r).map_or(0, |(p, _)| p as u64);
            format!("res {:#x} {}x{} f{} flags {:#x} mem {at:#x}", r as usize, d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    // Small buffers (exposure, counters): their title memory now, as floats.
    let small = |range: Option<(u64, u64)>| match range {
        Some((at, len)) if len <= 64 && crate::texture::committed(at as *const u8, len as usize) => {
            // SAFETY: `len` committed bytes of title memory.
            let b = unsafe { std::slice::from_raw_parts(at as *const u8, len as usize) };
            let f: Vec<f32> = b.as_chunks::<4>().0.iter().map(|&c| f32::from_le_bytes(c)).collect();
            format!(" = {f:?}")
        }
        _ => String::new(),
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This).unwrap_or_else(|| {
            let range = crate::descriptor::host::buffer_range(v);
            if let Some((at, len)) = range {
                crate::capture::note_buffer(at, len);
            }
            #[cfg(feature = "diagnostics")]
            let place = range.map_or("", |(at, _)| crate::shadow::placement(at));
            #[cfg(not(feature = "diagnostics"))]
            let place = "";
            format!("buffer {range:?} {place}{}", small(range))
        }),
        // A buffer has no host texture: its title range, as for a shader view.
        Some(v @ View::Unordered(r, ..)) => texture(*r as This).map_or_else(
            || {
                let range = crate::descriptor::host::buffer_range(v);
                if let Some((at, len)) = range {
                    crate::capture::note_buffer(at, len);
                }
                format!("uav buffer {range:?}{}", small(range))
            },
            |t| format!("uav {t}"),
        ),
        Some(View::Placed(u, r, d)) => {
            let at = u64::from(d[10]) | u64::from(d[11]) << 32;
            #[cfg(feature = "diagnostics")]
            let place = if r[0] == 1 { crate::shadow::placement(at) } else { "" };
            #[cfg(not(feature = "diagnostics"))]
            let place = "";
            format!(
                "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x} {place}",
                r[0],
                u64::from(r[4]) | u64::from(r[5]) << 32,
                r[6],
                r[8],
                r[11],
                at
            )
        }
        // The first four values, as a colour rectangle's constants are, read
        // through the kernel (asking `VirtualQuery` first cost milliseconds
        // per draw in the title's pools, with every draw noted).
        Some(View::Constant(address, size)) if *size >= 16 => {
            let mut bytes = [0u8; 16];
            if crate::host::read_into(*address as *const u8, &mut bytes) {
                let v: [f32; 4] = std::array::from_fn(|i| f32::from_le_bytes([0, 1, 2, 3].map(|k| bytes[4 * i + k])));
                format!("Constant({address:#x}, {size}) {v:?}")
            } else {
                format!("Constant({address:#x}, {size})")
            }
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// A user-data entry that takes the heap index of a root view's view.
fn is_root_view(u: &victory_shader::emit::UserData) -> bool {
    u.root == RootType::Descriptor && u.dword >= victory_shader::emit::ROOT_SRV_VIEW
}

/// Whether a shader reads root views through views the host makes.
fn has_root_views(t: &victory_shader::emit::HostShader) -> bool {
    t.user_data.iter().any(is_root_view)
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

/// `VICTORY_PROBE_WRITERS=<start>:<len>` (hex, `len` at most 1 MiB): the
/// watched range.
#[cfg(feature = "diagnostics")]
fn writers_range() -> Option<(u64, u64)> {
    static SPEC: std::sync::OnceLock<(Option<(u64, u64)>, bool)> = std::sync::OnceLock::new();
    let (fixed, auto) = SPEC.get_or_init(|| match std::env::var("VICTORY_PROBE_WRITERS") {
        Ok(v) if v.trim() == "auto" => (None, true),
        Ok(v) => (parse_range(&v), false),
        Err(_) => (None, false),
    });
    if *auto {
        *ARMED.lock().unwrap_or_else(|e| e.into_inner())
    } else {
        *fixed
    }
}

/// The range `VICTORY_PROBE_WRITERS=auto` watches, once [`arm_writers`] set it.
#[cfg(feature = "diagnostics")]
static ARMED: std::sync::Mutex<Option<(u64, u64)>> = std::sync::Mutex::new(None);

/// `VICTORY_PROBE_ARM_WORD1=<hex bytes>`: with `VICTORY_PROBE_COUNT` and
/// `VICTORY_PROBE_WRITERS=auto`, the first root view whose host copy holds a
/// second dword that, as a copy program reads it (`dword * 64 + 64`, 32
/// bits), is at least this many bytes (a size word read as garbage) makes
/// that view's 128 KiB the watched range, from then on.
#[cfg(feature = "diagnostics")]
fn arm_limit() -> Option<u32> {
    static LIMIT: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_PROBE_ARM_WORD1")
            .ok()
            .and_then(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
    })
}

/// Sets the range of `VICTORY_PROBE_WRITERS=auto` once; later calls change nothing.
#[cfg(feature = "diagnostics")]
fn arm_writers(start: u64, len: u64) {
    let mut armed = ARMED.lock().unwrap_or_else(|e| e.into_inner());
    if armed.is_none() && std::env::var("VICTORY_PROBE_WRITERS").is_ok_and(|v| v.trim() == "auto") {
        *armed = Some((start, len));
        tracing::info!(target: "victory_gpu::trace", "writers armed on {start:#x}+{len:#x} frame {}", crate::queue::presented() + 1);
    }
}

#[cfg(feature = "diagnostics")]
fn parse_range(spec: &str) -> Option<(u64, u64)> {
    let (s, l) = spec.trim().split_once(':')?;
    let hex = |t: &str| u64::from_str_radix(t.trim().trim_start_matches("0x"), 16).ok();
    let len = hex(l)?.clamp(4, 0x10_0000) / 4 * 4;
    Some((hex(s)?, len))
}

/// What `VICTORY_PROBE_WRITERS` saw since the range last changed.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct Writers {
    /// The range's bytes after the last submission, per holder (title
    /// memory, then each copy ever seen holding all of it).
    last: Vec<(String, Vec<u8>)>,
    /// Per program the submission dispatched: dispatches, pointers near the
    /// range.
    programs: std::collections::BTreeMap<String, (u64, Vec<String>)>,
}

#[cfg(feature = "diagnostics")]
static WRITERS: std::sync::Mutex<Writers> = std::sync::Mutex::new(Writers {
    last: Vec::new(),
    programs: std::collections::BTreeMap::new(),
});

/// After a submission's lists ran (and their `defer_after` work):
/// with `VICTORY_PROBE_WRITERS`, when the range's bytes changed in title
/// memory or any copy holding it since the last submission, one line with
/// what changed and the programs the submission dispatched, with the
/// pointers near the range they were given (a change by the title's own
/// code between submissions shows there too).
#[cfg(feature = "diagnostics")]
pub(crate) fn probe_writers_flush() {
    let Some((start, len)) = writers_range() else { return };
    let mut now: Vec<(String, Vec<u8>)> = Vec::new();
    let mut title = vec![0u8; len as usize];
    if crate::host::read_into(start as *const u8, &mut title) {
        now.push(("title".to_owned(), title));
    }
    now.extend(crate::shadow::peek_every_whole(start, len));
    let words = |b: &[u8]| b.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect::<Vec<_>>();
    let mut state = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    // Per holder: dwords changed since its last bytes (a holder seen for
    // the first time: its set dwords; copies come and go with their views).
    let changes: Vec<(usize, bool)> = now
        .iter()
        .map(|(what, bytes)| match state.last.iter().find(|(w, _)| w == what) {
            Some((_, before)) => (words(before).iter().zip(words(bytes)).filter(|(a, b)| **a != *b).count(), false),
            None => (words(bytes).iter().filter(|&&x| x != 0).count(), true),
        })
        .collect();
    for (what, bytes) in &now {
        match state.last.iter_mut().find(|(w, _)| w == what) {
            Some((_, before)) => before.clone_from(bytes),
            None => state.last.push((what.clone(), bytes.clone())),
        }
    }
    if changes.iter().all(|(n, _)| *n == 0) {
        state.programs.clear();
        return;
    }
    let mut text = format!("writers {start:#x}+{len:#x} frame {}:", crate::queue::presented() + 1);
    use std::fmt::Write as _;
    for ((what, bytes), (changed, new)) in now.iter().zip(&changes) {
        let w = words(bytes);
        let set = w.iter().filter(|&&x| x != 0).count();
        let first = w.iter().position(|&x| x != 0);
        let _ = write!(
            text,
            " | {what}: {set}/{} dwords set, {changed} {}, first set at {:x?} {:x?}",
            w.len(),
            if *new { "set (first seen)" } else { "changed" },
            first.map(|i| 4 * i),
            first.map(|i| &w[i..(i + 4).min(w.len())])
        );
    }
    let near: Vec<String> = state.programs.iter().filter(|(_, (_, f))| !f.is_empty()).map(|(h, (n, f))| format!("{h} x{n} {f:?}")).collect();
    let others: Vec<String> = state.programs.iter().filter(|(_, (_, f))| f.is_empty()).map(|(h, (n, _))| format!("{h} x{n}")).collect();
    let _ = write!(text, " | given pointers near: {near:?} | others: {others:?}");
    tracing::info!(target: "victory_gpu::trace", "{text}");
    state.programs.clear();
}

/// One `VICTORY_PROBE_FOLLOW` entry: in dispatches of program `hash`, the
/// pointers at `dwords` of each of the first `records` records, `stride`
/// bytes apart, from root view `view` (in root order) on.
#[cfg(feature = "diagnostics")]
struct Follow {
    hash: String,
    view: usize,
    stride: u64,
    dwords: Vec<u64>,
    records: u64,
}

/// `VICTORY_PROBE_FOLLOW=<hash>:<view>:<stride>:<dword>[+<dword>…][:<records>][,…]`
/// (records default 2): with `VICTORY_PROBE_COUNT` on that program, its
/// line also gives the bytes each such pointer reaches, as title memory and
/// in every copy holding them (`shadow::peek_every`).
#[cfg(feature = "diagnostics")]
fn follows() -> &'static [Follow] {
    static SPEC: std::sync::OnceLock<Vec<Follow>> = std::sync::OnceLock::new();
    SPEC.get_or_init(|| {
        std::env::var("VICTORY_PROBE_FOLLOW").map_or_else(|_| Vec::new(), |v| parse_follows(&v))
    })
}

#[cfg(feature = "diagnostics")]
fn parse_follows(spec: &str) -> Vec<Follow> {
    spec.split(',')
        .filter_map(|e| {
            let mut parts = e.trim().split(':');
            let hash = parts.next()?.to_owned();
            let view = parts.next()?.parse().ok()?;
            let stride = parts.next()?.parse().ok()?;
            let dwords = parts.next()?.split('+').map(str::parse).collect::<Result<Vec<u64>, _>>().ok()?;
            let records = parts.next().map_or(Some(2), |r| r.parse().ok())?.min(16);
            Some(Follow { hash, view, stride, dwords, records })
        })
        .collect()
}

/// `VICTORY_PROBE_BVH_NODES`: what a BVH builder pass's box nodes hold,
/// read when called (after the list ran): nodes and box children checked,
/// those outside the copy holding the BVH, and the first few with the
/// parent-link address each sends a store to (diagnostics).
#[cfg(feature = "diagnostics")]
fn bvh_nodes(view: u64, c: Vec<u32>, nodes: u64) -> impl Fn() -> String + Send + 'static {
    move || {
        let (node_offset, link_offset, box_base) = (u64::from(c[0]), c[1], c[2]);
        let first = view + node_offset;
        let Some(copy) = crate::shadow::find(first, 16) else {
            return format!("nodes at {first:#x}: no copy holds them");
        };
        let (start, len) = copy.range();
        let nodes = nodes.min(8192);
        let (mut boxes, mut outside, mut shown) = (0u32, 0u32, Vec::new());
        for k in (0..nodes).step_by(2) {
            let at = first + k * 128;
            let Some(b) = copy.peek_bytes(at, if k + 1 < nodes { 256 } else { 128 }) else { break };
            for (n, node) in b.chunks(128).enumerate() {
                for w in node[..16].chunks(4) {
                    let child = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                    if child & 6 != 4 {
                        continue;
                    }
                    boxes += 1;
                    let o = u64::from(child.wrapping_shl(3) & !63);
                    if view + o < start || view + o >= start + len {
                        outside += 1;
                        if shown.len() < 4 {
                            let link = (child.wrapping_shl(3) & !63).wrapping_sub(box_base) >> 4 & 0x0fff_fffc;
                            let link = view.wrapping_add(u64::from(link_offset.wrapping_add(link)));
                            shown.push(format!("node {:#x} child {child:#x} link {link:#x}", at + n as u64 * 128));
                        }
                    }
                }
            }
        }
        format!(
            "nodes {nodes} at {first:#x} in {start:#x}+{len:#x}: {boxes} box children, {outside} outside {shown:?}"
        )
    }
}

#[cfg(test)]
mod tests {

    #[cfg(feature = "diagnostics")]
    #[test]
    fn follow_entries_parse_and_bad_ones_are_left_out() {
        let f = super::parse_follows("abc:4:32:0+2, def:1:8:3:5,bad:x:1:0, ghi:0:4:1:99");
        let got: Vec<_> = f.iter().map(|f| (f.hash.as_str(), f.view, f.stride, f.dwords.clone(), f.records)).collect();
        assert_eq!(got, [("abc", 4, 32, vec![0, 2], 2), ("def", 1, 8, vec![3], 5), ("ghi", 0, 4, vec![1], 16)]);
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_writers_range_is_hex_and_at_most_a_mebibyte() {
        assert_eq!(super::parse_range("0xaf4e70000:0x10000"), Some((0xa_f4e7_0000, 0x10000)));
        assert_eq!(super::parse_range("af4e70000:ffffffff"), Some((0xa_f4e7_0000, 0x10_0000)));
        assert_eq!(super::parse_range("af4e70000"), None);
        assert_eq!(super::parse_range("zz:10"), None);
    }
    /// A shader reading a root parameter as a root view takes the address
    /// of the root view the title set there, not root constants (see
    /// `Root::address`); the mesh pass reads the graphics ones.
    #[test]
    fn root_view_addresses_come_from_views_only() {
        let mut s = State::default();
        let address = 0xD_72C8_0000u64;
        s.set_constants(true, 8, &[address as u32, (address >> 32) as u32, 0, 0, 2, 2], 0);
        s.set_view(false, 3, 0x1234_5000);
        s.set_table(true, 2, 0x10);
        let read = |s: &State, compute, slot: u8, dword| s.user_value(compute, slot, RootType::Descriptor, dword);
        assert_eq!((read(&s, false, 3, 0), read(&s, false, 3, 1)), (0x1234_5000, 0));
        assert_eq!((read(&s, true, 8, 0), read(&s, true, 8, 1)), (0, 0), "constants read as a root view");
        assert_eq!(s.roots_ref(true).get(8).and_then(Root::address), None, "constants holding {address:#x}");
        assert_eq!(s.roots_ref(false).get(3).and_then(Root::address), Some(0x1234_5000));
        assert_eq!(s.roots_ref(true).get(2).and_then(Root::address), None, "a table is no address");
        // One dword of constants is no address either.
        s.set_constants(true, 9, &[7], 0);
        assert_eq!(s.roots_ref(true).get(9).and_then(Root::address), None);
        // The emulated mesh pass's compute bind reads the graphics roots.
        s.mesh_pass = true;
        assert_eq!(s.roots_ref(true).get(3).and_then(Root::address), Some(0x1234_5000));
    }

    /// The reason an inner step of an emulated mesh call gave is the one its
    /// note and count carry, an outer reason does not cover it, and the
    /// next call that fails without one is not given it.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn emulated_mesh_drops_keep_the_inner_reason() {
        not_run("no dynamic slots for root views");
        not_run_unless_named("compute pass not bound");
        assert_eq!(emulated_mesh_why(), "emulated mesh: no dynamic slots for root views");
        assert_eq!(take_not_run(), "reason not named", "taken, not left for the next call");
        not_run_unless_named("compute pass not bound");
        assert_eq!(emulated_mesh_why(), "emulated mesh: compute pass not bound");
    }

    use super::*;
    use crate::object::{HRESULT, S_OK};
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::core::s;

    /// Reads 16 dwords 64 bytes apart from `offset` past the root view
    /// (heap index in the table) as the translated shaders do: the root
    /// address's offset in the view plus their own.
    const SOURCE: &str = r#"
#define RS "DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), RootConstants(num32BitConstants=2, b0)"
ByteAddressBuffer src : register(t0);
RWByteAddressBuffer dst : register(u0);
cbuffer c : register(b0) { uint root; uint offset; }
[RootSignature(RS)]
[numthreads(16, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    dst.Store(id.x * 4, src.Load(root + offset + id.x * 64));
}
"#;

    fn compile() -> (ID3D12RootSignature, ID3D12PipelineState) {
        compile_cs(SOURCE)
    }

    /// A compute shader with its root signature inside (`RS`).
    fn compile_cs(source: &str) -> (ID3D12RootSignature, ID3D12PipelineState) {
        let host = crate::host::host().unwrap();
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        // SAFETY: the source and names outlive the call.
        unsafe {
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                s!("root"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
            .unwrap();
        }
        let code = code.unwrap();
        // SAFETY: the blob's own bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
        };
        // SAFETY: a compiled shader with its root signature inside.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, bytes).unwrap();
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                },
                ..Default::default()
            };
            let pso = host.device.CreateComputePipelineState(&desc).unwrap();
            (root, pso)
        }
    }

    /// A buffer's resource description as words.
    fn buffer_words(bytes: u64) -> [u32; 14] {
        [1, 0, 0, 0, bytes as u32, (bytes >> 32) as u32, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0]
    }

    /// A title buffer of `bytes` in memory of its own.
    fn buffer(bytes: u64) -> This {
        let desc = buffer_words(bytes);
        let properties = [1u32, 0, 0, 0, 0];
        let mut out = std::ptr::null();
        let iid = crate::object::guid(0x696442be, 0xa72e, 0x4059, [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad]);
        let made: HRESULT = crate::resource::create_committed(
            std::ptr::null(),
            properties.as_ptr().cast(),
            0,
            desc.as_ptr().cast(),
            0,
            std::ptr::null(),
            &iid,
            &mut out,
        );
        assert_eq!(made, S_OK);
        out
    }

    /// Root constants are read by their number: dword 4, the number that
    /// marks a root descriptor's view offset, was taken for that mark and the
    /// dispatch reading it dropped.
    #[test]
    fn root_constants_are_read_whatever_their_number() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let list = host.new_list().unwrap();
        let mut state = State::default();
        state.set_constants(true, 8, &[10, 11, 12, 13, 14, 15], 0);
        for dword in 0..6 {
            let u = victory_shader::emit::UserData { index: 0, slot: 8, root: RootType::Constants, dword };
            assert_eq!(state.user_dword(&list, true, &u), Ok(10 + dword), "dword {dword}");
        }
    }

    /// The causes of a missing root view offset are told apart.
    #[test]
    fn a_missing_root_view_offset_names_which_cause() {
        let of = |root: Option<Root>| root_view_offset(root.as_ref()).unwrap_err();
        assert_eq!(of(None), of(Some(Root::None)));
        assert_eq!(of(Some(Root::View(0))), "root view offset: a null root view");
        assert_eq!(of(None), "root view offset: the title set no root argument");
        assert_eq!(of(Some(Root::Table(64))), "root view offset: the root argument is not a view");
    }

    /// A root view that cannot be made says why, so the draw it drops is not
    /// counted with an empty reason.
    #[test]
    fn a_root_view_that_cannot_be_made_names_why() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let list = host.new_list().unwrap();
        let mut state = State::default();
        assert_eq!(state.root_view(&list, true, 0, false), Err("root view not set by the title"));
    }

    /// An indirect call without a host pipeline is one drop, under the
    /// pipeline's reason: not a second time under a reason of the indirect
    /// path, which would put it among the draws lost to other causes.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn an_indirect_call_without_a_pipeline_is_dropped_once() {
        let Some(host) = crate::host::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let list = host.new_list().unwrap();
        crate::pipeline::take_drops();
        // Kind 7: no other test's calls.
        assert!(!State::default().execute_indirect(&list, (7, 12, 1), 0, None));
        let drops = crate::pipeline::take_drops();
        let of_it: Vec<_> = drops
            .iter()
            .filter(|(why, _)| why == "no pipeline set" || why.starts_with("indirect kind 7"))
            .collect();
        assert_eq!(of_it, [&("no pipeline set".to_owned(), 1)]);
        let line = crate::pipeline::indirect_missing_line(1.0).unwrap();
        assert!(line.contains("kind 7 no pipeline set 1.0"), "{line}");
    }

    /// Root views (`victory_shader::emit`, "Root SRVs and root UAVs") through
    /// our device: a raw view of the host copy holding the root address,
    /// brought up to date from there to the copy's end, so data 1.5 MiB past
    /// the root address (a fixed 1 MiB window would miss it) reads right;
    /// reads past the copy's end read 0 (through a host root descriptor
    /// they would read whatever lay there). Two root addresses in one copy
    /// share its view. The output is read from its host copy, which another
    /// test's submission may bring up to date in between: its memory is
    /// write-watched, as the title's pools, and taken by each submission
    /// before the dispatch, so that no refresh copies the title's memory,
    /// never written, over what the shader wrote.
    #[test]
    fn root_views_reach_their_copy_and_read_zeros_past_it() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        const MIB: u64 = 1 << 20;
        let src = buffer(4 * MIB);
        let dst = resource_at_address(crate::watch::tests::pool(1) as u64, &buffer_words(256));
        let (src_bytes, _) = crate::resource::buffer_bytes(src).unwrap();
        let (dst_bytes, _) = crate::resource::buffer_bytes(dst).unwrap();
        let null = std::ptr::null();
        let heap_desc: [u32; 8] = [0, 8, 1, 0, 0, 0, 0, 0];
        let mut heap = null;
        let iid = crate::object::guid(0x8efb471d, 0x616c, 0x4f49, [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51]);
        assert_eq!(crate::descriptor::create_heap(null, heap_desc.as_ptr().cast(), &iid, &mut heap), S_OK);
        let title_heap = crate::descriptor::heap(heap);
        let uav: [u32; 10] = [39, 1, 0, 0, 64, 0, 0, 0, 1, 0];
        crate::descriptor::create_uav(null, dst, null, &uav, title_heap.start + 32);
        let heap_host = title_heap.host().expect("a host view heap");
        let (root, pso) = compile();
        let list = host.new_list().unwrap();
        let out = crate::shadow::find(dst_bytes as u64, 256).expect("the output's host copy");
        let src = src_bytes as u64;
        let cases = [
            // Data 1.5 MiB past the root address.
            (src + 0x100, 0x18_0000u32, (0..16).map(|k| 0x5000 + k).collect::<Vec<u32>>()),
            // The copy's last 256 bytes: four lanes inside, the rest past it.
            (src + 4 * MIB - 256, 0, (0..16).map(|k| if k < 4 { 0x7000 + k } else { 0 }).collect()),
        ];
        for (round, (address, offset, want)) in cases.into_iter().enumerate() {
            if round > 0 {
                list.reset();
            }
            // The title writes after recording, before submitting.
            let mut state = State::default();
            state.set_heaps(&[heap]);
            state.set_view(true, 0, address);
            let (index, at) = state.root_view(&list, true, 0, false).expect("a root view");
            assert_eq!(u64::from(at), address - src, "the root address's offset in the copy");
            state.set_view(true, 1, address - 0x40);
            let other = state.root_view(&list, true, 1, false).expect("a root view");
            assert_eq!(other, (index, at - 0x40), "one view per copy");
            let constants = [at, offset];
            // SAFETY: an open list, live objects of ours.
            unsafe {
                list.list.SetDescriptorHeaps(&[Some(heap_host.heap.clone())]);
                list.list.SetComputeRootSignature(&root);
                list.list.SetComputeRootDescriptorTable(0, heap_host.gpu(index));
                list.list.SetComputeRootDescriptorTable(1, heap_host.gpu(1));
                list.list.SetComputeRoot32BitConstants(2, 2, constants.as_ptr().cast(), 0);
                list.list.SetPipelineState(&pso);
                list.list.Dispatch(1, 1, 1);
            }
            out.refresh(&list, dst_bytes as u64, 256);
            list.close();
            for k in 0..16u64 {
                let at = address + u64::from(offset) + 64 * k;
                if at + 4 <= src + 4 * MIB {
                    let value = if round == 0 { 0x5000 + k as u32 } else { 0x7000 + k as u32 };
                    // SAFETY: inside the title buffer.
                    unsafe { (at as *mut u32).write(value) };
                }
            }
            host.execute(&[&list]);
            assert!(!out.stale(dst_bytes as usize, 256), "round {round}: a refresh would copy over the output");
            assert_eq!(out.read_host(dst_bytes as u64, 16), want, "round {round}");
        }
    }

    /// Title memory of `bytes` (64 KiB aligned) for textures at an address.
    fn title_memory(bytes: usize) -> u64 {
        let layout = std::alloc::Layout::from_size_align(bytes, 1 << 16).unwrap();
        // SAFETY: a non-zero size; leaked, as title memory outlives a test.
        unsafe { std::alloc::alloc_zeroed(layout) as u64 }
    }

    /// A 2D resource description as words: size, format, layout, flags.
    fn texture_words(width: u32, height: u32, format: u32, layout: u32, flags: u32) -> [u32; 14] {
        [3, 0, 0, 0, width, 0, height, 1 | 1 << 16, format, 1, 0, layout, flags, 0]
    }

    /// A title resource (object) at `address`.
    fn resource_at_address(address: u64, words: &[u32; 14]) -> This {
        let iid = crate::object::guid(0x696442be, 0xa72e, 0x4059, [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad]);
        let mut out = std::ptr::null();
        let made = crate::resource::create_at_address(std::ptr::null(), address, words.as_ptr().cast(), 0, std::ptr::null(), &iid, &mut out);
        assert_eq!(made, S_OK);
        out
    }

    /// A placed shader view (device 0x230) of a 2D texture at `address`.
    fn placed_view(address: u64, words: [u32; 14]) -> View {
        let mut desc = [0u32; 16];
        desc[..6].copy_from_slice(&[words[8], 4, 0x1688, 0, 0, 1]);
        (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
        View::Placed(false, words, desc)
    }

    fn used(kind: ResourceType) -> UsedResource {
        UsedResource {
            kind,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        }
    }

    /// Slots of a shader-visible view heap of ours.
    struct Slots(ID3D12DescriptorHeap, u32);

    impl Slots {
        fn new(n: u32) -> Self {
            let host = crate::host::host().unwrap();
            let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: n,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            };
            // SAFETY: plain creation.
            let heap = unsafe { host.device.CreateDescriptorHeap(&desc) }.unwrap();
            // SAFETY: a plain query.
            let step = unsafe { host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
            Slots(heap, step)
        }

        fn make(&self, i: u32, view: &View) {
            // SAFETY: a live heap.
            let mut at = unsafe { self.0.GetCPUDescriptorHandleForHeapStart() };
            at.ptr += (i * self.1) as usize;
            assert!(crate::descriptor::host::make_view(view, at).is_some(), "slot {i} made");
        }

        fn gpu(&self, i: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
            // SAFETY: a live shader-visible heap.
            let mut at = unsafe { self.0.GetGPUDescriptorHandleForHeapStart() };
            at.ptr += u64::from(i * self.1);
            at
        }
    }

    /// Records a dispatch of `pso` over `groups` with the table at slot
    /// `table` as parameter 0 and, if given, root UAV `out` as parameter 1.
    fn run(
        list: &HostList,
        slots: &Slots,
        (root, pso): &(ID3D12RootSignature, ID3D12PipelineState),
        table: u32,
        out: Option<&ID3D12Resource>,
        groups: (u32, u32),
    ) {
        // SAFETY: an open list and live objects.
        unsafe {
            list.list.SetDescriptorHeaps(&[Some(slots.0.clone())]);
            list.list.SetComputeRootSignature(root);
            list.list.SetPipelineState(pso);
            list.list.SetComputeRootDescriptorTable(0, slots.gpu(table));
            if let Some(out) = out {
                list.list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress());
            }
            list.list.Dispatch(groups.0, groups.1, 1);
        }
    }

    const READ: &str = r#"
#define RS "DescriptorTable(SRV(t0)), UAV(u1)"
Texture2D<float4> t : register(t0);
RWByteAddressBuffer o : register(u1);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    o.Store4((id.y * 64 + id.x) * 16, asuint(t.Load(int3(id.xy, 0))));
}
"#;

    /// One texture memory written through an unordered view of a resource
    /// object in one format and read through a placed view in another: a
    /// castable pair shares one host texture (no copy), a pair of other
    /// shapes over the same bytes (block-compressed against plain) is two,
    /// bridged by a copy at the read.
    #[test]
    fn a_texture_written_in_one_format_reads_in_another_through_a_placed_view() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let slots = Slots::new(4);
        let read = compile_cs(READ);
        let (out, data) = host.shared_buffer(64 * 64 * 16).unwrap();
        // Format written and size, what the shader writes, format read and
        // size, the texel expected, whether one host texture.
        type Case = (u32, u32, &'static str, u32, u32, [f32; 4], bool);
        let cases: [Case; 2] = [
            // R32_UINT holding R9G9B9E5 (1, 0.5, 0.25): the sky's tables.
            (
                42,
                64,
                "RWTexture2D<uint> o : register(u0); void put(uint2 p) { o[p] = 256u | 128u << 9 | 64u << 18 | 16u << 27; }",
                67,
                64,
                [1.0, 0.5, 0.25, 1.0],
                true,
            ),
            // R32G32_UINT blocks read as BC1: solid red blocks.
            (
                17,
                16,
                "RWTexture2D<uint2> o : register(u0); void put(uint2 p) { o[p] = uint2(0xF800, 0); }",
                71,
                64,
                [1.0, 0.0, 0.0, 1.0],
                false,
            ),
        ];
        for (round, (written, size, put, format, read_size, want, shared)) in cases.into_iter().enumerate() {
            let address = title_memory(1 << 20);
            let object = resource_at_address(address, &texture_words(size, size, written, 0x105, 4));
            let view = placed_view(address, texture_words(read_size, read_size, format, 0x105, 0));
            let Some(View::Shader(placed, _)) = crate::descriptor::host::placed_texture(&view) else {
                panic!("round {round}: a placed texture");
            };
            let a = crate::resource::host_copy(object).unwrap();
            let b = crate::resource::host_copy(placed as This).unwrap();
            assert_eq!(std::sync::Arc::ptr_eq(&a, &b), shared, "round {round}: one host texture");
            let unordered = View::Unordered(object as usize, 0, Some([written, 4, 0, 0, 0, 0, 0, 0, 0, 0]));
            slots.make(0, &unordered);
            slots.make(1, &view);
            let write = compile_cs(&format!(
                "#define RS \"DescriptorTable(UAV(u0))\"\n{put}\n[RootSignature(RS)]\n[numthreads(8, 8, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) {{ put(id.xy); }}"
            ));
            let list = host.new_list().unwrap();
            let copies = crate::texture::ALIAS_COPIES.load(Ordering::Relaxed);
            readable(&list, &used(ResourceType::Uav), &unordered, false);
            run(&list, &slots, &write, 0, None, (size / 8, size / 8));
            readable(&list, &used(ResourceType::Srv), &view, false);
            run(&list, &slots, &read, 1, Some(&out), (read_size / 8, read_size / 8));
            list.close();
            host.execute(&[&list]);
            let copied = crate::texture::ALIAS_COPIES.load(Ordering::Relaxed) > copies;
            assert_eq!(copied, !shared, "round {round}: a copy only where not shared");
            let n = read_size as usize;
            for i in [0usize, 7, n * 9 + 33, n * n - 1] {
                let (x, y) = (i % n, i / n);
                // SAFETY: inside the mapped output.
                let got = unsafe { (data.add((y * 64 + x) * 16) as *const [f32; 4]).read() };
                assert_eq!(got, want, "round {round} texel {x},{y}");
            }
        }
    }

    /// A texture made in a stand-in ([`crate::resource::written_format`])
    /// reads and writes in the stand-in through views in the title's own
    /// format: its bytes are the stand-in's, so a view that reinterprets
    /// them in that format reads other colours. A title texture that really
    /// is in the stand-in's format still reinterprets its bytes in a view of
    /// the other one.
    #[test]
    fn a_view_in_the_titles_format_of_a_stand_in_takes_the_stand_in() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        if crate::resource::written_format(67) == 67 {
            eprintln!("the host writes R9G9B9E5: nothing tested");
            return;
        }
        let slots = Slots::new(8);
        let read = compile_cs(READ);
        let write = compile_cs(
            "#define RS \"DescriptorTable(UAV(u0))\"\nRWTexture2D<float4> o : register(u0);\n[RootSignature(RS)]\n[numthreads(8, 8, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) { o[id.xy] = float4(1, 0.5, 0.25, 1); }",
        );
        let (out, data) = host.shared_buffer(64 * 64 * 16).unwrap();
        const WRITTEN: [f32; 4] = [1.0, 0.5, 0.25, 1.0];
        // R11G11B10 (1, 0.5, 0.25) is 0x681c03c0: as R9G9B9E5, exponent 13
        // over mantissas 448, 1 and 7.
        const REINTERPRETED: [f32; 4] = [448.0 / 2048.0, 1.0 / 2048.0, 7.0 / 2048.0, 1.0];
        // The title's format, the formats of the writing and reading views,
        // whether the read goes through a placed view, the texel expected.
        let cases: [(u32, u32, u32, bool, [f32; 4]); 4] = [
            // The host's own writer (the PC upscaler), then the title's view.
            (67, 10, 67, false, WRITTEN),
            // The title's unordered view in its own format.
            (67, 67, 67, false, WRITTEN),
            // A placed view of that memory in the title's format.
            (67, 10, 67, true, WRITTEN),
            // Really R11G11B10: the other format reads its bytes.
            (26, 26, 67, false, REINTERPRETED),
        ];
        for (round, (title, written, format, through_placed, want)) in cases.into_iter().enumerate() {
            let address = title_memory(1 << 20);
            let object = resource_at_address(address, &texture_words(64, 64, title, 0x105, 5));
            let unordered = View::Unordered(object as usize, 0, Some([written, 4, 0, 0, 0, 0, 0, 0, 0, 0]));
            let view = if through_placed {
                placed_view(address, texture_words(64, 64, format, 0x105, 0))
            } else {
                View::Shader(object as usize, Some([format, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0]))
            };
            slots.make(0, &unordered);
            slots.make(1, &view);
            let list = host.new_list().unwrap();
            readable(&list, &used(ResourceType::Uav), &unordered, false);
            run(&list, &slots, &write, 0, None, (8, 8));
            readable(&list, &used(ResourceType::Srv), &view, false);
            run(&list, &slots, &read, 1, Some(&out), (8, 8));
            list.close();
            host.execute(&[&list]);
            // SAFETY: inside the mapped output.
            let got = unsafe { data.add((9 * 64 + 33) * 16).cast::<[f32; 4]>().read() };
            assert_eq!(got, want, "round {round}");
        }
    }

    /// A depth texture with stencil (the console's 16-bit depth, the
    /// host's 24-bit) written through unordered views of its planes, then
    /// read as depth and stencil: the 16-bit depth arrives in 24 bits as
    /// the host converts the same value, the stencil as written. Rendered
    /// as depth (a clear), then used through the unordered view: back in
    /// 16 bits.
    #[test]
    fn a_depth_texture_written_through_unordered_views_reads_as_depth() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let slots = Slots::new(4);
        let address = title_memory(1 << 22);
        let depth = resource_at_address(address, &texture_words(64, 64, 118, 0, 2));
        let copy = crate::resource::host_copy(depth).expect("a host depth texture");
        let planes = [
            View::Unordered(depth as usize, 0, Some([56, 4, 0, 0, 0, 0, 0, 0, 0, 0])),
            View::Unordered(depth as usize, 0, Some([62, 4, 0, 1, 0, 0, 0, 0, 0, 0])),
        ];
        slots.make(0, &planes[0]);
        slots.make(1, &planes[1]);
        let reads = [
            View::Shader(depth as usize, Some([119, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0])),
            View::Shader(depth as usize, Some([120, 4, 0x1688, 0, 0, 1, 1, 0, 0, 0])),
        ];
        slots.make(2, &reads[0]);
        slots.make(3, &reads[1]);
        let write = compile_cs(
            r#"
#define RS "DescriptorTable(UAV(u0, numDescriptors=2))"
RWTexture2D<float> d : register(u0);
RWTexture2D<uint> s : register(u1);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    d[id.xy] = (1 + id.x + 64 * id.y) * (1.0 / 65535.0);
    s[id.xy] = (id.x ^ id.y) & 0xff;
}
"#,
        );
        let read = compile_cs(
            r#"
#define RS "DescriptorTable(SRV(t0, numDescriptors=2)), UAV(u1)"
Texture2D<float> d : register(t0);
Texture2D<uint2> s : register(t1);
RWByteAddressBuffer o : register(u1);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    o.Store2((id.y * 64 + id.x) * 8, uint2(asuint(d.Load(int3(id.xy, 0))), s.Load(int3(id.xy, 0)).g));
}
"#,
        );
        let (out, data) = host.shared_buffer(64 * 64 * 8).unwrap();
        // The depth texture's planes as bytes, read back after.
        // SAFETY: a live resource.
        let dd = unsafe { copy.texture().GetDesc() };
        let mut f = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
        let mut total = 0;
        // SAFETY: outputs for two subresources.
        unsafe { host.device.GetCopyableFootprints(&dd, 0, 2, 0, Some(f.as_mut_ptr()), None, None, Some(&mut total)) };
        let (raw, raw_data) = host.shared_buffer(total).unwrap();
        let list = host.new_list().unwrap();
        for v in &planes {
            readable(&list, &used(ResourceType::Uav), v, false);
        }
        run(&list, &slots, &write, 0, None, (8, 8));
        for v in &reads {
            readable(&list, &used(ResourceType::Srv), v, false);
        }
        assert!(list.take_rebind(), "the conversion ran in the list");
        run(&list, &slots, &read, 2, Some(&out), (8, 8));
        crate::list::ensure_state(&list, depth, 0x800);
        let at = |r: &ID3D12Resource, sub: u32| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the copy does not release.
            pResource: unsafe { std::mem::transmute_copy(r) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        let to = |fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&raw) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        // SAFETY: an open list, the texture in the copy source state.
        unsafe {
            list.list.CopyTextureRegion(&to(f[0]), 0, 0, 0, &at(copy.texture(), 0), None);
            list.list.CopyTextureRegion(&to(f[1]), 0, 0, 0, &at(copy.texture(), 1), None);
        }
        list.close();
        host.execute(&[&list]);
        let d24 = |u: u32| u * 256 + (u * 255 + 32767) / 65535;
        for (x, y) in [(0usize, 0usize), (5, 0), (63, 2), (17, 40), (63, 63)] {
            let k = (1 + x + 64 * y) as u32;
            // SAFETY: inside the mapped buffers.
            let [depth_bits, stencil] = unsafe { (data.add((y * 64 + x) * 8) as *const [u32; 2]).read() };
            let got = f32::from_bits(depth_bits);
            assert!((got - k as f32 / 65535.0).abs() < 1e-7, "depth at {x},{y}: {got}");
            assert_eq!(stencil, ((x ^ y) & 0xff) as u32, "stencil at {x},{y}");
            // SAFETY: inside the mapped buffer, by the footprints.
            let (word, byte) = unsafe {
                (
                    (raw_data.add(f[0].Offset as usize + y * f[0].Footprint.RowPitch as usize + x * 4) as *const u32).read(),
                    raw_data.add(f[1].Offset as usize + y * f[1].Footprint.RowPitch as usize + x).read(),
                )
            };
            assert_eq!(word & 0xff_ffff, d24(k), "24-bit depth at {x},{y}");
            assert_eq!(u32::from(byte), ((x ^ y) & 0xff) as u32);
        }
        // Rendered as depth (a clear of both planes), then used through
        // the unordered view: copied to the twin, converted back.
        list.reset();
        crate::list::ensure_state(&list, depth, 0x10);
        let dsv = D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_D24_UNORM_S8_UINT,
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let handle = host.dsv(copy.texture(), Some(&dsv));
        // SAFETY: an open list, the texture in the depth write state.
        unsafe {
            list.list.ClearDepthStencilView(handle, D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL, 0.5, 0x11, None)
        };
        readable(&list, &used(ResourceType::Uav), &planes[0], false);
        let twin = copy.twin.get().and_then(Option::as_ref).expect("a twin");
        let mut g = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
        for (p, plane) in twin.planes.iter().enumerate() {
            // SAFETY: a live resource.
            let pd = unsafe { plane.texture().GetDesc() };
            // SAFETY: an output for one subresource.
            unsafe { host.device.GetCopyableFootprints(&pd, 0, 1, f[p].Offset, Some(&mut g[p]), None, None, None) };
            if let Some(b) = list.move_texture(plane, 0x800) {
                // SAFETY: an open list.
                unsafe { list.list.ResourceBarrier(&[b]) };
            }
        }
        // SAFETY: an open list, the twin's planes in the copy source state.
        unsafe {
            list.list.CopyTextureRegion(&to(g[0]), 0, 0, 0, &at(twin.planes[0].texture(), 0), None);
            list.list.CopyTextureRegion(&to(g[1]), 0, 0, 0, &at(twin.planes[1].texture(), 0), None);
        }
        list.close();
        host.execute(&[&list]);
        for (x, y) in [(0usize, 0usize), (63, 63)] {
            // SAFETY: inside the mapped buffer, by the footprints.
            let (half, byte) = unsafe {
                (
                    (raw_data.add(g[0].Offset as usize + y * g[0].Footprint.RowPitch as usize + x * 2) as *const u16).read(),
                    raw_data.add(g[1].Offset as usize + y * g[1].Footprint.RowPitch as usize + x).read(),
                )
            };
            assert_eq!(half, 32768, "16-bit depth at {x},{y}");
            assert_eq!(byte, 0x11, "stencil at {x},{y}");
        }
    }


    /// Unordered-access-only 1D and 3D title textures (the colour grading
    /// bakes: a 4096 R32_FLOAT curve, a 64^3 RGBA16F table) keep what a
    /// dispatch writes through their unordered views, whole (a 3D view of
    /// every depth slice, -1), and a shader view reads it.
    #[test]
    fn unordered_1d_and_3d_textures_keep_their_writes() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let slots = Slots::new(2);
        let (out, data) = host.shared_buffer(64 * 64 * 16).unwrap();
        // Description words (dimension, width, height, depth | mips << 16,
        // format), the unordered view's and shader view's words, the
        // shaders' bodies, groups, a texel to check and its value.
        type Case = ([u32; 5], [u32; 10], [u32; 10], &'static str, &'static str, (u32, u32), [f32; 4]);
        let cases: [Case; 2] = [
            (
                [2, 4096, 1, 1 | 1 << 16, 41],
                [41, 2, 0, 0, 0, 0, 0, 0, 0, 0],
                [41, 2, 0x1688, 0, 0, 1, 0, 0, 0, 0],
                "RWTexture1D<float> o : register(u0); void put(uint3 p) { if (p.y == 0 && p.z == 0) o[p.x] = p.x * 0.25; }",
                "Texture1D<float4> t : register(t0); float4 get(uint3 p) { return t.Load(int2(p.y * 64 + p.x, 0)); }",
                (512, 1),
                [(2 * 64 + 7) as f32 * 0.25, 0.0, 0.0, 1.0],
            ),
            (
                [4, 64, 64, 64 | 1 << 16, 10],
                [10, 8, 0, 0, u32::MAX, 0, 0, 0, 0, 0],
                [10, 8, 0x1688, 0, 0, 1, 0, 0, 0, 0],
                "RWTexture3D<float4> o : register(u0); void put(uint3 p) { o[p] = float4(p, 1) / 64; }",
                "Texture3D<float4> t : register(t0); float4 get(uint3 p) { return t.Load(int4(p.x, p.y, 40, 0)); }",
                (8, 8),
                [7.0 / 64.0, 2.0 / 64.0, 40.0 / 64.0, 1.0 / 64.0],
            ),
        ];
        for (round, (d, uav, srv, put, get, groups, want)) in cases.into_iter().enumerate() {
            let address = title_memory(1 << 22);
            let words = [d[0], 0, 0, 0, d[1], 0, d[2], d[3], d[4], 1, 0, 0, 4, 0];
            let texture = resource_at_address(address, &words);
            let unordered = View::Unordered(texture as usize, 0, Some(uav));
            let shader = View::Shader(texture as usize, Some(srv));
            slots.make(0, &unordered);
            slots.make(1, &shader);
            let write = compile_cs(&format!(
                "#define RS \"DescriptorTable(UAV(u0))\"\n{put}\n[RootSignature(RS)]\n[numthreads(8, 8, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) {{ for (uint z = 0; z < 64; z++) put(uint3(id.xy, z)); }}"
            ));
            let read = compile_cs(&format!(
                "#define RS \"DescriptorTable(SRV(t0)), UAV(u1)\"\n{get}\nRWByteAddressBuffer o : register(u1);\n[RootSignature(RS)]\n[numthreads(8, 8, 1)]\nvoid main(uint3 id : SV_DispatchThreadID) {{ o.Store4((id.y * 64 + id.x) * 16, asuint(get(id))); }}"
            ));
            let list = host.new_list().unwrap();
            readable(&list, &used(ResourceType::Uav), &unordered, false);
            run(&list, &slots, &write, 0, None, groups);
            readable(&list, &used(ResourceType::Srv), &shader, false);
            run(&list, &slots, &read, 1, Some(&out), (8, 8));
            list.close();
            host.execute(&[&list]);
            // SAFETY: inside the mapped output: texel (7, 2) of the read.
            let got = unsafe { (data.add((2 * 64 + 7) * 16) as *const [f32; 4]).read() };
            assert_eq!(got, want, "round {round}");
        }
    }

    /// A structured view the title places off its buffer's elements (the
    /// culling constants at a ring position) is made over a copy of its own
    /// bytes; one on an element views the buffer's copy.
    #[test]
    fn structured_views_off_their_buffers_elements_get_their_own_copy() {
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let src = buffer(1 << 16);
        let (bytes, _) = crate::resource::buffer_bytes(src).unwrap();
        let start = bytes as u64;
        // SAFETY: a plain CPU-side heap of one view.
        let cpu: ID3D12DescriptorHeap = unsafe {
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                ..Default::default()
            })
        }
        .unwrap();
        // SAFETY: a live heap.
        let at = unsafe { cpu.GetCPUDescriptorHandleForHeapStart() };
        // Four 456-byte elements placed at `address` (resource and view
        // descriptions as the title passes them to device 0x230).
        let view = |address: u64| {
            let resource: [u32; 14] = [1, 0, 0, 0, 4 * 456, 0, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
            let mut desc = [0u32; 16];
            desc[..10].copy_from_slice(&[0, 1, 5768, 0, 0, 0, 4, 456, 0, 0]);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(false, resource, desc)
        };
        let whole = crate::shadow::find(start, 1 << 16).unwrap();
        let own = |address: u64| {
            let made = crate::descriptor::host::make_view(&view(address), at).expect("a view");
            windows::core::Interface::as_raw(&made) != windows::core::Interface::as_raw(&whole.buffer)
        };
        // The host's view is raw: it starts on a multiple of 16 bytes (an
        // element of 456 is not one every time) as well as on an element.
        assert!(!own(start + 2 * 456), "on an element: the buffer's copy");
        assert!(own(start + 456), "on an element, not 16");
        assert!(own(start + 100), "off: its own bytes");
        let (copy, address, len) = crate::descriptor::host::view_copy(&view(start + 100)).unwrap();
        assert_eq!((copy.range(), address, len), ((start + 100, 4 * 456), start + 100, 4 * 456));
        drop(copy);
        // A slot made from the view holds its copy: after more than a
        // thousand other views' copies, draws still find (and refresh) the
        // copy the slot shows; rewritten, the slot lets it go.
        let null = std::ptr::null();
        let heap_desc: [u32; 8] = [0, 8, 1, 0, 0, 0, 0, 0];
        let mut heap = null;
        let iid = crate::object::guid(0x8efb471d, 0x616c, 0x4f49, [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51]);
        assert_eq!(crate::descriptor::create_heap(null, heap_desc.as_ptr().cast(), &iid, &mut heap), S_OK);
        let slots = crate::descriptor::heap(heap).host().expect("a host view heap");
        slots.make_at(0, &view(start + 100));
        let shown = std::sync::Arc::downgrade(&crate::descriptor::host::view_copy(&view(start + 100)).unwrap().0);
        for k in 1..1200 {
            if (100 + 4 * k) % 456 != 0 {
                crate::descriptor::host::view_copy(&view(start + 100 + 4 * k)).unwrap();
            }
        }
        let found = crate::descriptor::host::view_copy(&view(start + 100)).unwrap().0;
        assert!(shown.upgrade().is_some_and(|s| std::sync::Arc::ptr_eq(&s, &found)), "the slot's copy");
        drop(found);
        slots.make_null(0);
        assert!(shown.upgrade().is_none(), "released with the slot");
    }
}
