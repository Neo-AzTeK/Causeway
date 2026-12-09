//! Command queues. Submitted lists run on the host GPU and are waited for,
//! so fence signals complete at once.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::ffi::c_void;

static SHOWN_PLANES: [AtomicUsize; 8] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

static SHOWN_HOSTS: [AtomicUsize; 8] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

fn record_shown_plane(r: usize, host_raw: usize) {
    for (arr, val) in [(&SHOWN_PLANES, r), (&SHOWN_HOSTS, host_raw)] {
        if val == 0 {
            continue;
        }
        for slot in arr {
            let cur = slot.load(Ordering::Relaxed);
            if cur == val {
                break;
            }
            if cur == 0 && slot.compare_exchange(0, val, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                break;
            }
        }
    }
}

pub(crate) fn is_shown_plane(r: usize) -> bool {
    r != 0 && SHOWN_PLANES.iter().any(|s| s.load(Ordering::Relaxed) == r)
}

pub(crate) fn is_shown_host(host_raw: usize) -> bool {
    host_raw != 0 && SHOWN_HOSTS.iter().any(|s| s.load(Ordering::Relaxed) == host_raw)
}

/// Swapchain planes written by a native Vulkan compute dispatch this frame:
/// `(plane This, title VA, byte length)`. `present()` reads the title memory
/// and uploads it to the host texture, since compute writes go to title memory
/// (via the sparse BDA readback) rather than a graphics `VkRenderTarget`.
static COMPUTE_PLANE_WRITES: std::sync::Mutex<Vec<(usize, u64, usize)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn record_compute_plane_write(res: usize, addr: u64, len: usize) {
    if res == 0 || len == 0 {
        return;
    }
    let mut w = COMPUTE_PLANE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    if !w.iter().any(|&(r, a, _)| r == res && a == addr) {
        w.push((res, addr, len));
        tracing::info!(res, addr, len, "compute dispatch writes a shown swapchain plane");
    }
}

/// Copies `[addr, addr + len)` from title memory into a fresh `Vec`, reading
/// only committed, readable pages (holes read as zero) so a partially
/// committed or guarded allocation cannot fault.
fn read_title_memory(addr: u64, len: usize) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
    };
    if addr == 0 || len == 0 {
        return None;
    }
    let end = addr.checked_add(len as u64)?;
    let mut out = vec![0u8; len];
    let mut p = addr as usize;
    let endp = end as usize;
    while p < endp {
        // SAFETY: `MEMORY_BASIC_INFORMATION` is plain data; all-zero is valid.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `VirtualQuery` only inspects the address and writes `info`, which is live.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        if n == 0 {
            break;
        }
        let next = (info.BaseAddress as usize)
            .saturating_add(info.RegionSize)
            .min(endp);
        if next <= p {
            break;
        }
        let readable = info.State == MEM_COMMIT
            && info.Protect != 0
            && info.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0;
        if readable {
            let chunk = next - p;
            let off = p - addr as usize;
            // SAFETY: `VirtualQuery` confirmed `[p, p + chunk)` is committed/readable;
            // `out` has room for the whole range.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    p as *const u8,
                    out.as_mut_ptr().add(off),
                    chunk,
                );
            }
        }
        p = next;
    }
    Some(out)
}

/// Takes (clears) the recorded compute-written swapchain planes.
pub(crate) fn take_compute_plane_writes() -> Vec<(usize, u64, usize)> {
    let mut w = COMPUTE_PLANE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *w)
}

/// The render-target key of the last native Vulkan graphics draw this frame.
/// `present()` falls back to it when the shown plane has neither a render
/// target of its own nor a compute write (i.e. the FSR composite is absent),
/// so the last rendered scene is shown instead of black.
static LAST_GRAPHICS_RT: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn set_last_graphics_rt(key: usize) {
    LAST_GRAPHICS_RT.store(key, Ordering::Relaxed);
}

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUEUE, S_OK, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const QUEUE_IIDS: [Iid; 4] = [
    guid(
        0x0ec870a6,
        0x5d7e,
        0x4c22,
        [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    nodes: u32,
}

/// The title reads the list type right after the header.
#[repr(C)]
struct Queue {
    object: Object,
    kind: u32,
    desc: QueueDesc,
}
const _: () = assert!(std::mem::offset_of!(Queue, kind) == 0x10);

fn queue<'a>(this: This) -> &'a Queue {
    // SAFETY: called from queue methods only.
    unsafe { &*this.cast::<Queue>() }
}

pub(crate) extern "system" fn create(
    _: This,
    desc: *const QueueDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "command queue");
    let queue = Box::new(Queue {
        object: if crate::device::newer() {
            Object::new(&NEWER_FUNCTIONS)
        } else {
            Object::new(&FUNCTIONS)
        },
        kind: desc.kind,
        desc,
    });
    object::hand_out(QUEUE, queue, iid, &QUEUE_IIDS, out)
}

/// The console's queue description: an engine or pipe and a queue on it
/// in place of PC's priority and node mask.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

/// Device method `CreateCommandQueueX`. The host picks engines itself, so
/// the queue is created as on PC.
pub(crate) extern "system" fn create_x(
    this: This,
    desc: *const QueueDescX,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&x) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(desc = ?x, "console command queue");
    let desc = QueueDesc {
        kind: x.kind,
        priority: 0,
        flags: x.flags,
        nodes: 1,
    };
    create(this, &desc, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUEUE,
        iid,
        object::is(iid, &QUEUE_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Queue>(this)
}

/// Runs the lists' host lists and waits for them, or with
/// `VICTORY_ASYNC=1` leaves them running (`Host::execute_title`).
extern "system" fn execute(_: This, count: u32, lists: *const This) {
    if lists.is_null() {
        return;
    }
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        // SAFETY: the title passes `count` lists.
        let lists = unsafe { std::slice::from_raw_parts(lists, count as usize) };
        let host_lists: Vec<_> = lists
            .iter()
            .filter_map(|&l| crate::list::host_list(l))
            .collect();
        host.execute_title(&host_lists);
        #[cfg(feature = "diagnostics")]
        for &l in lists {
            crate::list::with_state(l, |_, state| state.executed());
        }
        return;
    }
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!(count, "command lists submitted; no host GPU runs them");
    }
}

/// Bytes between two present planes' descriptions (measured: the second
/// plane's token follows nine words after the first's).
const PLANE_BYTES: usize = 72;

/// The start of a present plane: frame token, then the plane's resources.
#[repr(C)]
pub(crate) struct Plane {
    token: u64,
    count: u32,
    resources: *const This,
}

/// The first resource of each of `planes` plane descriptions at
/// `parameters`, bottom first, each named once (a plane naming none, or one
/// named below, is left out).
///
/// # Safety
///
/// `parameters` holds `planes` descriptions [`PLANE_BYTES`] apart, each
/// listing `count` resources.
unsafe fn plane_resources(planes: u32, parameters: *const Plane) -> Vec<This> {
    let mut found: Vec<This> = Vec::new();
    for i in 0..planes as usize {
        // SAFETY: within the caller's descriptions.
        let Some(plane) = (unsafe { parameters.byte_add(i * PLANE_BYTES).as_ref() }) else {
            break;
        };
        if plane.count == 0 || plane.resources.is_null() {
            continue;
        }
        // SAFETY: the plane lists `count` resources.
        let resource = unsafe { *plane.resources };
        if !resource.is_null() && !found.contains(&resource) {
            found.push(resource);
        }
    }
    found
}
/// Submission tagged with the frame it belongs to `(count, lists, frame
/// token, flags)`; frames are paced elsewhere, so it runs as a plain one.
extern "system" fn execute_x(this: This, count: u32, lists: *const This, _token: u64, _flags: u32) {
    execute(this, count, lists);
}
/// Signal with sync settings for the top and bottom of the pipe; as
/// `signal`.
extern "system" fn signal2_x(
    this: This,
    fence: This,
    value: u64,
    _bottom: *const u8,
    _top: *const u8,
) -> HRESULT {
    signal(this, fence, value)
}
/// Markers and events only matter to profilers.
extern "system" fn marker(_: This) {}
extern "system" fn signal(_: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() {
        return E_INVALIDARG;
    }
    // Submissions are complete when they return, so it signals at once;
    // one left running (`VICTORY_ASYNC`) signals once it is complete.
    // Lists held back to merge run first: the signal follows them.
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        host.flush();
        if host.defer_signal(fence, value) {
            return S_OK;
        }
    }
    crate::fence::signal(fence, value)
}
/// A queue wait does not block. Earlier submissions have completed when they
/// return (`host`), so their signals are reached; one left running signals
/// later, and our submissions run in order on one queue anyway.
/// shortcut: a value signalled only later (by the CPU, or a submission still
/// to come) does not hold this queue's later work back. Revise if a title
/// waits for one, or if submissions overlap.
extern "system" fn wait(_: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() {
        return E_INVALIDARG;
    }
    // Diagnostics: a wait for a value not reached yet is the shortcut above
    // being taken; the first few are logged, then every 256th.
    #[cfg(feature = "diagnostics")]
    {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SEEN: AtomicU64 = AtomicU64::new(0);
        static UNMET: AtomicU64 = AtomicU64::new(0);
        let now = crate::fence::value(fence);
        let seen = SEEN.fetch_add(1, Relaxed) + 1;
        if now < value {
            let unmet = UNMET.fetch_add(1, Relaxed) + 1;
            if unmet <= 40 || unmet.is_multiple_of(256) {
                tracing::warn!(value, now, seen, unmet, fence = format_args!("{fence:p}"), "probe: a queue waits for a fence value not reached yet");
            }
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = value;
    S_OK
}
/// Ticks per second of GPU timestamps (see [`Written::GpuTimestamp`]).
extern "system" fn timestamp_frequency(_: This, out: *mut u64) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(TIMESTAMP_FREQUENCY) };
    S_OK
}
const TIMESTAMP_FREQUENCY: u64 = 100_000_000;

/// What a list's bottom-of-pipe write stores when the list has run.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Written {
    Value(u64),
    /// The GPU clock: [`TIMESTAMP_FREQUENCY`] ticks per second since the
    /// process started (our GPU work is done on the CPU's timeline).
    GpuTimestamp,
    /// The CPU's performance counter.
    SystemTimestamp,
}

impl Written {
    /// Stores the low `bytes` (4 or 8) of the value at `at`.
    pub(crate) fn write(self, at: *mut u8, bytes: usize) {
        let value = match self {
            Written::Value(v) => v,
            Written::GpuTimestamp => {
                static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
                (elapsed.as_nanos() / (1_000_000_000 / u128::from(TIMESTAMP_FREQUENCY))) as u64
            }
            Written::SystemTimestamp => system_timestamp(),
        };
        // SAFETY: the title names writable GPU memory (unified with ours).
        unsafe {
            if bytes == 4 {
                at.cast::<u32>().write_unaligned(value as u32);
            } else {
                at.cast::<u64>().write_unaligned(value);
            }
        }
    }
}

fn system_timestamp() -> u64 {
    #[cfg(windows)]
    {
        let mut count = 0;
        // SAFETY: a valid out pointer.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
        count as u64
    }
    #[cfg(not(windows))]
    0
}

/// Frames presented so far.
static FRAMES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presented() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// Shows the planes' first resources in our window, bottom first, blended
/// where there are several (`Host::present`, `crate::planes`). In Series S
/// mode the title presents two: its scene at 1920x1080 under its interface
/// at 3840x2160, both over the whole screen.
///
/// shortcut: a plane's other resources and its placement are not read.
extern "system" fn present(
    _: This,
    planes: u32,
    plane_parameters: *const Plane,
    _parameters: *const u8,
) -> HRESULT {
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    crate::pause::presented();
    if std::env::var("VICTORY_DUMP_VK_RTS").ok().as_deref() == Some("1") {
        let dump_dir = if frame == 250 {
            Some("/tmp/vk_rts/f250")
        } else if frame == 275 {
            Some("/tmp/vk_rts/f275")
        } else {
            None
        };
        if let Some(dir) = dump_dir
            && let Some(vk) = crate::vk::global()
        {
            let _ = std::fs::create_dir_all(dir);
            vk.dump_render_targets_to_ppm(dir);
        }
    }
    if frame.is_power_of_two() || (crate::vk::active() && frame.is_multiple_of(100)) {
        let (draws, dispatches) = crate::list::take_counts();
        #[cfg(windows)]
        let (drawn, dispatched) = {
            static DRAWN: AtomicU64 = AtomicU64::new(0);
            static DISPATCHED: AtomicU64 = AtomicU64::new(0);
            let since = |last: &AtomicU64, now: u64| now - last.swap(now, Ordering::Relaxed);
            (
                since(&DRAWN, crate::draw::drawn()),
                since(&DISPATCHED, crate::draw::dispatched()),
            )
        };
        #[cfg(not(windows))]
        let (drawn, dispatched) = (0, 0);
        let (refused_draws, refused_dispatches, refused_dispatch_reasons) = crate::vk::refused::take();
        tracing::info!(
            frame,
            draws,
            drawn,
            dispatches,
            dispatched,
            refused_draws,
            refused_dispatches,
            refused_dispatch_reasons,
            "frame presented (since the last line: draws and dispatches, those run on the host, and those the Vulkan backend refused)"
        );
        #[cfg(windows)]
        if frame >= 256 {
            let (hits, misses) = crate::shader_cache::counts();
            tracing::info!(hits, misses, "shaders from the cache and translated so far");
        }
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::descriptor::host::census::log();
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    {
        crate::capture::presented(frame);
        if crate::capture::listed(frame) || crate::capture::has_targets() {
            crate::capture::dump_targets(frame);
        }
    }
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        const COPY_SOURCE: u32 = 0x800;
        // SAFETY: the title passes `planes` plane descriptions.
        let resources = unsafe { plane_resources(planes, plane_parameters) };
        // Each with the host state it leaves for the present and is put back in.
        let shown: Vec<(This, &windows::Win32::Graphics::Direct3D12::ID3D12Resource, u32)> = resources
            .into_iter()
            .filter_map(|r| {
                let texture = crate::resource::host_resource(r)?;
                let state = crate::resource::host_transition(r, COPY_SOURCE).map_or(COPY_SOURCE, |(_, before)| before);
                Some((r, texture, state))
            })
            .collect();
        if let Some(&(top, _, top_state)) = shown.last() {
            if let Some(vk) = crate::vk::global() {
                static LAST_DRAWN: AtomicU64 = AtomicU64::new(0);
                static WORLD_LOGS: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                static LIT_LOGS: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let now_drawn = crate::draw::drawn();
                let frame_drawn = now_drawn.saturating_sub(LAST_DRAWN.swap(now_drawn, Ordering::Relaxed));
                let active_log = frame_drawn > 100
                    && WORLD_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6;
                // Only the compute flush is needed here: the title memory the
                // compute-writes path reads must be complete. The graphics
                // batch is flushed by whatever needs it next (each readback
                // flushes, and so does `present_render_targets`), and an idle
                // flush would only drain the queue twice per presented frame.
                let _ = vk.flush_compute_batch(crate::vk::sparse());
                let compute_writes = take_compute_plane_writes();
                // Diagnostic: one-shot dump of every Vulkan render target once
                // the world is well underway, so we can tell whether any
                // offscreen shader output is lit (presentation/format bug) or
                // every RT is zero (shader/graphics-state bug).

                for &(r, texture, _) in &shown {
                    use windows::core::Interface;
                    record_shown_plane(r as usize, texture.as_raw() as usize);
                    // Skip the 33 MB 4K readback + 8.3M-pixel scan on planes the
                    // GPU did not touch this frame (idle/loading frames), unless a
                    // one-shot PPM dump for this frame range is still pending.
                    let rt_gen = vk.render_target_generation(r as usize);
                    let rkey = r as usize;
                    static LAST_GEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, u64>>> =
                        std::sync::OnceLock::new();
                    let changed = {
                        let map = LAST_GEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
                        let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
                        let prev = g.get(&rkey).copied().unwrap_or(0);
                        g.insert(rkey, rt_gen);
                        rt_gen != prev && rt_gen > 0
                    };
                    // Loading-phase throttle: the title redraws its static loading
                    // screen each tick (gen bumps every frame); skip the 33 MB
                    // readback + host upload for up to 15 consecutive frames and
                    // reuse the cached host swapchain texture.
                    static SKIPPED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, u32>>> =
                        std::sync::OnceLock::new();
                    let skip = {
                        let map = SKIPPED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
                        let mut s = map.lock().unwrap_or_else(|e| e.into_inner());
                        let c = s.get(&rkey).copied().unwrap_or(0);
                        // Never skip the first frame: a prior readback must have
                        // populated the host texture (last_gen > 0) before reuse.
                        let have_prior = {
                            let g = LAST_GEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
                            g.lock().unwrap_or_else(|e| e.into_inner()).get(&rkey).copied().unwrap_or(0) > 0
                        };
                        if frame_drawn <= 15 && have_prior && c < 15 {
                            s.insert(rkey, c + 1);
                            true
                        } else {
                            s.insert(rkey, 0);
                            false
                        }
                    };
                    let rb_start = std::time::Instant::now();
                    let readback = if !skip && vk.has_render_target(r as usize) && changed {
                        vk.readback_render_target(r as usize)
                    } else {
                        None
                    };
                    let readback_ms = rb_start.elapsed().as_secs_f64() * 1000.0;
                    if readback.is_some() && (frame < 8 || frame.is_multiple_of(50)) {
                        tracing::info!(frame, plane = r as usize, readback_ms, "present readback timing");
                    }
                    if let Some((rgba, w, h)) = readback {
                        let lit = rgba.as_chunks::<4>().0.iter().filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0).count();
                        if (36..=42).contains(&frame) {
                            tracing::info!(frame, frame_drawn, plane = r as usize, w, h, lit, "native Vulkan plane frame 36..42");
                        }
                        if frame >= 39 && lit > 0 {
                            static DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                            if !DUMPED.swap(true, Ordering::Relaxed) {
                                let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                                for px in rgba.as_chunks::<4>().0 {
                                    ppm.extend_from_slice(&px[..3]);
                                }
                                let _ = std::fs::write("/tmp/frame39.ppm", &ppm);
                                tracing::info!(frame, w, h, lit, "wrote /tmp/frame39.ppm");
                            }
                        }
                        if lit > 0 && lit < 100_000 {
                            static DIAG_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                            if !DIAG_DUMPED.swap(true, Ordering::Relaxed) {
                                let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                                for px in rgba.as_chunks::<4>().0 {
                                    ppm.extend_from_slice(&px[..3]);
                                }
                                let _ = std::fs::write("/tmp/frame_diag.ppm", &ppm);
                                tracing::info!(frame, w, h, lit, "wrote /tmp/frame_diag.ppm");
                            }
                        }
                        if frame >= 32 && lit > 0 {
                            static INTRO_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                            if !INTRO_DUMPED.swap(true, Ordering::Relaxed) {
                                let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                                for px in rgba.as_chunks::<4>().0 {
                                    ppm.extend_from_slice(&px[..3]);
                                }
                                let _ = std::fs::write("/tmp/frame_intro_ui.ppm", &ppm);
                                tracing::info!(frame, w, h, lit, "wrote /tmp/frame_intro_ui.ppm");
                            }
                        }
                        if frame >= 45 && lit > 20_000 {
                            static MENU_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                            if !MENU_DUMPED.swap(true, Ordering::Relaxed) {
                                let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                                for px in rgba.as_chunks::<4>().0 {
                                    ppm.extend_from_slice(&px[..3]);
                                }
                                let _ = std::fs::write("/tmp/frame_menu.ppm", &ppm);
                                tracing::info!(frame, w, h, lit, "wrote /tmp/frame_menu.ppm");
                            }
                        }
                        // Post-button dump: after "Press Any Button" has gone,
                        // whatever the frames actually output (regardless of lit).
                        if frame >= 75 {
                            static POST_BTN_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                            if !POST_BTN_DUMPED.swap(true, Ordering::Relaxed) {
                                let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                                for px in rgba.as_chunks::<4>().0 {
                                    ppm.extend_from_slice(&px[..3]);
                                }
                                let _ = std::fs::write("/tmp/frame_post_btn.ppm", &ppm);
                                tracing::info!(frame, w, h, lit, "wrote /tmp/frame_post_btn.ppm");
                            }
                        }
                        // Late dump: the frame 192+ menu/world transition.
                        if frame >= 200 {
                            static LATE_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                            if !LATE_DUMPED.swap(true, Ordering::Relaxed) {
                                let mut ppm = Vec::with_capacity((w * h * 3) as usize + 16);
                                ppm.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
                                for px in rgba.as_chunks::<4>().0 {
                                    ppm.extend_from_slice(&px[..3]);
                                }
                                let _ = std::fs::write("/tmp/frame_late.ppm", &ppm);
                                tracing::info!(frame, w, h, lit, "wrote /tmp/frame_late.ppm");
                            }
                        }
                        if active_log || (lit > 0 && LIT_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6) {
                            tracing::info!(frame, frame_drawn, plane = r as usize, w, h, lit, first = ?&rgba[..rgba.len().min(16)], "native Vulkan plane readback");
                        }
                    } else if let Some(&(_, addr, len)) =
                        compute_writes.iter().find(|&&(res, _, _)| res == r as usize)
                    {
                        // Written by a native Vulkan compute pass into title memory:
                        // read it back and upload, mirroring the graphics path.
                        // SAFETY: `texture` is a live D3D12 resource; `GetDesc` only reads its description.
                        let w = unsafe { texture.GetDesc() }.Width as u32;
                        // SAFETY: as above.
                        let h = unsafe { texture.GetDesc() }.Height;
                        if let Some(rgba) = read_title_memory(addr, len)
                            && rgba.len() >= (w as usize) * (h as usize) * 4
                        {
                            let lit = rgba.as_chunks::<4>().0.iter().filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0).count();
                            if active_log || (lit > 0 && LIT_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6) {
                                tracing::info!(frame, frame_drawn, plane = r as usize, w, h, lit, "native Vulkan compute plane readback");
                            }
                        } else if active_log {
                            tracing::info!(frame, plane = r as usize, len, w, h, "native Vulkan compute plane: short title memory");
                        }
                    } else if active_log {
                        tracing::info!(frame, frame_drawn, plane = r as usize, "native Vulkan plane: no render target");
                    }
                }
            }
            // Stage 2: present directly via the native Vulkan swapchain when
            // native graphics is active, bypassing the D3D12 upload/present and
            // the frame_drawn<=15 skip (which caused black frames).
            let native_presented = match crate::vk::global() {
                Some(vk) => {
                    crate::host::ensure_title_hwnd(3840, 2160);
                    let hwnd = crate::host::TITLE_HWND.load(Ordering::Relaxed) as *mut c_void;
                    // Composite every shown plane, bottom first, into the
                    // swapchain image (the Series S title presents two: its
                    // scene/video under its interface), like the host's
                    // `planes` blend pass does on D3D12. Planes without a
                    // native render target are skipped; when none has one,
                    // fall back to the last graphics render target.
                    let mut keys: Vec<usize> = shown
                        .iter()
                        .filter(|&&(r, _, _)| vk.has_render_target(r as usize))
                        .map(|&(r, _, _)| r as usize)
                        .collect();
                    if keys.is_empty() {
                        let g = LAST_GRAPHICS_RT.load(Ordering::Relaxed);
                        if g != 0 && vk.has_render_target(g) {
                            keys.push(g);
                        }
                    }
                    let shown_keys: Vec<usize> = shown.iter().map(|&(r, _, _)| r as usize).collect();
                    let last_g = LAST_GRAPHICS_RT.load(Ordering::Relaxed);
                    // Always on and throttled (the dump line above needs
                    // VICTORY_DUMP_VK_RTS): a composite that shows fewer
                    // planes than the title presented — or nothing at all —
                    // is the black-screen state, so a plain run's log names
                    // which planes were left out.
                    static SKIPPED_PLANES: std::sync::atomic::AtomicUsize =
                        std::sync::atomic::AtomicUsize::new(0);
                    if keys.len() < shown.len()
                        && (SKIPPED_PLANES.fetch_add(1, Ordering::Relaxed) < 20
                            || frame.is_multiple_of(100))
                    {
                        let missing: Vec<usize> = shown
                            .iter()
                            .filter(|&&(r, _, _)| !vk.has_render_target(r as usize))
                            .map(|&(r, _, _)| r as usize)
                            .collect();
                        tracing::warn!(
                            frame,
                            ?missing,
                            composited = keys.len(),
                            shown = shown.len(),
                            last_graphics_rt = last_g,
                            "native Vulkan present: planes without a render target are left out of the composite"
                        );
                    }
                    if std::env::var("VICTORY_DUMP_VK_RTS").ok().as_deref() == Some("1") {
                        let detail: Vec<(usize, u64, bool)> = shown
                            .iter()
                            .map(|&(r, _, _)| {
                                let k = r as usize;
                                (k, vk.render_target_generation(k), vk.has_render_target(k))
                            })
                            .collect();
                        tracing::info!(?keys, ?shown_keys, ?detail, last_graphics_rt = last_g, frame, "present_render_targets composite");
                    }
                    vk.present_render_targets(hwnd, &keys)
                }
                _ => false,
            };
            let planes: Vec<_> = shown.iter().map(|&(_, texture, state)| (texture, state)).collect();
            // When native graphics is active, never fall back to the D3D12
            // swapchain (avoids the dual-swapchain HWND collision); the native
            // present already ran (or the plane was not ready yet).
            let result = if crate::vk::active() {
                // Preserve host.present's GPU-settle side effect (prevents the
                // title's null-write crash) without creating the D3D12 swapchain.
                host.settle();
                crate::host::pump_pending();
                let mhwnd = windows::Win32::Foundation::HWND(crate::host::TITLE_HWND.load(Ordering::Relaxed) as *mut _);
                host.tick_native_meter(mhwnd);
                Some(true)
            } else if native_presented {
                Some(true)
            } else {
                host.present(&planes, frame)
            };
            for &(r, _, state) in &shown {
                crate::resource::host_transition(r, state);
            }
            #[cfg(feature = "diagnostics")]
            blinks(frame, top, top_state, result);
            #[cfg(not(feature = "diagnostics"))]
            let _ = (top, top_state, result);
        }
    }
    #[cfg(not(windows))]
    let _ = (planes, plane_parameters);
    S_OK
}
/// Diagnostics: logs a presented frame that is black after one that was
/// not, with what was presented and how many draws ran since.
#[cfg(all(windows, feature = "diagnostics"))]
fn blinks(frame: u64, resource: This, state: u32, shown: Option<bool>) {
    static LAST: std::sync::Mutex<(bool, u64, u64)> = std::sync::Mutex::new((false, 0, 0));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let drawn = crate::draw::drawn();
    let black = shown.unwrap_or(false);
    let draws = crate::draw::take_frame();
    if black && !last.0 {
        last.2 += 1;
        tracing::warn!(
            frame,
            resource = ?resource,
            state = format_args!("{state:#x}"),
            draws = drawn - last.1,
            copied = shown.is_some(),
            black_frames = last.2,
            levels = ?crate::capture::recent_levels(),
            "a black frame after a frame that was not"
        );
        for d in draws {
            tracing::warn!("black frame {frame}: {d}");
        }
        AFTER.store(frame + 6, Ordering::Relaxed);
    }
    // Six frames on: the levels around it (a fade or a single drop).
    static AFTER: AtomicU64 = AtomicU64::new(0);
    if AFTER.load(Ordering::Relaxed) == frame {
        tracing::warn!(frame, levels = ?crate::capture::recent_levels(), "levels after the black frame");
    }
    *last = (black, drawn, last.2);
}

/// A run of destination pages: how they are mapped (0 pool pages from
/// `start` on, 1 pool page `start` each, 2 unmapped, 3 left as they are)
/// and how many.
#[repr(C)]
pub(crate) struct PageRange {
    kind: u32,
    start: u32,
    count: u32,
}

/// The ranges mapped from a destination address on.
#[repr(C)]
pub(crate) struct PageBatch {
    destination: u64,
    count: u32,
    ranges: *const PageRange,
}

/// Bytes per mapped page.
const PAGE: u64 = 64 << 10;

/// `CopyPageMappingsBatchX(count, batches, pool, pool pages, flags)`: maps
/// pages of a pool (memory the title mapped physical pages into) at the
/// batches' addresses. The title streams textures into pool pages
/// and maps them into its tiled heap this way (title+0xf2c470, ranges of
/// one constant page or of unmapped pages). Done at once: every earlier
/// submission has run.
extern "system" fn copy_page_mappings(
    _: This,
    count: u32,
    batches: *const PageBatch,
    pool: u64,
    pool_pages: u32,
    _flags: u32,
) -> HRESULT {
    let Some(map) = crate::resource::page_mapper() else {
        return E_INVALIDARG;
    };
    // Queued after the work before it: a submission left running still
    // reads the old mappings.
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        host.settle_by(crate::host::Waiter::Mappings);
    }
    if batches.is_null() && count > 0 {
        return E_INVALIDARG;
    }
    let batches = (count > 0).then(|| {
        // SAFETY: the title passes `count` batches.
        unsafe { std::slice::from_raw_parts(batches, count as usize) }
    });
    let mut ok = true;
    #[cfg(feature = "diagnostics")]
    mapping_probe::call(_flags);
    for b in batches.into_iter().flatten() {
        if b.ranges.is_null() {
            continue;
        }
        // SAFETY: each batch holds `count` ranges.
        let ranges = unsafe { std::slice::from_raw_parts(b.ranges, b.count as usize) };
        #[cfg(feature = "diagnostics")]
        mapping_probe::batch(b.destination, ranges);
        #[cfg(feature = "diagnostics")]
        mapping_probe::sources(b.destination, ranges, pool, pool_pages);
        let mut at = b.destination;
        for r in ranges {
            let len = u64::from(r.count) * PAGE;
            let inside = |pages: u32| r.start.checked_add(pages).is_some_and(|e| e <= pool_pages);
            let source = pool + u64::from(r.start) * PAGE;
            let mapped = || match r.kind {
                0 if inside(r.count) => map(at, source, len),
                1 if inside(1) => (0..u64::from(r.count)).all(|k| map(at + k * PAGE, source, PAGE)),
                2 => map(at, 0, len),
                3 => true,
                _ => false,
            };
            #[cfg(feature = "diagnostics")]
            let mapped = || crate::inplace::history::by_copy(mapped);
            ok &= mapped();
            at += len;
        }
    }
    if !ok {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(pool = format_args!("{pool:#x}"), "a page mapping failed"));
    }
    S_OK
}

/// `VICTORY_PROBE_PAGE_MAPPINGS=1`: what the title's page-mapping copies
/// ask for (flags, range kinds, skip ranges with ranges after them in their
/// batch), tallied and logged every 5 s, the first few batches holding a
/// skip range in full. For problem `memory-misses`: a tiled-heap address
/// still showing a page the title has since used for something else.
#[cfg(feature = "diagnostics")]
mod mapping_probe {
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    use super::{PAGE, PageRange};

    fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| crate::switch::on("VICTORY_PROBE_PAGE_MAPPINGS"))
    }

    #[derive(Default)]
    struct Tally {
        calls: u64,
        flags: u32,
        flagged: u64,
        batches: u64,
        ranges: [u64; 5],
        pages: [u64; 5],
        /// Skip ranges followed by another range in their batch: where a
        /// skip's length moves the destination or not matters.
        skips_before_more: u64,
        lowest: u64,
        highest: u64,
        shown: u32,
    }

    static TALLY: Mutex<Option<(Instant, Tally)>> = Mutex::new(None);

    fn with(f: impl FnOnce(&mut Tally)) {
        let mut t = TALLY.lock().unwrap_or_else(|e| e.into_inner());
        let (since, tally) = t.get_or_insert_with(|| (Instant::now(), Tally { lowest: u64::MAX, ..Tally::default() }));
        f(tally);
        if since.elapsed().as_secs() >= 5 {
            tracing::info!(
                calls = tally.calls,
                flags = format_args!("{:#x}", tally.flags),
                flagged = tally.flagged,
                batches = tally.batches,
                ranges = ?tally.ranges,
                pages = ?tally.pages,
                skips_before_more = tally.skips_before_more,
                destinations = format_args!("{:#x}..{:#x}", tally.lowest, tally.highest),
                "page mappings (probe): ranges and pages by kind (incrementing, constant, null, skip, other)"
            );
            *since = Instant::now();
            let shown = tally.shown;
            *tally = Tally { lowest: u64::MAX, shown, ..Tally::default() };
        }
    }

    pub(super) fn call(flags: u32) {
        if !on() {
            return;
        }
        with(|t| {
            t.calls += 1;
            t.flags |= flags;
            t.flagged += u64::from(flags != 0);
        });
    }

    /// Where the pool pages a batch maps lie against its destinations: the
    /// first few calls' pools and ranges logged, and a tally of constant
    /// ranges by the distance from source page to destination.
    pub(super) fn sources(destination: u64, ranges: &[PageRange], pool: u64, pool_pages: u32) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SHOWN: AtomicU32 = AtomicU32::new(0);
        static BY_DISTANCE: Mutex<Vec<(i64, u64)>> = Mutex::new(Vec::new());
        static SEEN: AtomicU32 = AtomicU32::new(0);
        if !on() {
            return;
        }
        let mut at = destination;
        let mut shown = Vec::new();
        let mut by = BY_DISTANCE.lock().unwrap_or_else(|e| e.into_inner());
        for r in ranges {
            let source = pool + u64::from(r.start) * PAGE;
            if r.kind == 1 {
                let d = at as i64 - source as i64;
                if let Some(e) = by.iter_mut().find(|e| e.0 == d) {
                    e.1 += 1;
                } else if by.len() < 64 {
                    by.push((d, 1));
                }
            }
            if shown.len() < 6 {
                shown.push(format!("kind {} {}x at {at:#x} from {source:#x}", r.kind, r.count));
            }
            if r.kind != 3 {
                at += u64::from(r.count) * PAGE;
            }
        }
        if SHOWN.fetch_add(1, Ordering::Relaxed) < 12 {
            tracing::info!(
                pool = format_args!("{pool:#x}+{:#x}", u64::from(pool_pages) * PAGE),
                "page mappings (probe): a batch: {}",
                shown.join("; ")
            );
        }
        if SEEN.fetch_add(1, Ordering::Relaxed) % 512 == 511 {
            let mut top = by.clone();
            top.sort_by_key(|a| std::cmp::Reverse(a.1));
            let top: Vec<String> = top.iter().take(8).map(|(d, n)| format!("{d:+#x}: {n}")).collect();
            tracing::info!("page mappings (probe): constant ranges by destination minus source: {}", top.join(", "));
        }
    }

    pub(super) fn batch(destination: u64, ranges: &[PageRange]) {
        if !on() {
            return;
        }
        let skip_inside = ranges.iter().rev().skip(1).any(|r| r.kind == 3);
        with(|t| {
            t.batches += 1;
            let mut end = destination;
            for r in ranges {
                let k = (r.kind as usize).min(4);
                t.ranges[k] += 1;
                t.pages[k] += u64::from(r.count);
                end += u64::from(r.count) * PAGE;
            }
            t.skips_before_more += ranges.iter().rev().skip(1).filter(|r| r.kind == 3).count() as u64;
            t.lowest = t.lowest.min(destination);
            t.highest = t.highest.max(end);
            if skip_inside && t.shown < 8 {
                t.shown += 1;
                let list: Vec<(u32, u32, u32)> = ranges.iter().take(16).map(|r| (r.kind, r.start, r.count)).collect();
                tracing::info!(
                    destination = format_args!("{destination:#x}"),
                    ranges = ranges.len(),
                    "page mappings (probe): a batch with a skip range before others (kind, start, count): {list:?}"
                );
            }
        });
    }
}

extern "system" fn desc(this: This, out: *mut QueueDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(queue(this).desc) };
    }
}

/// The queue methods by their slot in older titles' queues (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, queue 26 (12 as on PC,
/// then console ones).
const METHODS: [(usize, *const ()); 15] = [
    (0, query as *const ()),
    (2, release as *const ()),
    (7, object::parent_device as *const ()), // 0x38
    (10, execute as *const ()),              // 0x50
    (11, marker as *const ()),               // 0x58 set marker
    (12, marker as *const ()),               // 0x60 begin event
    (13, marker as *const ()),               // 0x68 end event
    (14, signal as *const ()),               // 0x70
    (15, wait as *const ()),                 // 0x78
    (16, timestamp_frequency as *const ()),  // 0x80
    (26, desc as *const ()),                 // 0xd0
    (29, copy_page_mappings as *const ()),   // 0xe8 page mapping batch
    (30, present as *const ()),              // 0xf0
    (33, execute_x as *const ()),            // 0x108
    (32, signal2_x as *const ()),            // 0x100
];

/// Newer titles' queues have two more methods before Signal, which moved
/// from 0x70 to 0x80: every slot from 0x70 on is two later (taken here as
/// starting exactly at 0x70, the methods before it kept in place).
/// Inferred from the title's calls: Signal 0x80 `(fence,
/// value)`, timestamp frequency 0x90 (title+0x24841a6), suspend and resume
/// 0xb8/0xc0, PresentX 0x100, the frame-token submission 0x118 `(count,
/// lists, token, flags)` (title+0x24821dd).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 14 { slot + 2 } else { slot }
}

const fn queue_table(newer: bool) -> [*const (); 36] {
    let mut f = object::d3d12_object(object::missing_table::<QUEUE, 36>());
    let mut i = 0;
    while i < METHODS.len() {
        let (slot, method) = METHODS[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    f
}

static FUNCTIONS: Table<36> = Table(queue_table(false));
static NEWER_FUNCTIONS: Table<36> = Table(queue_table(true));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    /// Series S mode: a scene plane under an interface plane, their
    /// descriptions [`PLANE_BYTES`] apart. Both are shown, bottom first; a
    /// plane naming no resource, or one named below, is left out.
    #[test]
    fn every_plane_is_shown_bottom_first() {
        let (scene, interface) = (0x1000 as This, 0x2000 as This);
        let lists = [[scene], [interface], [scene]];
        let words = PLANE_BYTES / 8;
        let mut memory = vec![0u64; 4 * words];
        let mut describe = |i: usize, count: u32, resources: *const This| {
            // SAFETY: within `memory`, aligned for a `Plane`.
            unsafe {
                memory.as_mut_ptr().add(i * words).cast::<Plane>().write(Plane { token: 7, count, resources });
            }
        };
        describe(0, 1, lists[0].as_ptr());
        describe(1, 0, std::ptr::null());
        describe(2, 1, lists[1].as_ptr());
        describe(3, 1, lists[2].as_ptr());
        let planes = memory.as_ptr().cast::<Plane>();
        // SAFETY: four descriptions as the title lays them out.
        assert_eq!(unsafe { plane_resources(4, planes) }, vec![scene, interface]);
        // SAFETY: as above, the first one alone.
        assert_eq!(unsafe { plane_resources(1, planes) }, vec![scene]);
        // SAFETY: no description is read.
        assert!(unsafe { plane_resources(0, std::ptr::null()) }.is_empty());
    }

    /// Where a queue's signal is: newer layouts have it two slots later.
    /// Another test may switch layouts while this one runs, so the queue's
    /// own table decides.
    fn signal_slot(q: This) -> usize {
        // SAFETY: one of our queues; its first field is the table.
        let table = unsafe { *q.cast::<*const *const ()>() };
        if table == NEWER_FUNCTIONS.0.as_ptr() {
            0x80
        } else {
            0x70
        }
    }

    #[test]
    fn queue_signals_complete_at_once() {
        let null = std::ptr::null();
        let desc = QueueDesc {
            kind: 0,
            priority: 0,
            flags: 0,
            nodes: 0,
        };
        let mut q = null;
        assert_eq!(create(null, &desc, &QUEUE_IIDS[0], &mut q), S_OK);
        // SAFETY: the title reads the type at +0x10.
        assert_eq!(unsafe { q.cast::<u8>().add(0x10).cast::<u32>().read() }, 0);
        let mut fence = null;
        let fence_iid = &crate::fence::FENCE_IIDS[0];
        assert_eq!(
            crate::fence::create(null, 0, 0, fence_iid, &mut fence),
            S_OK
        );
        let signal = slot::<extern "system" fn(This, This, u64) -> HRESULT>(q, signal_slot(q));
        assert_eq!(signal(q, fence, 7), S_OK);
        assert_eq!(
            slot::<extern "system" fn(This) -> u64>(fence, 0x40)(fence),
            7
        );
        assert_eq!(slot::<extern "system" fn(This) -> u32>(q, 0x10)(q), 0);
    }

    /// The title's compute queue: `{COMPUTE, 0, pipe 1, queue 0}`.
    #[test]
    fn console_queues_are_created_as_on_pc() {
        let null = std::ptr::null();
        let desc = QueueDescX {
            kind: 2,
            flags: 0,
            engine_or_pipe: 1,
            queue: 0,
        };
        let mut q = null;
        assert_eq!(create_x(null, &desc, &QUEUE_IIDS[0], &mut q), S_OK);
        assert_eq!(queue(q).desc.kind, 2);
        let none = std::ptr::null();
        assert_eq!(create_x(null, none, &QUEUE_IIDS[0], &mut q), E_INVALIDARG);
    }

    #[test]
    fn newer_queues_have_their_methods_two_slots_later() {
        let (old, new) = (queue_table(false), queue_table(true));
        assert_eq!(old[10], new[10]); // submission stays at 0x50
        assert_eq!(old[14], new[16]); // signal 0x70 → 0x80
        assert_eq!(old[30], new[32]); // present 0xf0 → 0x100
        assert_eq!(new[35], execute_x as *const ()); // 0x118
    }

    #[test]
    fn timestamps_and_values_are_written() {
        let mut at = [0u64; 2];
        Written::Value(0x1_0000_0002).write(at.as_mut_ptr().cast(), 4);
        assert_eq!(at[0], 2);
        Written::GpuTimestamp.write(at[1..].as_mut_ptr().cast(), 8);
        let first = at[1];
        std::thread::sleep(std::time::Duration::from_millis(2));
        Written::GpuTimestamp.write(at[1..].as_mut_ptr().cast(), 8);
        assert!(at[1] > first);
    }
}
