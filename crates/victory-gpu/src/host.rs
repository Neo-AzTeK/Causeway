//! The host GPU: one D3D12 device and direct queue, and a
//! window to present on.
//!
//! shortcut: one submission at a time, completed before the next is
//! prepared. With `VICTORY_ASYNC=0` each is waited for, so the title's CPU
//! and the GPU never overlap; by default a title thread goes on once its
//! submission is queued, and a completer thread completes it
//! (`Host::execute_title`). Either way the order holds: copy-back first,
//! then the bottom-of-pipe writes, then
//! the title's queue fence signals. Other code relies on one submission at
//! a time (the mesh scratch, `vramcopy`, the upload and conversion lists):
//! look for it before overlapping submissions themselves.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    pc_state(state) & !BUFFER_ONLY
}

/// Render target views live only until their command is recorded, so a
/// ring of host descriptors is enough.
const RTV_RING: u32 = 1024;

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    /// What the device can do, asked once (`Caps::probe`); planners read it.
    pub(crate) caps: crate::caps::Caps,
    pub(crate) queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`, behind the submission lock.
    submitted: Mutex<u64>,
    event: HANDLE,
    rtvs: ID3D12DescriptorHeap,
    rtv_size: u32,
    /// A ring of depth views, used as `rtvs`.
    dsvs: ID3D12DescriptorHeap,
    dsv_size: u32,
    next_dsv: AtomicU32,
    /// A ring of CPU-only views, for the CPU handles of unordered access
    /// clears, used as `rtvs`.
    cpu_views: ID3D12DescriptorHeap,
    cpu_view_size: u32,
    next_cpu_view: AtomicU32,
    /// With `VICTORY_D3D12_DEBUG` set (diagnostics builds): the debug
    /// layer's messages.
    messages: Option<ID3D12InfoQueue>,
    next_rtv: AtomicU32,
    presenter: Mutex<Presentation>,
    /// FPS/draws meter for the native Vulkan present path (no IDXGISwapChain3).
    native_meter: Mutex<Meter>,
    /// Set once a submission left running (`VICTORY_ASYNC`) has run.
    left_event: HANDLE,
    /// Whether one is left running, and the title fence signals that wait
    /// for its completion.
    flight: Mutex<Flight>,
    /// Notified when it is completed.
    landed: std::sync::Condvar,
    /// The thread completing submissions left running, made with the first.
    completer: OnceLock<std::sync::mpsc::Sender<Left>>,
    /// The title's lists held back to run with the next (`VICTORY_MERGE`),
    /// by address, in order.
    merged: Mutex<Vec<usize>>,
}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Whether a submission is left running, and the title fence signals held
/// back until it is complete (fence object, value), each holding a
/// reference to its fence.
#[derive(Default)]
struct Flight {
    busy: bool,
    signals: Vec<(usize, u64)>,
    /// When the GPU finished the one left running, once it has (its
    /// completion runs after); kept in diagnostics.
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    gpu_done: Option<std::time::Instant>,
}

/// Diagnostics: the waits for the submission left running
/// ([`Host::wait_landed`]) per frame, by [`Waiter`]: count, microseconds,
/// of them microseconds after its GPU was done (its completion:
/// copy-back).
#[cfg(feature = "diagnostics")]
static LANDED_WAITS: Mutex<[[u64; 3]; WAITERS]> = Mutex::new([[0; 3]; WAITERS]);

#[cfg(feature = "diagnostics")]
const WAITERS: usize = 6;

/// Who waits for the submission left running.
#[derive(Clone, Copy)]
pub(crate) enum Waiter {
    /// The next submission, before it prepares.
    Submission,
    /// `Host::settle` for a title list reset, a title list released, a
    /// present, the title's tile mappings changed.
    Reset,
    Release,
    Present,
    Mappings,
    /// Any other `settle` or wait.
    Other,
}

/// Diagnostics: the line of [`LANDED_WAITS`] over `frames`, then they
/// start again.
#[cfg(feature = "diagnostics")]
fn log_landed_waits(frames: f64) {
    if frames <= 0.0 {
        return;
    }
    let w = std::mem::take(&mut *LANDED_WAITS.lock().unwrap_or_else(|e| e.into_inner()));
    let part = |w: [u64; 3]| {
        format!(
            "{:.1} waits, {:.1} ms (of it {:.1} after its GPU was done)",
            w[0] as f64 / frames,
            w[1] as f64 / 1e3 / frames,
            w[2] as f64 / 1e3 / frames
        )
    };
    tracing::info!(
        "waits for the submission left running per frame: before preparing a submission {}; list resets {}; list releases {}; presents {}; tile mappings {}; other {}",
        part(w[0]),
        part(w[1]),
        part(w[2]),
        part(w[3]),
        part(w[4]),
        part(w[5])
    );
}

/// A submitted submission, what its completion needs and keeps alive
/// until then.
struct Left {
    /// Its lists, by address: our own (uploads, conversions) boxed, the
    /// title's inside their list objects (reset and release wait).
    runs: Vec<*const HostList>,
    lists: Vec<Option<ID3D12CommandList>>,
    /// Ours run around them: the marks read back, the probe's copies.
    held: Vec<Option<ID3D12CommandList>>,
    marks: Vec<MarkBits>,
    uploads: Option<crate::bindless::Uploads>,
    converting: crate::texture::ConversionLists,
    removed_in: Option<usize>,
    started: Instant,
    prepared: Instant,
    /// Remapped pages lent to the lists, given back once they ran.
    lending: crate::inplace::Lending,
    /// The ranges the lists' shaders write in place, each once.
    written_in_place: Vec<(u64, u64)>,
    /// Diagnostics: the empty-bounds probe's ranges and what they held before.
    #[cfg(feature = "diagnostics")]
    probe: EmptyBoundsProbe,
}

#[cfg(feature = "diagnostics")]
struct EmptyBoundsProbe {
    bounds_before: Vec<Vec<usize>>,
    only_read: Vec<(u64, u64)>,
    read_before: Vec<Vec<usize>>,
}
// SAFETY: D3D12 objects are free-threaded; the lists are touched by one
// submission at a time, the completer's while it is left running.
unsafe impl Send for Left {}

thread_local! {
    /// On the completer thread: `settle` does not wait for itself.
    static COMPLETING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// While this thread submits held-back lists: our own lists submitted
    /// meanwhile (dumps) do not flush them again.
    static MERGING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Title lists held back at most before they run (`VICTORY_MERGE`).
const MERGE_MAX: usize = 16;

/// `VICTORY_MERGE=1`: the title's lists nothing waits on are held back
/// and run with the next as one submission (`Host::execute_title`). Off by
/// default: they run later than the console's GPU would take them, an A/B
/// by dumps first.
fn merges() -> bool {
    #[cfg(test)]
    if tests::MERGE.get() {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MERGE").is_ok_and(|v| v == "1"))
}

/// The title's submissions are left running and completed on the
/// completer thread (`Host::execute_title`); `VICTORY_ASYNC=0` waits for
/// each instead. On by default: the gates and world runs judge this way
/// (`docs/TODO/frame-100ms.md`).
fn leaves() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Tests wait for each unless the variable is set: they read what a
    // submission wrote right after it.
    *ON.get_or_init(|| std::env::var("VICTORY_ASYNC").map_or(!cfg!(test), |v| v.trim() != "0"))
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// [`SUBMISSION_US`] since the start, never taken, and the copy-back's
/// microseconds ([`COPY_BACK`]'s first).
static SUBMISSION_TOTAL_US: [std::sync::atomic::AtomicU64; 3] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Of the preparing: title memory copies (microseconds, bytes) and texture
/// refreshes (microseconds, bytes hashed), since the last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Set once a device removal was logged and survived: later submissions
/// skip the GPU (see `survive_removal`).
static REMOVAL_SURVIVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `VICTORY_SURVIVE_REMOVAL=1`: a device removal after a submission is
/// logged and the run goes on without the GPU, instead of ending it.
pub(crate) fn survive_removal() -> bool {
    std::env::var_os("VICTORY_SURVIVE_REMOVAL").is_some_and(|v| v == "1")
}

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// Ends the run on a host GPU failure: what failed, the removal reason and
/// the debug layer's first error, if any (`VICTORY_D3D12_DEBUG=1` in a
/// diagnostics build names the command).
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    let mut text = what.to_string();
    if let Some(host) = host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            text.push_str(&format!("; device removed: {e}"));
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => {
                text.push_str("; a diagnostics build with VICTORY_D3D12_DEBUG=1 names the command")
            }
            None => {}
        }
    }
    tracing::error!("{text}");
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

/// The host GPU, created on first use; `None` without one (then nothing
/// executes).
pub(crate) fn host() -> Option<&'static Host> {
    static HOST: OnceLock<Option<Host>> = OnceLock::new();
    HOST.get_or_init(|| match create() {
        Ok(host) => Some(host),
        Err(e) => {
            tracing::warn!(error = %e, "no host D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

fn create() -> windows::core::Result<Host> {
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer only in builds with diagnostics.
        let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "no D3D12 debug layer"),
            }
            // GPU-based validation (`VICTORY_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if crate::switch::on("VICTORY_D3D12_GBV")
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
                tracing::info!("GPU-based validation on");
            }
        }
        // Diagnostics: device-removed data (the command that faulted, the
        // faulting address), read when the device is removed.
        if dred_on() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
            }
        }
        let mut device: Option<ID3D12Device> = None;
        // Diagnostics: the software adapter, on which a shader's wild access
        // is an access violation in this process (a crash report with the
        // address and instruction) instead of a GPU fault and driver reset.
        if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_WARP") {
            let adapter = warp_adapter()?;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)?;
            tracing::info!("host device on the software adapter (WARP)");
        } else {
            device = Some(create_hardware_device()?);
            // Whether a GPU hang ends the run or freezes the PC (#1054).
            crate::tdr::log();
        }
        let device = device.ok_or_else(windows::core::Error::empty)?;
        // Before anything is made with it (`VICTORY_RECORD`, docs/replay.md).
        #[cfg(feature = "diagnostics")]
        crate::replay::record::from_env(&device);
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let left_event = CreateEventW(None, false, false, None)?;
        let rtvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let dsvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let dsv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
        let cpu_views: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let cpu_view_size =
            device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        let caps = crate::caps::Caps::probe(&device, &[]);
        let vmm = crate::vmm::init(&caps);
        tracing::info!(
            plan = ?vmm.plan(),
            backend = ?crate::caps::backend_plan(&caps),
            vulkan_native = ?caps.vulkan_native,
            "title VMM initialized"
        );
        crate::vram::init(adapter.clone(), &caps);
        crate::vk::init(&caps);
        if let Some(sparse) = crate::vk::sparse() {
            vmm.attach_backend(sparse);
        }
        // Always attach the D3D12 reserved-VA backend too: native VK graphics
        // takes over the graphics path, but D3D12 (vkd3d-proton) fallback
        // draws/copies still access reserved VAs (0x8121d3xxxxxx) that must be
        // backed, or the GPUVM faults and the device is lost.
        if let Some(rb) = crate::reserved_va::init(&device, &queue, &caps) {
            vmm.attach_backend(rb);
        }
        // An adapter that did not describe itself has no name.
        if !caps.adapter.name.is_empty() {
            tracing::info!(
                adapter = %caps.adapter.name,
                vendor = format_args!("{:#06x}", caps.adapter.vendor_id),
                device = format_args!("{:#06x}", caps.adapter.device_id),
                vram_mb = caps.memory.dedicated >> 20,
                "host D3D12 adapter"
            );
        }
        log_caps(&caps);
        tracing::info!("{}", switches_line(std::env::vars()));
        tracing::info!("host D3D12 device ready");
        // The console fuses its multiply-adds (`v_fma_f32`, `v_fmac_f32`,
        // `v_fma_mix*`); the lowering's DXIL `FMad` is fused only where the
        // host chooses (the RX 6700 XT does, WARP does not).
        match (victory_shader::emit::host::Host {
            device: device.clone(),
        })
        .fuses_fmad()
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                "the host GPU does not fuse multiply-adds: results of the console's fused v_fma and v_fmac can differ in kind here"
            ),
            Err(e) => tracing::debug!(error = %e, "multiply-add fusing not checked"),
        }
        Ok(Host {
            device,
            caps,
            queue,
            fence,
            submitted: Mutex::new(0),
            event,
            rtvs,
            rtv_size,
            dsvs,
            dsv_size,
            next_dsv: AtomicU32::new(0),
            cpu_views,
            cpu_view_size,
            next_cpu_view: AtomicU32::new(0),
            messages,
            next_rtv: AtomicU32::new(0),
            presenter: Mutex::new(Presentation::default()),
            native_meter: Mutex::new(Meter::new()),
            left_event,
            flight: Mutex::new(Flight::default()),
            landed: std::sync::Condvar::new(),
            completer: OnceLock::new(),
            merged: Mutex::new(Vec::new()),
        })
    }
}

/// DXGI may return hardware for `EnumWarpAdapter` (notably under Proton).
/// Reject it before creating a device in diagnostics' software-only mode.
fn warp_adapter() -> windows::core::Result<IDXGIAdapter> {
    // SAFETY: plain DXGI adapter queries.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter()?;
        let desc = adapter.cast::<IDXGIAdapter1>()?.GetDesc1()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            tracing::warn!(
                vendor = format_args!("{:#x}", desc.VendorId),
                flags = format_args!("{:#x}", desc.Flags),
                "DXGI did not identify the WARP adapter as software; refusing device"
            );
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        Ok(adapter)
    }
}

/// The device's figures for the run digest, and the paths they decide.
fn log_caps(caps: &crate::caps::Caps) {
    use crate::caps::{atomics64_heap, heap_indexing, mesh_shaders, min_lod_clamp};
    tracing::info!("host D3D12 caps: {}", caps.digest());
    if let Err(refusal) = heap_indexing(caps) {
        tracing::error!("{refusal}: no translated shader can run");
    }
    let mesh = mesh_shaders(caps);
    tracing::info!(mesh, emulated = !mesh, "host mesh shader support");
    tracing::info!(
        clamp = min_lod_clamp(caps),
        "host least-level clamp support"
    );
    tracing::info!(
        atomics = atomics64_heap(caps),
        "host 64-bit atomics on typed heap resources"
    );
}

/// The longest value of a switch the log keeps.
const SWITCH_VALUE: usize = 80;

/// The `VICTORY_*` variables this process sees, in one log line for the run
/// digest: `NAME="value"`, sorted, values cut. It shows a switch that never
/// reached the process.
fn switches_line(vars: impl Iterator<Item = (String, String)>) -> String {
    let mut seen: Vec<(String, String)> = vars
        .filter(|(n, _)| n.to_ascii_uppercase().starts_with("VICTORY_"))
        .map(|(n, v)| {
            (
                n.to_ascii_uppercase(),
                v.chars().take(SWITCH_VALUE).collect(),
            )
        })
        .collect();
    seen.sort();
    let list: Vec<String> = seen.iter().map(|(n, v)| format!("{n}={v:?}")).collect();
    format!("process switches ({}): {}", seen.len(), list.join(" "))
}

fn adapter_name(desc: &DXGI_ADAPTER_DESC1) -> String {
    let len = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    String::from_utf16_lossy(&desc.Description[..len])
}

fn is_software_adapter(desc: &DXGI_ADAPTER_DESC1) -> bool {
    desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
        || (desc.VendorId == 0x1414 && desc.DeviceId == 0x8c)
}

/// Resolves `VICTORY_D3D12_ADAPTER` against DXGI adapter names: a 0-based
/// index or a case-insensitive substring of the adapter description.
fn match_adapter(spec: &str, names: &[String]) -> Option<usize> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if let Ok(index) = spec.parse::<usize>() {
        return (index < names.len()).then_some(index);
    }
    let needle = spec.to_ascii_lowercase();
    names
        .iter()
        .position(|name| name.to_ascii_lowercase().contains(&needle))
}

/// Picks the host hardware D3D12 device: `VICTORY_D3D12_ADAPTER` (0-based DXGI
/// index or case-insensitive name substring) when set, else the first hardware
/// adapter returned by `DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE`, falling back to
/// DXGI's default adapter (`None`).
fn create_hardware_device() -> windows::core::Result<ID3D12Device> {
    let spec = std::env::var("VICTORY_D3D12_ADAPTER")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    // SAFETY: plain DXGI adapter enumeration and D3D12CreateDevice calls.
    unsafe {
        if let Some(spec) = spec {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let mut adapters = Vec::new();
            let mut names = Vec::new();
            for i in 0.. {
                let Ok(adapter) = factory.EnumAdapters1(i) else {
                    break;
                };
                let name = adapter
                    .GetDesc1()
                    .map(|d| adapter_name(&d))
                    .unwrap_or_default();
                adapters.push(adapter);
                names.push(name);
            }
            let Some(chosen) = match_adapter(&spec, &names) else {
                tracing::warn!(
                    spec,
                    available = ?names,
                    "VICTORY_D3D12_ADAPTER matched no DXGI adapter"
                );
                return Err(windows::core::Error::from_hresult(DXGI_ERROR_NOT_FOUND));
            };
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapters[chosen], D3D_FEATURE_LEVEL_12_0, &mut device)?;
            return device.ok_or_else(windows::core::Error::empty);
        }
        if let Ok(factory6) = CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) {
            for i in 0.. {
                let Ok(adapter) = factory6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                    i,
                    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                ) else {
                    break;
                };
                if adapter
                    .GetDesc1()
                    .is_ok_and(|desc| is_software_adapter(&desc))
                {
                    continue;
                }
                let mut device: Option<ID3D12Device> = None;
                if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_ok()
                    && let Some(device) = device
                {
                    return Ok(device);
                }
            }
        }
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?;
        device.ok_or_else(windows::core::Error::empty)
    }
}

/// The groups a submission runs, and the run each belongs to. Each run's
/// lists start at `firsts[run]` and end at the next run's start (the last
/// ends at `lists_len`); a run whose lists all stayed unsubmitted
/// (`VICTORY_SKIP_EMPTY_SUBMITS`) leaves an empty range, which drops out
/// of both.
fn submission_groups(firsts: &[usize], lists_len: usize) -> (Vec<(usize, usize)>, Vec<usize>) {
    firsts
        .iter()
        .copied()
        .zip(firsts.iter().skip(1).copied().chain([lists_len]))
        .enumerate()
        .filter(|&(_, (a, b))| a < b)
        .map(|(run, (a, b))| ((a, b), run))
        .unzip()
}

#[cfg(test)]
mod tests {
    /// Set when a submission starts preparing with no hold in force.
    pub(super) static PREPARED_UNHELD: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// A submission's preparation, wait and copy-back are held time
    /// (`pause`): with title memory paged in through swap they last tens
    /// of seconds, and the title's watchdog, counting its own sleeps,
    /// otherwise ends the title as hung.
    #[test]
    fn a_submission_is_held_time_for_the_title() {
        let _tables = crate::memory::tests::tables();
        use std::sync::atomic::Ordering;
        let Some(host) = super::host() else {
            eprintln!("skipped: no host GPU");
            return;
        };
        let list = host.new_list().unwrap();
        list.close();
        host.execute(&[&list]);
        assert!(!PREPARED_UNHELD.load(Ordering::Relaxed), "a submission prepared with no hold");
    }

    /// A run whose lists all stayed unsubmitted leaves no group; the groups
    /// that remain keep their own runs (`VICTORY_SKIP_EMPTY_SUBMITS`).
    #[test]
    fn skipped_runs_drop_out_of_the_submission_groups() {
        // Three runs, the middle one recorded nothing; two lists each for
        // the others.
        let firsts = [0, 2, 2, 4];
        let (groups, runs) = super::submission_groups(&firsts, 4);
        assert_eq!(groups, [(0, 2), (2, 4)]);
        assert_eq!(runs, [0, 2]);
        // Every run skipped: nothing of the D3D12 queue to run at all.
        let (groups, runs) = super::submission_groups(&[0, 0], 0);
        assert!(groups.is_empty());
        assert!(runs.is_empty());
    }

    /// A list noting more commands than one chunk has slots: each command
    /// is timed from its own stamp to the next, and where a slot is
    /// missing the end stamp is not put on an earlier slot, which would
    /// charge the rest of the list to the command there.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_long_list_times_each_command_and_charges_none_with_the_rest() {
        use super::{STAMPS, command_ticks, end_stamp};
        let (one, commands) = (STAMPS as usize, STAMPS as usize + 904);
        let stamps: Vec<u64> = (0..=commands as u64)
            .map(|i| 1000 + i * 10 + i % 7)
            .collect();
        // Every chunk made: the end stamp follows the last command's start.
        assert_eq!(end_stamp(commands, 2 * one), Some(commands));
        let ticks = command_ticks(&stamps, commands);
        assert_eq!(ticks.len(), commands);
        assert!(ticks.iter().all(|&(i, t)| t == stamps[i + 1] - stamps[i]));
        // Only one chunk made: stamp `one - 1` is a command's start, not
        // the end; that command and the later ones are not timed.
        assert_eq!(end_stamp(commands, one), None);
        let ticks = command_ticks(&stamps[..one], commands);
        assert_eq!(ticks.len(), one - 1);
        assert_eq!(
            ticks.last(),
            Some(&(one - 2, stamps[one - 1] - stamps[one - 2]))
        );
        // Lists that fit one chunk end as before.
        assert_eq!(end_stamp(10, one), Some(10));
        assert_eq!(end_stamp(one - 1, one), Some(one - 1));
        assert_eq!(command_ticks(&stamps[..11], 10).len(), 10);
    }

    /// GPU time is summed by command kind and programs, not by the rest of
    /// a note (sizes, views), which differs between calls of one program.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn gpu_time_is_summed_by_kind_and_programs() {
        use super::program_key;
        let a = program_key(
            "dispatch 76x1x1 [compute 8080af82aaac33df] | 8080af82aaac33df: u4=0xa67100 [heap 340872]",
        );
        let b = program_key("dispatch 15x1x1 [compute 8080af82aaac33df] | u4=0x1");
        assert_eq!(a, "dispatch [compute 8080af82aaac33df]");
        assert_eq!(a, b);
        assert_eq!(program_key("copy resource 0x1 to 0x2"), "copy");
        assert_eq!(program_key("barrier (the title's)"), "barrier");
        assert_eq!(program_key(""), "");
    }

    /// Stamps past one chunk land in the next one and every one is read
    /// back, in order.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_list_stamps_past_one_chunk_and_reads_each_stamp_back() {
        let _tables = crate::memory::tests::tables();
        use super::{STAMPS, Stamps, host};
        let Some(host) = host() else {
            println!("skipped: no host GPU");
            return;
        };
        let list = host.new_list().unwrap();
        let n = STAMPS as usize + 904;
        let mut stamps = Stamps::default();
        for k in 0..n {
            stamps.stamp(&host.device, &list.list, k);
        }
        assert_eq!(stamps.chunks.len(), 2);
        // `n - 1` commands and their end stamp.
        assert_eq!(stamps.written(n - 1), n);
        stamps.resolve(&list.list, stamps.written(n - 1));
        list.close();
        host.execute(&[&list]);
        let read = stamps.read(n).unwrap();
        assert_eq!(read.len(), n);
        assert!(read[0] > 0, "the first stamp was resolved");
        let back = read.windows(2).position(|w| w[0] > w[1]);
        assert_eq!(
            back,
            None,
            "stamps go back at that index (chunk boundary at {})",
            STAMPS - 1
        );
    }

    #[test]
    fn the_switch_echo_lists_only_ours_sorted_upper_case_and_cut() {
        let vars = [
            ("PATH", "x"),
            ("victory_b", "2"),
            ("VICTORY_A", "a \"q\""),
            ("VICTORY_LONG", &"z".repeat(200)),
        ];
        let line = super::switches_line(vars.iter().map(|(n, v)| (n.to_string(), v.to_string())));
        let long = format!("VICTORY_LONG=\"{}\"", "z".repeat(super::SWITCH_VALUE));
        assert_eq!(
            line,
            format!("process switches (3): VICTORY_A=\"a \\\"q\\\"\" VICTORY_B=\"2\" {long}")
        );
        assert_eq!(
            super::switches_line(std::iter::empty()),
            "process switches (0): "
        );
    }

    #[test]
    fn swap_chain_failures_retry_once_per_second_and_success_clears_the_wait() {
        use super::{Duration, Instant, SwapChainRetry};

        let start = Instant::now();
        let mut retry = SwapChainRetry::default();
        let mut attempts = 0;
        // Two seconds at 60 Hz, with a failure on every eligible attempt.
        for frame in 0..120 {
            retry.attempt(start + Duration::from_millis(frame * 1000 / 60), || {
                attempts += 1;
                Err::<(), _>("desktop unavailable")
            });
        }
        assert_eq!(attempts, 2);
        let recovered = start + Duration::from_secs(2);
        assert_eq!(retry.attempt(recovered, || Ok::<_, ()>(42)), Some(Ok(42)));
        assert_eq!(retry.attempt(recovered, || Ok::<_, ()>(43)), Some(Ok(43)));
    }

    use super::*;

    #[test]
    fn adapter_selector_matches_index_or_substring() {
        let names = vec![
            "Intel(R) UHD Graphics".to_owned(),
            "NVIDIA GeForce RTX 3050 6GB Laptop GPU".to_owned(),
            "Microsoft Basic Render Driver".to_owned(),
        ];
        assert_eq!(super::match_adapter("0", &names), Some(0));
        assert_eq!(super::match_adapter(" 1 ", &names), Some(1));
        assert_eq!(super::match_adapter("3", &names), None);
        assert_eq!(super::match_adapter("nvidia", &names), Some(1));
        assert_eq!(super::match_adapter("RTX 3050", &names), Some(1));
        assert_eq!(super::match_adapter("uhd", &names), Some(0));
        assert_eq!(super::match_adapter("radeon", &names), None);
        assert_eq!(super::match_adapter("   ", &names), None);
    }

    /// Written-pages bitmaps are in video memory (from system memory each
    /// mark crosses PCIe); a submission's marks are read back and the GPU
    /// zeroes the bitmap, so the next submission reads none.
    #[test]
    fn marks_are_in_video_memory_read_back_and_zeroed() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = host() else {
            return; // no host GPU here
        };
        let bits = host.mark_bits(256).unwrap();
        let mut heap = D3D12_HEAP_PROPERTIES::default();
        // SAFETY: a plain query of a live buffer.
        unsafe { bits.gpu.GetHeapProperties(Some(&mut heap), None) }.unwrap();
        assert_eq!(heap.Type, D3D12_HEAP_TYPE_DEFAULT, "in video memory");
        // The list marks dwords 2 and 3 (by a copy, as a shader would).
        let (src, at) = host.shared_buffer(256).unwrap();
        // SAFETY: our mapped buffer.
        unsafe { at.cast::<u32>().copy_from([0x5u32, 0x80].as_ptr(), 2) };
        let list = host.new_list().unwrap();
        // SAFETY: an open list, live buffers.
        unsafe { list.gpu_op(); list.list.CopyBufferRegion(&bits.gpu, 8, &src, 0, 8) };
        list.keep(&src);
        list.read_marks(&bits);
        list.close();
        host.execute(&[&list]);
        // SAFETY: dwords of the mapped readback buffer, the GPU done with it.
        let read = |w: usize| unsafe { (bits.data as *const u32).add(w).read_volatile() };
        assert_eq!((read(2), read(3)), (0x5, 0x80), "marks read back");
        list.reset();
        list.read_marks(&bits);
        list.close();
        host.execute(&[&list]);
        assert_eq!((0..64).map(read).max(), Some(0), "the bitmap was zeroed");
    }

    thread_local! {
        /// `VICTORY_MERGE` on for the title's lists submitted on this thread.
        pub(super) static MERGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Merging: a title list nothing waits on is held back until a flush
    /// or one the title waits on, then they run together, in order.
    #[test]
    fn title_lists_nothing_waits_on_run_with_the_next() {
        let _tables = crate::memory::tests::tables();
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        let Some(host) = host() else {
            println!("skipped: no host GPU");
            return;
        };
        MERGE.set(true);
        let (src, from) = host.shared_buffer(256).unwrap();
        let (dst, to) = host.shared_buffer(256).unwrap();
        // SAFETY: our mapped buffers, the GPU idle on them.
        unsafe {
            from.cast::<u32>().write_volatile(7);
            to.cast::<u32>().write_volatile(0);
        }
        // SAFETY: as above.
        let read = || unsafe { to.cast::<u32>().read_volatile() };
        let copy = host.new_list().unwrap();
        // SAFETY: an open list, live buffers.
        unsafe { copy.gpu_op(); copy.list.CopyBufferRegion(&dst, 0, &src, 0, 4) };
        copy.keep(&src);
        copy.keep(&dst);
        copy.close();
        host.execute_title(&[&copy]);
        assert_eq!(read(), 0, "held back");
        host.flush();
        host.settle();
        assert_eq!(read(), 7, "ran once flushed");
        // Held again, then run before a list the title waits on.
        // SAFETY: as above.
        unsafe { from.cast::<u32>().write_volatile(9) };
        host.execute_title(&[&copy]);
        assert_eq!(read(), 7, "held back again");
        let seen = Arc::new(AtomicBool::new(false));
        let waited = host.new_list().unwrap();
        let shown = seen.clone();
        let at = to as usize;
        waited.defer_after(move || {
            // SAFETY: our mapped buffer, read once the lists have run.
            let value = unsafe { (at as *const u32).read_volatile() };
            shown.store(value == 9, Ordering::SeqCst);
        });
        waited.close();
        host.execute_title(&[&waited]);
        host.settle();
        assert!(
            seen.load(Ordering::SeqCst),
            "the held list ran first, in the same submission"
        );
        MERGE.set(false);
    }

    #[test]
    fn a_submission_left_running_completes_before_the_signals_held_for_it() {
        let _tables = crate::memory::tests::tables();
        use crate::object::{This, slot};
        use std::sync::Arc;
        use std::sync::atomic::AtomicU64;
        let Some(host) = host() else {
            println!("skipped: no host GPU");
            return;
        };
        let mut fence: This = std::ptr::null();
        assert_eq!(
            crate::fence::create(
                std::ptr::null(),
                0,
                0,
                &crate::fence::FENCE_IIDS[0],
                &mut fence
            ),
            crate::object::S_OK
        );
        let value = slot::<extern "system" fn(This) -> u64>(fence, 0x40);
        for round in 1..=3u64 {
            // What the fence showed when the list's completion ran.
            let seen = Arc::new(AtomicU64::new(u64::MAX));
            let list = host.new_list().unwrap();
            let (at, shown) = (fence as usize, seen.clone());
            list.defer_after(move || shown.store(value(at as This), Ordering::SeqCst));
            list.close();
            host.submit(&[&list], true);
            // As a queue signal: held back while it runs, or given now if it
            // is already complete.
            if !host.defer_signal(fence, round) {
                crate::fence::signal(fence, round);
            }
            host.settle();
            assert_eq!(
                seen.load(Ordering::SeqCst),
                round - 1,
                "completed before the signal"
            );
            assert_eq!(value(fence), round, "signalled once complete");
            // A waited submission after one left running.
            list.reset();
            list.close();
            host.execute(&[&list]);
        }
        assert_eq!(
            slot::<extern "system" fn(This) -> u32>(fence, 0x10)(fence),
            0,
            "the holds are let go"
        );
    }

    /// `VICTORY_ASYNC`: what a submission left running wrote into a host
    /// copy is in title memory by the time the title sees its queue fence
    /// reach the value, read by a thread spinning on the fence (the title
    /// never sees the signal before the copy-back).
    #[test]
    fn title_memory_holds_a_left_submissions_writes_when_its_fence_shows() {
        use crate::object::{This, slot};
        use std::sync::atomic::AtomicU32;
        use std::sync::Arc;
        let Some(host) = host() else {
            println!("skipped: no host GPU");
            return;
        };
        let page = crate::watch::PAGE;
        let p = crate::watch::tests::pool(1);
        // SAFETY: our pool.
        unsafe { (p as *mut u32).write_volatile(0) };
        crate::shadow::register(p, p as u64, page as u64);
        let Some(copy) = crate::shadow::find(p as u64, page as u64) else {
            crate::shadow::unregister(p, p as u64);
            println!("skipped: no host copy");
            return;
        };
        if copy.is_in_place() {
            drop(copy);
            crate::shadow::unregister(p, p as u64);
            println!("skipped: read in place (shader writes there are dropped)");
            return;
        }
        // SAFETY: a live buffer.
        let offset = copy.gpu(p as u64) - unsafe { copy.buffer.GetGPUVirtualAddress() };
        let mut fence: This = std::ptr::null();
        assert_eq!(
            crate::fence::create(std::ptr::null(), 0, 0, &crate::fence::FENCE_IIDS[0], &mut fence),
            crate::object::S_OK
        );
        let value = slot::<extern "system" fn(This) -> u64>(fence, 0x40);
        let (src, from) = host.shared_buffer(256).unwrap();
        for round in 1..=3u64 {
            let written = 0xC0DE_0000 + round as u32;
            // SAFETY: our mapped buffer, the GPU idle on it.
            unsafe { from.cast::<u32>().write_volatile(written) };
            copy.update(p, page);
            let list = host.new_list().unwrap();
            list.defer_gpu_write(&copy, p, 4, false);
            // SAFETY: an open list, live buffers.
            unsafe { list.gpu_op(); list.list.CopyBufferRegion(&copy.buffer, offset, &src, 0, 4) };
            list.keep(&src);
            list.close();
            // The title: spins until the fence shows the value, then reads.
            let seen = Arc::new(AtomicU32::new(0));
            let (at, shown) = (fence as usize, seen.clone());
            let title = std::thread::spawn(move || {
                while value(at as This) < round {
                    std::hint::spin_loop();
                }
                // SAFETY: our pool.
                shown.store(unsafe { (p as *const u32).read_volatile() }, Ordering::SeqCst);
            });
            host.submit(&[&list], true);
            if !host.defer_signal(fence, round) {
                crate::fence::signal(fence, round);
            }
            host.settle();
            title.join().unwrap();
            assert_eq!(seen.load(Ordering::SeqCst), written, "round {round}: written back before the signal");
        }
        drop(copy);
        crate::shadow::unregister(p, p as u64);
    }

    #[test]
    fn list_scratch_grows_to_fit_and_reuses_fenced_chunks() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = host() else { return };
        let list = host.new_list().unwrap();
        let first = list.scratch(1).unwrap();
        let second = list.scratch(1).unwrap();
        assert_eq!(second.0 - first.0, 256);
        assert_eq!(second.1 as usize - first.1 as usize, 256);
        assert_eq!(
            list.scratch.lock().unwrap().chunks[0].capacity,
            FIRST_SCRATCH_CHUNK
        );
        let large = list.scratch(96 << 10).unwrap();
        assert_eq!(list.scratch.lock().unwrap().chunks[1].capacity, 128 << 10);
        assert!(list.scratch(u64::MAX).is_none());
        assert!(list.scratch(SCRATCH_CHUNK + 1).is_some());
        list.close();
        host.execute(&[&list]);
        list.reset();
        assert_eq!(list.scratch(96 << 10).unwrap(), large);
        assert_eq!(list.scratch.lock().unwrap().chunks.len(), 2);
        list.close();
        host.execute(&[&list]);
        list.reset();
        assert_eq!(list.scratch(512).unwrap(), first);
        list.close();
    }

    #[test]
    fn warp_adapter_accepts_only_software() {
        // This probes DXGI without creating a D3D12 device or running a title.
        // SAFETY: plain DXGI adapter queries.
        let raw = unsafe {
            let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            else {
                return;
            };
            factory.EnumWarpAdapter::<IDXGIAdapter>()
        };
        let Ok(raw) = raw else { return };
        // SAFETY: EnumWarpAdapter returns a DXGI adapter, which implements
        // IDXGIAdapter1; `raw` owns that interface.
        let desc = unsafe { raw.cast::<IDXGIAdapter1>().unwrap().GetDesc1().unwrap() };
        eprintln!(
            "EnumWarpAdapter: vendor={:#x}, flags={:#x}",
            desc.VendorId, desc.Flags
        );
        assert_eq!(
            warp_adapter().is_ok(),
            desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
        );
    }

    /// A node of the device-removed data is a list by pointer or by name.
    /// The name is what still matches when the runtime records another
    /// object than the one we hold (the debug layer wraps ours), and a
    /// different list or an unnamed node never matches.
    #[test]
    fn a_breadcrumb_node_is_found_by_pointer_or_by_name() {
        let ours = [0x1000, 0x1008];
        let name = list_name(7);
        let is = |pointer, text| node_is_list(pointer, text, &ours, &name);
        assert_eq!(name, "victory host list 7");
        assert!(is(Some(0x1000), None));
        assert!(is(Some(0x1008), Some("other")));
        assert!(is(Some(0x9999), Some("victory host list 7")));
        assert!(is(None, Some("victory host list 7")));
        assert!(!is(Some(0x9999), Some("victory host list 70")));
        assert!(!is(Some(0x9999), None));
        assert!(!is(None, None));
        // The debug layer appends its own note to the name we gave.
        assert!(is(None, Some("victory host list 7 (debug layer indirect)")));
        assert!(is(None, Some("victory host list 7 (x)")));
        assert!(!is(
            None,
            Some("victory host list 70 (debug layer indirect)")
        ));
        assert!(!is(None, Some("victory host list 7 debug layer")));
        assert!(!is(None, Some("victory host list 7(")));
        assert!(is(None, Some("victory host list 7")));
        assert_eq!(list_name(70), "victory host list 70");
    }

    /// The pointers of one list: the interface pointers it answers with
    /// are all there, and another list's are not.
    #[test]
    fn a_list_knows_every_pointer_it_answers_with() {
        // SAFETY: plain device and list creation on the software adapter.
        unsafe {
            let Ok(adapter) = warp_adapter() else { return };
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_err() {
                return;
            }
            let device = device.unwrap();
            // An open list holds its allocator: one each.
            let make = || -> ID3D12GraphicsCommandList {
                let allocator: ID3D12CommandAllocator = device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .unwrap();
                device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .unwrap()
            };
            let (a, b) = (make(), make());
            let pointers = identities(&a);
            assert!(pointers.contains(&(a.as_raw() as usize)));
            let unknown = a.cast::<windows::core::IUnknown>().unwrap();
            assert!(pointers.contains(&(unknown.as_raw() as usize)));
            let command_list = a.cast::<ID3D12CommandList>().unwrap();
            assert!(pointers.contains(&(command_list.as_raw() as usize)));
            let other = identities(&b);
            assert!(pointers.iter().all(|p| !other.contains(p)));
            // As a node: the same object by any of its pointers; a node
            // naming the other list by pointer and our name still matches.
            let name = list_name(3);
            let is = |pointer, text| node_is_list(pointer, text, &pointers, &name);
            assert!(is(Some(command_list.as_raw() as usize), None));
            assert!(!is(Some(b.as_raw() as usize), None));
            assert!(is(Some(b.as_raw() as usize), Some(&name)));
        }
    }

    /// A node as the runtime gives it, built by hand: `HostList::is_node`
    /// reads the pointer and the copied name, and the name alone finds a
    /// list the runtime records under another object.
    #[test]
    fn is_node_reads_the_name_the_runtime_copied() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = host() else { return };
        let Ok(list) = host.new_list() else { return };
        let mut wide: Vec<u16> = list_name(list.id).encode_utf16().collect();
        wide.push(0);
        let mut node = D3D12_AUTO_BREADCRUMB_NODE::default();
        assert!(!list.is_node(&node), "an empty node is no list");
        node.pCommandListDebugNameW = windows::core::PCWSTR(wide.as_ptr());
        assert!(list.is_node(&node), "found by its name alone");
        let mut other: Vec<u16> = list_name(list.id + 1).encode_utf16().collect();
        other.push(0);
        node.pCommandListDebugNameW = windows::core::PCWSTR(other.as_ptr());
        assert!(!list.is_node(&node), "another list's name is no match");
        // With the debug layer: our name and the layer's note, in either
        // name field; and a list whose number only starts with ours is not it.
        let note = std::ffi::CString::new(format!("{} (debug layer indirect)", list_name(list.id)))
            .unwrap();
        node.pCommandListDebugNameW = windows::core::PCWSTR::null();
        node.pCommandListDebugNameA = note.as_ptr().cast();
        assert!(
            list.is_node(&node),
            "found by its ANSI name with the layer's note"
        );
        let longer =
            std::ffi::CString::new(format!("{}0 (debug layer indirect)", list_name(list.id)))
                .unwrap();
        node.pCommandListDebugNameA = longer.as_ptr().cast();
        assert!(
            !list.is_node(&node),
            "a number that only starts with ours is no match"
        );
    }
}

/// A host command list and its allocator, always used together.
pub(crate) struct HostList {
    allocator: ID3D12CommandAllocator,
    pub(crate) list: ID3D12GraphicsCommandList,
    /// Counted while it lives (diagnostics, the memory census).
    #[cfg(feature = "diagnostics")]
    _live: crate::ledger::Live,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// Host texture states the list assumes, by host copy: at its start and
    /// at its end. Lists are recorded on many threads and run in submission
    /// order, so the transitions from a texture's real state are made at
    /// submission, in `prelude`. Holding the copies keeps every texture the
    /// list names alive until it is reset, even if the title releases the
    /// resource first.
    states: Mutex<States>,
    /// Depth textures with a writable twin the list uses (`crate::twin`),
    /// by host copy: the side its first use needs and the side it leaves
    /// newer.
    twins: Mutex<std::collections::HashMap<usize, crate::twin::Use>>,
    /// A copy of ours replaced the list's compute root signature and
    /// pipeline: draws and dispatches set theirs again.
    rebind: std::sync::atomic::AtomicBool,
    /// Whether the list recorded work the D3D12 queue must run: a list
    /// whose every op ran on native Vulkan stays clear, so its submission
    /// can be skipped (`VICTORY_SKIP_EMPTY_SUBMITS`).
    gpu_ops: std::sync::atomic::AtomicBool,
    /// The list that runs those transitions just before this one.
    prelude: (ID3D12CommandAllocator, ID3D12GraphicsCommandList),
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: Mutex<std::collections::BTreeSet<String>>,
    /// Which list this is, for the name that tells it apart in device-removed
    /// data (see [`HostList::is_node`]).
    id: u64,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted.
    budget: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// The texts of the markers `note_op` set, in order (for device-removed
    /// data without marker texts), with the host GPU range a copy reads.
    #[cfg(feature = "diagnostics")]
    notes: Mutex<Vec<Note>>,
    /// In a frame `crate::capture` lists: the textures the list renders to
    /// or writes, and the pipeline that first wrote each (diagnostics).
    #[cfg(feature = "diagnostics")]
    targets: Mutex<Vec<(usize, String)>>,
    /// With `VICTORY_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: Mutex<Stamps>,
    /// With `VICTORY_PROBE_STATS`: pipeline statistics of the commands it
    /// names.
    #[cfg(feature = "diagnostics")]
    stats: Mutex<StatsProbe>,
}

/// Timestamps per chunk of a list's [`Stamps`] (diagnostics).
#[cfg(feature = "diagnostics")]
const STAMPS: u32 = 4096;

/// A list's GPU timestamps (diagnostics, `VICTORY_GPU_TIMING`): stamp `k`
/// is slot `k % STAMPS` of chunk `k / STAMPS`. Chunks are made as the list
/// notes more commands and kept for its next recordings, so a list of any
/// length times every command. Stamps are written in order from 0; once a
/// chunk cannot be made, no later stamp is written, and a command whose end
/// stamp is missing is not timed rather than charged with the rest of the
/// list ([`command_ticks`]).
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct Stamps {
    /// Each chunk's query heap and its read-back buffer.
    chunks: Vec<(ID3D12QueryHeap, ID3D12Resource)>,
    /// A chunk could not be made: no more are tried.
    failed: bool,
}

#[cfg(feature = "diagnostics")]
impl Stamps {
    /// How many stamps have slots.
    fn capacity(&self) -> usize {
        self.chunks.len() * STAMPS as usize
    }

    /// How many stamps a list of `commands` noted commands wrote: each
    /// command's start stamp and the end stamp, as far as slots were made.
    fn written(&self, commands: usize) -> usize {
        (commands + 1).min(self.capacity())
    }

    /// Makes chunks until stamp `k` has a slot; whether it has one.
    fn reach(&mut self, device: &ID3D12Device, k: usize) -> bool {
        while k >= self.capacity() && !self.failed {
            match stamp_chunk(device) {
                Some(chunk) => self.chunks.push(chunk),
                None => self.failed = true,
            }
        }
        k < self.capacity()
    }

    /// Records stamp `k` into `list` (stamps `0..k` written before it).
    fn stamp(&mut self, device: &ID3D12Device, list: &ID3D12GraphicsCommandList, k: usize) {
        if self.reach(device, k) {
            let (heap, _) = &self.chunks[k / STAMPS as usize];
            // SAFETY: an open list and our query heap; the slot is in it.
            unsafe {
                list.EndQuery(
                    heap,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    (k % STAMPS as usize) as u32,
                )
            };
        }
    }

    /// Stamps `0..written` of chunk `c`, as a range of its slots.
    fn in_chunk(c: usize, written: usize) -> usize {
        written
            .saturating_sub(c * STAMPS as usize)
            .min(STAMPS as usize)
    }

    /// Records the copy of the first `written` stamps into the read-back
    /// buffers, at the end of `list`.
    fn resolve(&self, list: &ID3D12GraphicsCommandList, written: usize) {
        for (c, (heap, back)) in self.chunks.iter().enumerate() {
            let n = Self::in_chunk(c, written);
            if n > 0 {
                // SAFETY: an open list, our heap and read-back buffer;
                // slots `0..n` of this chunk were written.
                unsafe {
                    list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, n as u32, back, 0)
                };
            }
        }
    }

    /// The first `written` stamps, after the list that resolved them ran.
    fn read(&self, written: usize) -> Option<Vec<u64>> {
        let mut stamps = Vec::with_capacity(written);
        for (c, (_, back)) in self.chunks.iter().enumerate() {
            let n = Self::in_chunk(c, written);
            if n == 0 {
                break;
            }
            let mut data = std::ptr::null_mut();
            let range = D3D12_RANGE {
                Begin: 0,
                End: n * 8,
            };
            // SAFETY: a read-back buffer the finished list resolved `n`
            // stamps into.
            unsafe {
                back.Map(0, Some(&range), Some(&mut data)).ok()?;
                stamps.extend_from_slice(std::slice::from_raw_parts(data.cast::<u64>(), n));
                back.Unmap(0, None);
            }
        }
        Some(stamps)
    }
}

/// One chunk of [`Stamps`]: a timestamp query heap of `STAMPS` slots and a
/// read-back buffer for them.
#[cfg(feature = "diagnostics")]
fn stamp_chunk(device: &ID3D12Device) -> Option<(ID3D12QueryHeap, ID3D12Resource)> {
    query_chunk(device, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, STAMPS, 8)
}

/// A query heap of `count` queries of `kind` and a read-back buffer of
/// `size` bytes for each (diagnostics).
#[cfg(feature = "diagnostics")]
fn query_chunk(device: &ID3D12Device, kind: D3D12_QUERY_HEAP_TYPE, count: u32, size: u64) -> Option<(ID3D12QueryHeap, ID3D12Resource)> {
    let mut heap: Option<ID3D12QueryHeap> = None;
    let mut back: Option<ID3D12Resource> = None;
    let readback = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: u64::from(count) * size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    // SAFETY: plain object creation.
    unsafe {
        device
            .CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: kind,
                    Count: count,
                    NodeMask: 0,
                },
                &mut heap,
            )
            .ok()?;
        device
            .CreateCommittedResource(
                &readback,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut back,
            )
            .ok()?;
    }
    Some((heap?, back?))
}

/// Diagnostics: a stamp list before each group of a submission's lists and
/// after the last, so the wall time from the end of preparing to the wake
/// after the wait splits into recording our lists, the wait for the card to
/// start, each group's run on the card and the wake (`copystat`'s "on the
/// GPU per frame" line). Only for waited submissions that time no single
/// list: the lists are reset each time, which needs the last submission
/// done.
#[cfg(feature = "diagnostics")]
struct Bracket {
    /// Stamp list `k` writes slot `k`; made as submissions need more.
    lists: Mutex<Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>>,
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
}

// SAFETY: used only in `submit`, one waited submission at a time.
#[cfg(feature = "diagnostics")]
unsafe impl Send for Bracket {}
// SAFETY: as above.
#[cfg(feature = "diagnostics")]
unsafe impl Sync for Bracket {}

#[cfg(feature = "diagnostics")]
impl Bracket {
    fn get(device: &ID3D12Device) -> Option<&'static Bracket> {
        static MADE: OnceLock<Option<Bracket>> = OnceLock::new();
        MADE.get_or_init(|| {
            let (heap, back) = stamp_chunk(device)?;
            Some(Bracket {
                lists: Mutex::new(Vec::new()),
                heap,
                back,
            })
        })
        .as_ref()
    }

    /// `n` stamp lists, recorded afresh; list `last`, the last sent,
    /// resolves the first `sent` of them (the ones sent: a query resolved
    /// before it is ever written is an error).
    fn record(&self, device: &ID3D12Device, n: usize, last: usize, sent: usize) -> Option<Vec<ID3D12CommandList>> {
        if n >= UPLOAD_PARTS as usize {
            return None;
        }
        let mut lists = self.lists.lock().unwrap_or_else(|e| e.into_inner());
        while lists.len() < n {
            // SAFETY: plain object creation.
            let made = unsafe {
                let allocator: ID3D12CommandAllocator =
                    device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
                let list: ID3D12GraphicsCommandList = device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .ok()?;
                list.Close().ok()?;
                name(&list, || "gpu bracket".into());
                (allocator, list)
            };
            lists.push(made);
        }
        let mut out = Vec::with_capacity(n);
        for (k, (allocator, list)) in lists[..n].iter().enumerate() {
            // SAFETY: the last submission is done (waited), so no stamp list
            // runs; our heap and read-back buffer, slot `k` in it.
            unsafe {
                allocator.Reset().ok()?;
                list.Reset(allocator, None).ok()?;
                list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, k as u32);
                if k == last {
                    list.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, sent.min(n) as u32, &self.back, 0);
                    let at = u64::from(UPLOAD_PARTS) * 8;
                    let parts = STAMPS - UPLOAD_PARTS;
                    list.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, UPLOAD_PARTS, parts, &self.back, at);
                }
                list.Close().ok()?;
            }
            out.push(list.cast().ok()?);
        }
        Some(out)
    }

    /// The `n` stamps, the upload list's first and its `parts` part ends
    /// as QPC counts, after the last stamp list ran.
    fn read(&self, queue: &ID3D12CommandQueue, n: usize, parts: usize) -> Option<(Vec<i64>, i64, Vec<i64>)> {
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE {
            Begin: 0,
            End: STAMPS as usize * 8,
        };
        let (mut gpu, mut cpu) = (0u64, 0u64);
        let mut qpc_frequency = 0i64;
        // SAFETY: the last stamp list resolved `n` stamps here and ran;
        // plain queries.
        let (stamps, frequency) = unsafe {
            self.back.Map(0, Some(&range), Some(&mut data)).ok()?;
            let all = std::slice::from_raw_parts(data.cast::<u64>(), STAMPS as usize);
            let first = UPLOAD_PARTS as usize;
            let s = (all[..n].to_vec(), all[UPLOAD_SLOT as usize], all[first..first + parts].to_vec());
            self.back.Unmap(0, None);
            queue.GetClockCalibration(&mut gpu, &mut cpu).ok()?;
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut qpc_frequency);
            (s, queue.GetTimestampFrequency().ok()? as f64)
        };
        let at = |t: u64| cpu as i64 - ((gpu as f64 - t as f64) / frequency * qpc_frequency as f64) as i64;
        Some((
            stamps.0.into_iter().map(at).collect(),
            at(stamps.1),
            stamps.2.into_iter().map(at).collect(),
        ))
    }
}

/// The bracket's slot the upload list's first command stamps.
#[cfg(feature = "diagnostics")]
const UPLOAD_SLOT: u32 = STAMPS - 1;

/// The bracket's slots for stamps inside the upload list
/// ([`stamp_upload`]), up to [`UPLOAD_SLOT`].
#[cfg(feature = "diagnostics")]
const UPLOAD_PARTS: u32 = 3072;

/// What the upload list ran up to a stamp ([`stamp_upload`]).
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
pub(crate) enum UploadPart {
    /// Neither below (looks, earlier barriers).
    Other,
    /// A texture's update: its copies, or the barriers around the compute
    /// queue's detiling.
    Work,
    /// Its move to the shader-readable state.
    Readable,
}

/// The kinds of the parts stamped in the upload list since its start.
#[cfg(feature = "diagnostics")]
static UPLOAD_PARTS_SEEN: Mutex<Vec<UploadPart>> = Mutex::new(Vec::new());

/// Diagnostics: stamps the upload list where a part of kind `part` ends.
#[cfg(feature = "diagnostics")]
pub(crate) fn stamp_upload(list: &ID3D12GraphicsCommandList, part: UploadPart) {
    let mut seen = UPLOAD_PARTS_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if UPLOAD_PARTS as usize + seen.len() >= UPLOAD_SLOT as usize {
        return;
    }
    if let Some(b) = host().and_then(|h| Bracket::get(&h.device)) {
        let slot = UPLOAD_PARTS + seen.len() as u32;
        // SAFETY: an open list; our heap, the slot in it.
        unsafe { list.EndQuery(&b.heap, D3D12_QUERY_TYPE_TIMESTAMP, slot) };
        seen.push(part);
    }
}

/// Diagnostics: stamps the start of the upload list (`bindless::uploads`),
/// so the bracket tells the card waiting before it from its commands.
#[cfg(feature = "diagnostics")]
pub(crate) fn stamp_upload_start(list: &ID3D12GraphicsCommandList) {
    UPLOAD_PARTS_SEEN.lock().unwrap_or_else(|e| e.into_inner()).clear();
    if let Some(b) = host().and_then(|h| Bracket::get(&h.device)) {
        // SAFETY: an open list; our heap, the slot in it.
        unsafe { list.EndQuery(&b.heap, D3D12_QUERY_TYPE_TIMESTAMP, UPLOAD_SLOT) };
    }
}

/// `VICTORY_ONE_EXECUTE=1` (diagnostics): a submission's title runs in one
/// `ExecuteCommandLists`.
#[cfg(feature = "diagnostics")]
fn one_execute() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_ONE_EXECUTE").is_ok_and(|v| v == "1"))
}

/// QPC now, and microseconds between two QPC counts (diagnostics).
#[cfg(feature = "diagnostics")]
fn qpc() -> i64 {
    let mut count = 0i64;
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
    count
}

#[cfg(feature = "diagnostics")]
fn qpc_us(from: i64, to: i64) -> u64 {
    let mut frequency = 0i64;
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency) };
    ((to - from).max(0) as f64 * 1e6 / frequency.max(1) as f64) as u64
}

/// Processor time so far, user and kernel, in 100 ns units: of this
/// process (every thread, the title's and ours), and of every process
/// (diagnostics). Their changes over a submission's time on the card say
/// how busy the CPU was, and so its memory traffic could be, while the
/// card read system memory.
#[cfg(feature = "diagnostics")]
fn cpu_busy() -> (u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
    let v = |f: &FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
    let mut t = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [created, exited, kernel, user] = &mut t;
    // SAFETY: four times of our own process into our own variables.
    unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) };
    let process = v(kernel) + v(user);
    let mut s = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 3];
    let [idle, kernel, user] = &mut s;
    // SAFETY: three system times into our own variables.
    unsafe { GetSystemTimes(idle, kernel, user) };
    // The system's kernel time counts its idle time.
    (process, (v(kernel) + v(user)).saturating_sub(v(idle)))
}

/// Where a list of `commands` noted commands puts its end stamp, given
/// slots for `capacity` stamps (stamp `i` is written before command `i`):
/// right after the last command's start stamp, or nowhere when that slot
/// is missing. Never on an earlier slot, which would end a command where
/// it did not end.
#[cfg(feature = "diagnostics")]
fn end_stamp(commands: usize, capacity: usize) -> Option<usize> {
    (commands < capacity).then_some(commands)
}

/// Each timed command's index and GPU ticks, from the stamps written for a
/// list of `commands` noted commands: command `i` runs from stamp `i` to
/// stamp `i + 1` (the next command's start, or the end stamp). A command
/// whose end stamp was not written is not timed.
#[cfg(feature = "diagnostics")]
fn command_ticks(stamps: &[u64], commands: usize) -> Vec<(usize, u64)> {
    (0..commands)
        .take_while(|&i| i + 1 < stamps.len())
        .map(|i| (i, stamps[i + 1].saturating_sub(stamps[i])))
        .collect()
}

/// GPU milliseconds and commands by [`program_key`] since the last log
/// (diagnostics, `VICTORY_GPU_TIMING`).
#[cfg(feature = "diagnostics")]
static BY_PROGRAM: Mutex<Option<std::collections::HashMap<String, (f64, u32)>>> = Mutex::new(None);

/// GPU milliseconds and commands by [`kind_key`] since the last log
/// (diagnostics, `VICTORY_GPU_TIMING`).
#[cfg(feature = "diagnostics")]
static BY_KIND: Mutex<Option<std::collections::HashMap<String, (f64, u32)>>> = Mutex::new(None);

/// What [`BY_KIND`] sums GPU time by: a note's text before its first
/// number or bracket (`emulated mesh work: indirect draw`, `dispatch`),
/// so the phases of one program's work sum apart.
#[cfg(feature = "diagnostics")]
fn kind_key(note: &str) -> String {
    let end = note.find(|c: char| c == '[' || c.is_ascii_digit()).unwrap_or(note.len());
    note[..end].trim_end_matches([' ', ',', ':', '(']).chars().take(48).collect()
}

/// What GPU time is summed by: a command's kind (its note's first word) and
/// its note's first bracketed part (its programs, `[compute 0123…]`).
#[cfg(feature = "diagnostics")]
fn program_key(note: &str) -> String {
    let kind = note.split_whitespace().next().unwrap_or("");
    match (note.find('['), note.find(']')) {
        (Some(a), Some(b)) if a < b => format!("{kind} {}", &note[a..=b]),
        _ => kind.to_owned(),
    }
}

/// Logs the GPU time [`HostList::account`] summed, per frame over `frames`,
/// the largest first, and starts again.
#[cfg(feature = "diagnostics")]
fn log_by_program(frames: f64) {
    let Some(by) = BY_PROGRAM.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    if frames <= 0.0 {
        return;
    }
    let total: f64 = by.values().map(|v| v.0).sum();
    let mut rows: Vec<_> = by.into_iter().collect();
    rows.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
    tracing::info!(
        ms = total / frames,
        keys = rows.len(),
        "GPU time of timed commands per frame"
    );
    for (key, (ms, n)) in rows.iter().take(15) {
        tracing::info!(
            "GPU by program: {:.1} ms/frame, {:.1}/frame: {key}",
            ms / frames,
            f64::from(*n) / frames
        );
    }
    log_stats(frames);
    if let Some(kinds) = BY_KIND.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let mut rows: Vec<_> = kinds.into_iter().collect();
        rows.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
        for (key, (ms, n)) in rows.iter().take(12) {
            tracing::info!("GPU by kind: {:.1} ms/frame, {:.1}/frame: {key}", ms / frames, f64::from(*n) / frames);
        }
    }
}

/// `VICTORY_PROBE_STATS=<text>` (diagnostics, with `VICTORY_GPU_TIMING`):
/// the commands whose note contains `<text>` (a program hash) run inside a
/// pipeline statistics query; their sums are logged beside the GPU time by
/// program (`GPU stats of`).
#[cfg(feature = "diagnostics")]
fn stats_probe() -> Option<&'static str> {
    static PROBE: OnceLock<Option<String>> = OnceLock::new();
    PROBE
        .get_or_init(|| std::env::var("VICTORY_PROBE_STATS").ok().filter(|v| !v.is_empty()))
        .as_deref()
}

/// Queries one list records for [`stats_probe`]; commands past them go
/// unmeasured.
#[cfg(feature = "diagnostics")]
const STATS_SLOTS: u32 = 256;

/// A list's pipeline statistics queries (diagnostics, [`stats_probe`]).
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct StatsProbe {
    chunk: Option<(ID3D12QueryHeap, ID3D12Resource)>,
    /// The query a named command runs in, until the next note.
    open: Option<u32>,
    used: u32,
}

/// Sums of [`StatsProbe`] queries read back: commands, then the eleven
/// counters of `D3D12_QUERY_DATA_PIPELINE_STATISTICS` in order.
#[cfg(feature = "diagnostics")]
static STATS: Mutex<[u64; 12]> = Mutex::new([0; 12]);

#[cfg(feature = "diagnostics")]
impl StatsProbe {
    const SIZE: u64 = std::mem::size_of::<D3D12_QUERY_DATA_PIPELINE_STATISTICS>() as u64;

    fn end(&mut self, list: &ID3D12GraphicsCommandList) {
        if let (Some(k), Some((heap, _))) = (self.open.take(), &self.chunk) {
            // SAFETY: an open list and our heap; query `k` was begun in it.
            unsafe { list.EndQuery(heap, D3D12_QUERY_TYPE_PIPELINE_STATISTICS, k) };
        }
    }

    /// At a note: the last named command's query ends, and one begins for
    /// this command if it is named.
    fn note(&mut self, device: &ID3D12Device, list: &ID3D12GraphicsCommandList, named: bool) {
        self.end(list);
        if !named || self.used >= STATS_SLOTS {
            return;
        }
        if self.chunk.is_none() {
            self.chunk = query_chunk(device, D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS, STATS_SLOTS, Self::SIZE);
        }
        if let Some((heap, _)) = &self.chunk {
            // SAFETY: an open list and our heap; the slot is in it.
            unsafe { list.BeginQuery(heap, D3D12_QUERY_TYPE_PIPELINE_STATISTICS, self.used) };
            self.open = Some(self.used);
            self.used += 1;
        }
    }

    /// At close: the last query ends and all are copied for reading.
    fn resolve(&mut self, list: &ID3D12GraphicsCommandList) {
        self.end(list);
        if let (true, Some((heap, back))) = (self.used > 0, &self.chunk) {
            // SAFETY: an open list, our heap and read-back buffer; queries
            // `0..used` were begun and ended in it.
            unsafe { list.ResolveQueryData(heap, D3D12_QUERY_TYPE_PIPELINE_STATISTICS, 0, self.used, back, 0) };
        }
    }

    /// After the list ran: its queries added to [`STATS`], and the list
    /// starts again from its first query.
    fn account(&mut self) {
        let n = std::mem::take(&mut self.used) as usize;
        let Some((_, back)) = self.chunk.as_ref().filter(|_| n > 0) else { return };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: n * Self::SIZE as usize };
        // SAFETY: a read-back buffer the finished list resolved `n`
        // queries into.
        unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return;
            }
            let read = std::slice::from_raw_parts(data.cast::<u64>(), n * 11);
            let mut sums = STATS.lock().unwrap_or_else(|e| e.into_inner());
            sums[0] += n as u64;
            for q in read.as_chunks::<11>().0 {
                for (s, v) in sums[1..].iter_mut().zip(q) {
                    *s += v;
                }
            }
            back.Unmap(0, None);
        }
    }
}

/// Logs [`STATS`] per frame and per command, and starts again.
#[cfg(feature = "diagnostics")]
fn log_stats(frames: f64) {
    let Some(probe) = stats_probe() else { return };
    let s = std::mem::take(&mut *STATS.lock().unwrap_or_else(|e| e.into_inner()));
    if s[0] == 0 || frames <= 0.0 {
        return;
    }
    let names = ["vertices", "primitives", "vertex runs", "geometry runs", "geometry primitives", "clipper runs", "clipper primitives", "pixel runs", "hull runs", "domain runs", "compute runs"];
    let per = |v: u64| (v as f64 / frames, v as f64 / s[0] as f64);
    let rows: Vec<String> = names
        .iter()
        .zip(&s[1..])
        .filter(|(_, v)| **v > 0)
        .map(|(name, &v)| {
            let (f, c) = per(v);
            format!("{name} {f:.0} ({c:.0} a command)")
        })
        .collect();
    tracing::info!("GPU stats of {probe}: {:.1} commands a frame; per frame: {}", s[0] as f64 / frames, rows.join(", "));
}

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
type Note = (String, Option<(u64, u64)>);

type States =
    std::collections::HashMap<usize, (u32, u32, std::sync::Arc<crate::resource::HostTexture>)>;

/// Notes a list that does not close logs, its last ones.
#[cfg(feature = "diagnostics")]
const LAST_NOTES: usize = 40;

/// `VICTORY_LIST_NOTES=1` (diagnostics builds): lists keep the notes of
/// what was recorded into them, as with device-removed data, without its
/// markers, which change the command stream the driver sees.
#[cfg(feature = "diagnostics")]
fn notes_without_markers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_LIST_NOTES"))
}

/// Whether device-removed data is on (`VICTORY_D3D12_DRED`, diagnostics
/// builds).
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DRED"))
}

/// The last submissions (number, lists, programs bound), kept to name what
/// ran before a device removal: counts and pipeline hashes only.
static JOURNAL: Mutex<
    std::collections::VecDeque<(u64, usize, std::collections::BTreeSet<String>)>,
> = Mutex::new(std::collections::VecDeque::new());
const JOURNAL_LEN: usize = 6;

fn journal_push(number: u64, runs: &[&HostList]) {
    let mut programs = std::collections::BTreeSet::new();
    for l in runs {
        programs.extend(
            l.pipelines
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
    }
    let mut journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    if journal.len() == JOURNAL_LEN {
        journal.pop_front();
    }
    journal.push_back((number, runs.len(), programs));
}

fn journal_text() -> String {
    let journal = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    journal
        .iter()
        .map(|(n, lists, programs)| {
            format!(
                "; submission {n}: {lists} lists, {} programs {programs:?}",
                programs.len()
            )
        })
        .collect()
}

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands (`VICTORY_GPU_TIMING`, diagnostics
/// builds; the commands are noted with `VICTORY_D3D12_DRED` on).
#[cfg(feature = "diagnostics")]
fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING"))
}

/// `VICTORY_GPU_TIMING_SERIAL=1` (with `VICTORY_GPU_TIMING`): a UAV barrier
/// before each stamp, so a command is timed alone ([`HostList::note`]).
/// Characters of a slow command's note logged (`VICTORY_SLOW_NOTE_CHARS`,
/// default 300): the whole of its bindings needs more.
#[cfg(feature = "diagnostics")]
fn slow_note_chars() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VICTORY_SLOW_NOTE_CHARS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(300))
}

#[cfg(feature = "diagnostics")]
fn serial_timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING_SERIAL"))
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    // The frame recorder names pipelines and resources in its reports.
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_on()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_on()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// The id of the next host list (see [`HostList::is_node`]).
static NEXT_LIST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The name a host list gets with device-removed data on.
fn list_name(id: u64) -> String {
    format!("victory host list {id}")
}

/// The pointers one of our list objects answers to: its own and the one each
/// interface a runtime may record it by gives (COM identity is the
/// `IUnknown` one). Only our live object is queried: a node of the
/// device-removed data may name a list that is long released, so its pointer
/// is compared and never dereferenced.
fn identities(list: &impl Interface) -> Vec<usize> {
    let mut found = vec![list.as_raw() as usize];
    let mut add = |pointer: Option<*mut core::ffi::c_void>| {
        if let Some(pointer) = pointer {
            found.push(pointer as usize);
        }
    };
    add(list
        .cast::<windows::core::IUnknown>()
        .ok()
        .map(|i| i.as_raw()));
    add(list.cast::<ID3D12Object>().ok().map(|i| i.as_raw()));
    add(list.cast::<ID3D12DeviceChild>().ok().map(|i| i.as_raw()));
    add(list.cast::<ID3D12CommandList>().ok().map(|i| i.as_raw()));
    found.sort_unstable();
    found.dedup();
    found
}

/// Whether a node of the device-removed data is a list: by pointer, or by the
/// name the runtime copied when the list was submitted. With the debug layer
/// on, the object we hold is its wrapper and the runtime records another
/// one, so no pointer of ours matches, and it appends its own note to our
/// name ("victory host list 158 (debug layer indirect)"). The name matches
/// exactly or followed by " (": never as the start of another number.
fn node_is_list(
    node_pointer: Option<usize>,
    node_name: Option<&str>,
    pointers: &[usize],
    name: &str,
) -> bool {
    node_pointer.is_some_and(|p| pointers.contains(&p))
        || node_name.is_some_and(|n| {
            n == name
                || n.strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with(" ("))
        })
}

/// Upload chunks handed out front to back: the chunks, the one in use and
/// the bytes used in it.
#[derive(Default)]
struct Scratch {
    chunks: Vec<ScratchChunk>,
    current: usize,
    used: u64,
}

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

const SCRATCH_CHUNK: u64 = 4 << 20;
const FIRST_SCRATCH_CHUNK: u64 = 64 << 10;

struct ScratchChunk {
    _buffer: ID3D12Resource,
    mapped: usize,
    gpu: u64,
    capacity: u64,
}

/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory.
    Fill(usize, usize, usize),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that writes host memory only.
    Host(Box<dyn Fn() + Send>),
    /// Shaders write a range (address, bytes) of a buffer's host copy;
    /// whether they mark the pages they write (no snapshot then).
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize, bool),
    /// Brings a texture's staging buffer up to date: once per submission,
    /// whichever lists sample it, until a `Copy` or `Run` intervenes.
    /// With the title texture, for the GPU conversion ([`Batch::convert`]).
    Texture(std::sync::Arc<crate::texture::Staging>, usize),
    /// Brings every buffer range a view heap's views reach up to date
    /// (`crate::bindless`).
    Heap(std::sync::Arc<crate::bindless::Viewed>),
    /// Shaders read title memory through a view heap's page table (the
    /// heap's key, `crate::memory`): the table names every copy, each
    /// brought up to date.
    Memory(usize),
}

/// An in-place copy a list holds and the ranges it uses there.
type InPlaceUse = (
    std::sync::Arc<crate::shadow::Shadow>,
    std::collections::HashSet<(u64, u64)>,
);

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    /// Destination, source, bytes.
    copies: Vec<Step>,
    uploads: Vec<ID3D12Resource>,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    kept: Vec<windows::core::IUnknown>,
    /// Conversion buffers (`crate::detile`), pooled again at the reset.
    pooled: Vec<crate::detile::Pooled>,
    /// Per-list bump arena and reusable scratch buffers for GPU texture detiling.
    detile_arena: crate::detile::Arena,
    /// Buffer ranges refreshed since the last title copy (host copy,
    /// address, bytes): refreshing them again would find the same bytes.
    refreshed: std::collections::HashSet<(usize, usize, usize)>,
    /// Textures whose contents the list brings up to date.
    textures: std::collections::HashSet<usize>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Copies of what the list read back into title memory, done once it has
    /// run, before `writes`.
    read_back: Vec<Box<dyn Fn() + Send>>,
    /// Whether a step zeroes the indirect-work budget.
    budget_zeroed: bool,
    /// Its shaders write memory no step declares, through a view heap's
    /// views (the heap's unordered ranges stand for it) or through the page
    /// table (then nothing is prepared early beside a submission of it,
    /// `crate::overlap`).
    view_writes: bool,
    table_writes: bool,
    /// Work done once the list has run, before the bottom-of-pipe writes
    /// (title memory shaders wrote at addresses they computed goes back).
    after: Vec<Box<dyn Fn() + Send>>,
    /// Asked once the list has run, before anything goes back: whether its
    /// shaders read title memory with no copy (`crate::memory`); then what
    /// they wrote through views does not go back either.
    missed: Vec<Box<dyn Fn() -> bool + Send>>,
    /// Written-pages bitmaps the list's shaders mark: read back and zeroed
    /// after each submission of the list (`Host::read_marks`).
    marks: Vec<MarkBits>,
    /// Copies the GPU uses in place that the list reads, by address, and the
    /// ranges it uses there (address, bytes): held until the list is reset,
    /// with nothing to refresh (`crate::inplace::lend` reads the ranges).
    in_place: std::collections::HashMap<usize, InPlaceUse>,
    /// Of those, the ranges its shaders write (address, bytes): marked
    /// written once it has run ([`crate::watch::gpu_wrote`]).
    in_place_written: std::collections::BTreeSet<(u64, u64)>,
    /// Diagnostics (`VICTORY_PROBE_EMPTY_BOUNDS`): the draw or dispatch
    /// being bound ([`HostList::note_writer`]), and the ones that declared
    /// each range of `in_place_written` (a few each).
    #[cfg(feature = "diagnostics")]
    writer: Option<std::sync::Arc<str>>,
    #[cfg(feature = "diagnostics")]
    in_place_writers: std::collections::BTreeMap<(u64, u64), Vec<std::sync::Arc<str>>>,
    /// Diagnostics: the list's waits for a memory value (address,
    /// comparison, reference, bytes), not honoured: checked at submission
    /// ([`Host::check_memory_waits`]).
    #[cfg(feature = "diagnostics")]
    memory_waits: Vec<(u64, u32, u64, usize)>,
    /// Tests: barriers [`HostList::order_shader_writes`] recorded.
    #[cfg(test)]
    write_orders: u32,
}

impl Host {
    /// A new list, open for recording.
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                None,
            )?;
            let prelude_allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let prelude: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &prelude_allocator,
                None,
            )?;
            prelude.Close()?;
            let id = NEXT_LIST.fetch_add(1, Ordering::Relaxed);
            name(&list, || list_name(id));
            Ok(HostList {
                allocator,
                list,
                deferred: Mutex::default(),
                scratch: Mutex::default(),
                states: Mutex::default(),
                twins: Mutex::default(),
                rebind: false.into(),
                gpu_ops: std::sync::atomic::AtomicBool::new(false),
                prelude: (prelude_allocator, prelude),
                pipelines: Mutex::default(),
                id,
                budget: OnceLock::new(),
                #[cfg(feature = "diagnostics")]
                notes: Mutex::default(),
                #[cfg(feature = "diagnostics")]
                targets: Mutex::default(),
                #[cfg(feature = "diagnostics")]
                stamps: Mutex::default(),
                #[cfg(feature = "diagnostics")]
                stats: Mutex::default(),
                #[cfg(feature = "diagnostics")]
                _live: crate::ledger::Live::new(&crate::ledger::LIVE_LISTS),
            })
        }
    }

    /// After a removal survived (`VICTORY_SURVIVE_REMOVAL=1`): nothing runs
    /// and nothing is read back from the dead device; only the writes that
    /// tell the title a list is done, so it does not wait for ever.
    fn finish_without_gpu(runs: &[&HostList]) {
        for list in runs {
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        release_retired();
    }

    /// Runs closed lists and waits for them.
    pub(crate) fn execute(&self, runs: &[&HostList]) {
        // After the title's lists held back: they were submitted first.
        self.flush();
        self.submit(runs, false);
    }

    /// Runs the title's closed lists; by default (`VICTORY_ASYNC`) it returns once
    /// they are submitted and their completion (copy-back, bottom-of-pipe
    /// writes, then the title's queue fence signals given meanwhile, in that
    /// order) runs on the completer thread when the GPU is done.
    ///
    /// With `VICTORY_MERGE=1`, lists nothing waits on (no bottom-of-pipe
    /// writes, read-backs or work after them) are held back and run with
    /// the next, as one submission: prepared once, one wait. They run at
    /// the latest when the title signals a fence from a queue, presents,
    /// resets or releases a list, remaps pages, or we submit lists of our
    /// own (`flush`), or once `MERGE_MAX` are held.
    pub(crate) fn execute_title(&self, runs: &[&HostList]) {
        if !merges() || MERGING.get() {
            self.submit(runs, leaves());
            return;
        }
        let mut held = self.merged.lock().unwrap_or_else(|e| e.into_inner());
        held.extend(runs.iter().map(|&r| r as *const HostList as usize));
        let awaited = runs.iter().any(|r| {
            let d = r.deferred();
            !d.writes.is_empty() || !d.read_back.is_empty() || !d.after.is_empty()
        });
        if !awaited && held.len() < MERGE_MAX {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::MergedLists, runs.len() as u64);
            return;
        }
        self.submit_held(&mut held);
    }

    /// Runs the title's lists held back (`execute_title`), if any.
    pub(crate) fn flush(&self) {
        if !merges() || MERGING.get() || COMPLETING.get() {
            return;
        }
        let mut held = self.merged.lock().unwrap_or_else(|e| e.into_inner());
        if !held.is_empty() {
            self.submit_held(&mut held);
        }
    }

    /// Submits `held` as one, under its lock, so lists held later run
    /// after; lists our dumps submit meanwhile do not flush again.
    fn submit_held(&self, held: &mut Vec<usize>) {
        // SAFETY: held lists stay put until they run: resetting or
        // releasing one flushes first (`settle`).
        let runs: Vec<&HostList> = held
            .drain(..)
            .map(|r| unsafe { &*(r as *const HostList) })
            .collect();
        MERGING.set(true);
        self.submit(&runs, leaves());
        MERGING.set(false);
    }

    /// Runs closed lists: waits for them, or with `leave` may leave them
    /// running (`execute_title`).
    fn submit(&self, runs: &[&HostList], leave: bool) {
        if REMOVAL_SURVIVED.load(Ordering::Relaxed) {
            self.wait_landed_by(Waiter::Other);
            Self::finish_without_gpu(runs);
            return;
        }
        // One submission at a time from preparation to copy-back, each its
        // own epoch (`crate::overlap::epoch`, by which copies keep its
        // snapshots and declared ranges). One left running completes first,
        // so preparing still finds the GPU idle and every earlier write back
        // in title memory, unless prepared early (`crate::overlap`).
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        // Preparing, the wait and copy-back are time the console's title
        // would not spend: kept out of its long sleeps (`pause`), or a
        // stall of tens of seconds (title memory paged in through swap)
        // looks like a hang to the title's watchdog, which ends it. Counted
        // only once no frame was presented for a while.
        let _held = crate::pause::hold();
        #[cfg(test)]
        if !crate::pause::holding() {
            tests::PREPARED_UNHELD.store(true, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        let waiting = std::time::Instant::now();
        // With `VICTORY_OVERLAP`, one left running is waited for only at the
        // first step over what it writes (`crate::overlap`).
        let ours = host().is_some_and(|h| std::ptr::eq(h, self)) && !COMPLETING.get();
        // Work submitted while completing one joins the epoch being
        // prepared, as it joined its declared ranges before.
        if ours {
            crate::overlap::next_epoch();
        }
        let early = ours && {
            let busy = self.flight.lock().unwrap_or_else(|e| e.into_inner()).busy;
            let lists: Vec<usize> = runs.iter().map(|&r| r as *const HostList as usize).collect();
            crate::overlap::begin(busy, &lists)
        };
        if !early {
            // Descriptors the title copies into its heaps itself (its
            // threads go on recording while the GPU runs), mirrored beside
            // the running submission every few ms until it lands; what
            // reached the heaps since (copy-back included) is synced after.
            if ours {
                // Held as a wait for the GPU, which this is.
                let _held = self.flight.lock().unwrap_or_else(|e| e.into_inner()).busy.then(crate::pause::hold);
                loop {
                    {
                        #[cfg(feature = "diagnostics")]
                        let _syncing = crate::watch::Timed::new(crate::copystat::C::SyncHeapsEarlyUs);
                        crate::descriptor::sync_heaps(false);
                    }
                    if self.landed_within(std::time::Duration::from_millis(4)) {
                        break;
                    }
                }
            }
            self.wait_landed_by(Waiter::Submission);
        }
        #[allow(unused_mut)]
        let mut started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::overlapprobe::begin(started - waiting);
        #[cfg(feature = "diagnostics")]
        let faults = crate::copystat::page_faults();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::Submissions, 1);
        #[cfg(feature = "diagnostics")]
        crate::wsfaults::PREPARING.store(true, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        // SAFETY: plain query.
        crate::wsfaults::SUBMITTER.store(
            unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() } as usize,
            std::sync::atomic::Ordering::Relaxed,
        );
        // Descriptors the title copied into its heaps itself, before the
        // heaps' views are brought up to date below.
        #[cfg(feature = "diagnostics")]
        let syncing = crate::watch::Timed::new(crate::copystat::C::SyncHeapsUs);
        crate::descriptor::sync_heaps(true);
        #[cfg(feature = "diagnostics")]
        drop(syncing);
        // Textures heap-indexing shaders may read, uploaded first by a list
        // of ours where their title memory changed.
        let heaps: Vec<std::sync::Arc<crate::bindless::Viewed>> = runs
            .iter()
            .flat_map(|l| {
                l.deferred()
                    .copies
                    .iter()
                    .filter_map(|s| match s {
                        Step::Heap(v) => Some(v.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        #[cfg(feature = "diagnostics")]
        let uploading = crate::watch::Timed::new(crate::copystat::C::UploadsUs);
        let uploads = (!heaps.is_empty())
            .then(|| crate::bindless::uploads(&heaps))
            .flatten();
        #[cfg(feature = "diagnostics")]
        drop(uploading);
        let runs: Vec<&HostList> = uploads
            .as_ref()
            .map(|u| u.list())
            .into_iter()
            .chain(runs.iter().copied())
            .collect();
        let runs = &runs[..];
        // A frame `crate::capture` lists: every command of every list, in
        // the order the GPU runs them (with `VICTORY_D3D12_DRED`, which
        // notes them).
        #[cfg(feature = "diagnostics")]
        let traced = crate::capture::listed(crate::queue::presented() + 1);
        #[cfg(feature = "diagnostics")]
        if traced {
            for (i, r) in runs.iter().enumerate() {
                let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
                for (k, (note, _)) in notes.iter().enumerate() {
                    tracing::info!(
                        target: "victory_gpu::trace",
                        "s{} l{i}/{} #{k}: {note}",
                        *submitted + 1,
                        runs.len()
                    );
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        let journaling = crate::watch::Timed::new(crate::copystat::C::JournalUs);
        journal_push(*submitted + 1, runs);
        #[cfg(feature = "diagnostics")]
        drop(journaling);
        let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
        // Where each run's lists start in `lists`.
        let mut firsts = Vec::with_capacity(runs.len());
        let mut batch = Batch::default();
        let mut converting = crate::texture::ConversionLists::new();
        // Lists whose every op ran on native Vulkan stay unsubmitted
        // (`VICTORY_SKIP_EMPTY_SUBMITS`): the D3D12 queue runs nothing of
        // them and the fence below is still signalled, so every waiter
        // sees them done. Ours (the upload list, conversions) and any list
        // that recorded a D3D12 op are submitted as before.
        let skip_empty = crate::switch::on("VICTORY_SKIP_EMPTY_SUBMITS");
        let upload_list = uploads.as_ref().map(|u| u.list() as *const HostList);
        for list in runs {
            #[cfg(feature = "diagnostics")]
            let deferred_timer = crate::watch::Timed::new(crate::copystat::C::DeferredUs);
            list.run_deferred(&mut batch);
            #[cfg(feature = "diagnostics")]
            drop(deferred_timer);
            firsts.push(lists.len());
            #[cfg(feature = "diagnostics")]
            let converting_timer = crate::watch::Timed::new(crate::copystat::C::ConvertUs);
            if let Some(converted) = converting.record(self, std::mem::take(&mut batch.convert)) {
                converted.touch_textures();
                if let Some(prelude) = converted.prelude() {
                    lists.push(Some(prelude));
                }
                lists.push(converted.list.cast().ok());
            }
            #[cfg(feature = "diagnostics")]
            drop(converting_timer);
            #[cfg(feature = "diagnostics")]
            let _timed = crate::watch::Timed::new(crate::copystat::C::PreludeUs);
            let submitted = !skip_empty
                || upload_list.is_some_and(|u| std::ptr::eq(*list, u))
                || list.has_gpu_ops();
            if submitted {
                if let Some(prelude) = list.prelude() {
                    lists.push(Some(prelude));
                }
                lists.push(list.list.cast().ok());
            }
        }
        #[cfg(feature = "diagnostics")]
        let flushing = crate::watch::Timed::new(crate::copystat::C::LastFlushUs);
        batch.flush();
        #[cfg(feature = "diagnostics")]
        drop(flushing);
        // Stamped as used only now, with nothing slow left before lowering
        // looks: preparing a batch can take longer than the idle time it
        // asks for, and a texture stamped before that could run at the
        // lowest priority.
        #[cfg(feature = "diagnostics")]
        let touching = crate::watch::Timed::new(crate::copystat::C::TouchUs);
        for list in runs {
            list.touch_textures();
        }
        #[cfg(feature = "diagnostics")]
        drop(touching);
        // Prepared early: what follows waits for the one left running (its
        // lends, residency and marks are the GPU's order). Its wait is not
        // preparing.
        if early {
            started += crate::overlap::finish();
        }
        // Remapped pages lists reach through in-place copies recorded before
        // the remap take the bytes their addresses show, after the steps
        // above wrote title memory (given back once the GPU is done). One
        // list's lock at a time: a submission may name a list twice.
        #[cfg(feature = "diagnostics")]
        let lend_timer = crate::watch::Timed::new(crate::copystat::C::LendUs);
        let lending = {
            let mut let_go: Vec<InPlaceUse> = Vec::new();
            // Each range once: lists declare overlapping views many times.
            let mut used: std::collections::BTreeSet<(usize, usize)> =
                std::collections::BTreeSet::new();
            #[cfg(feature = "diagnostics")]
            let collecting = crate::watch::Timed::new(crate::copystat::C::LendCollectUs);
            for list in runs {
                let deferred = list.deferred();
                let_go.extend(
                    deferred
                        .in_place
                        .values()
                        .filter(|(s, _)| s.is_let_go())
                        .cloned(),
                );
                used.extend(deferred.in_place.values().flat_map(|(s, ranges)| {
                    ranges
                        .iter()
                        .map(|&(at, n)| (at as usize, n.min(s.left(at)) as usize))
                }));
            }
            // Pages of the in-place ranges the lists use that disk loads
            // left without bytes since the lists were recorded (filled then,
            // `Shadow::refresh`) take their bytes, as host copies read them
            // at submission: the GPU reads such a page without faulting.
            // Outside the list locks: a fill may read the disk.
            #[cfg(feature = "diagnostics")]
            {
                drop(collecting);
                crate::copystat::add(crate::copystat::C::LendRanges, used.len() as u64);
            }
            #[cfg(feature = "diagnostics")]
            let filling = crate::watch::Timed::new(crate::copystat::C::LendFillUs);
            crate::watch::fill_lazy_many(used);
            #[cfg(feature = "diagnostics")]
            drop(filling);
            crate::inplace::lend(let_go.iter().map(|(s, r)| (&**s, r)))
        };
        #[cfg(feature = "diagnostics")]
        drop(lend_timer);
        #[cfg(feature = "diagnostics")]
        let in_place_timer = crate::watch::Timed::new(crate::copystat::C::InPlaceWrittenUs);
        // The ranges the lists' shaders write in place, each once
        // (marked written once they have run).
        let written_in_place: Vec<(u64, u64)> = runs
            .iter()
            .flat_map(|l| {
                l.deferred()
                    .in_place_written
                    .iter()
                    .copied()
                    .collect::<Vec<_>>()
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        // Diagnostics (`VICTORY_PROBE_EMPTY_BOUNDS`): the empty bounds those
        // ranges hold before the lists run; those found after and not
        // before appeared while they ran.
        #[cfg(feature = "diagnostics")]
        let bounds_before: Vec<Vec<usize>> = if crate::trail::probe_empty_bounds() {
            written_in_place
                .iter()
                .map(|&(at, len)| {
                    crate::trail::empty_bounds(at as usize, (len as usize).min(1 << 20))
                })
                .collect()
        } else {
            Vec::new()
        };
        // The control: in-place ranges the lists only read (up to 64), on no
        // page the written ranges reach (at any address showing it). Bounds
        // appearing there are mostly a title thread's (or written back by a
        // lend or a copy-back meanwhile, which read after `lend` also
        // counts); as often as in the written ranges, those are mostly not
        // the GPU's in-place writes either.
        #[cfg(feature = "diagnostics")]
        let only_read: Vec<(u64, u64)> = if crate::trail::probe_empty_bounds() {
            let mut read = std::collections::BTreeSet::new();
            for list in runs {
                let deferred = list.deferred();
                read.extend(
                    deferred.in_place.values().flat_map(|(s, ranges)| {
                        ranges.iter().map(|&(at, n)| (at, n.min(s.left(at))))
                    }),
                );
            }
            let page = crate::watch::PAGE as u64;
            let mut written: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
            for &(b, m) in &written_in_place {
                for p in (b / page..(b + m).div_ceil(page)).take(16) {
                    written.insert(p);
                    written.extend(
                        crate::watch::shown_elsewhere((p * page) as usize)
                            .into_iter()
                            .map(|o| o as u64 / page),
                    );
                }
            }
            read.into_iter()
                .filter(|&(a, n)| (a / page..(a + n).div_ceil(page)).all(|p| !written.contains(&p)))
                .take(64)
                .collect()
        } else {
            Vec::new()
        };
        #[cfg(feature = "diagnostics")]
        let read_before: Vec<Vec<usize>> = only_read
            .iter()
            .map(|&(at, len)| crate::trail::empty_bounds(at as usize, (len as usize).min(1 << 20)))
            .collect();
        #[cfg(feature = "diagnostics")]
        drop(in_place_timer);
        // Last before the lists run: every texture they reach is raised by
        // now (`resource::residency`).
        #[cfg(feature = "diagnostics")]
        let residing = crate::watch::Timed::new(crate::copystat::C::ResidentUs);
        crate::resource::make_resident(&self.device, &self.queue);
        #[cfg(feature = "diagnostics")]
        drop(residing);
        #[cfg(feature = "diagnostics")]
        {
            let _timed = crate::watch::Timed::new(crate::copystat::C::MemoryWaitsUs);
            Self::check_memory_waits(runs);
        }
        let prepared = std::time::Instant::now();
        // One ExecuteCommandLists per run (with its prelude): the scheduler
        // can preempt between calls, which one 8-list call gave it no chance
        // to do (shortcut: a hypothesis for the ~2.7 s submission the host
        // reset, not verified on a real GPU). Only the last call waits,
        // unless diagnostics time each list (`VICTORY_GPU_TIMING`).
        // Runs left empty (nothing submitted for them, above) drop out; the
        // run each group belongs to is kept beside it.
        #[allow(unused_mut)]
        let (ranges, mut group_runs) = submission_groups(&firsts, lists.len());
        let mut groups: Vec<&[Option<ID3D12CommandList>]> =
            ranges.iter().map(|&(a, b)| &lists[a..b]).collect();
        // Diagnostics, `VICTORY_ONE_EXECUTE=1`: the title's runs (after the
        // upload run) in one call, as a replay sends a submission's lists:
        // what the calls between them cost the card. Timing only: a run's
        // prelude may expect the buffers the last left to have decayed.
        #[cfg(feature = "diagnostics")]
        if one_execute() && !timing() {
            let start = usize::from(uploads.is_some());
            if groups.len() > start + 1 {
                groups.truncate(start);
                groups.push(&lists[ranges[start].0..]);
                group_runs.truncate(start + 1);
            }
        }
        // First: what the refreshes wrote, to the copies in video memory
        // (`crate::vramcopy`).
        #[cfg(feature = "diagnostics")]
        let video_timer = crate::watch::Timed::new(crate::copystat::C::ToVideoUs);
        let to_video = [crate::vramcopy::list(&self.device)];
        #[cfg(feature = "diagnostics")]
        drop(video_timer);
        let lead = usize::from(to_video[0].is_some());
        if lead > 0 {
            groups.insert(0, &to_video);
        }
        // Last: the written-pages bitmaps the lists marked, read back.
        #[cfg(feature = "diagnostics")]
        let marking = crate::watch::Timed::new(crate::copystat::C::MarksUs);
        let mut marks: Vec<MarkBits> = Vec::new();
        for list in runs {
            for m in &list.deferred().marks {
                if !marks.iter().any(|k| k.gpu.as_raw() == m.gpu.as_raw()) {
                    marks.push(m.clone());
                }
            }
        }
        let tail = [(!marks.is_empty())
            .then(|| self.read_marks(&marks))
            .flatten()];
        if tail[0].is_some() {
            groups.push(&tail);
        }
        if skip_empty && groups.is_empty() {
            // Nothing of the D3D12 queue to run (every list stayed
            // unsubmitted); the fence below is still signalled, so the
            // lists count as done. Only with the switch on: without it,
            // a submission of no lists signalled nothing, as before.
            groups.push(&[]);
        }
        #[cfg(feature = "diagnostics")]
        drop(marking);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::PrepareUs,
            started.elapsed().as_micros() as u64,
        );
        #[cfg(feature = "diagnostics")]
        crate::overlapprobe::prepared();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::FaultsPrep,
            crate::copystat::page_faults().saturating_sub(faults),
        );
        #[cfg(feature = "diagnostics")]
        crate::wsfaults::PREPARING.store(false, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        let each = timing();
        #[cfg(not(feature = "diagnostics"))]
        let each = false;
        // Timed lists and listed frames read what ran right away; they wait.
        #[cfg(feature = "diagnostics")]
        let mut leaving = leave && !each && !traced;
        #[cfg(not(feature = "diagnostics"))]
        let mut leaving = leave;
        let mut removed_in = None;
        // The upload list's copies on the copy queue (`crate::copyqueue`):
        // run once the main queue has run what comes before the upload list
        // in its group (its prelude, which leaves their textures common).
        let copies = uploads.as_ref().and_then(|u| u.copies());
        // And the GPU way's detiling on our compute queue, after them.
        let detiles = uploads.as_ref().and_then(|u| u.detiles());
        let queued = copies.is_some() || detiles.is_some();
        if let Some(vmm) = crate::vmm::global() {
            vmm.flush_backend();
        }
        if let Some(vk) = crate::vk::global() {
            vk.flush_compute_batch(crate::vk::sparse());
        }
        // Waited submissions timing no single list: a stamp before each
        // group and after the last. `order` is the groups as sent, each
        // with its index in `groups` (none for a stamp).
        #[cfg(feature = "diagnostics")]
        let bracket = (!leave && !each)
            .then(|| Bracket::get(&self.device))
            .flatten()
            .and_then(|b| {
                // The two stamps around the other queues' work are sent only
                // with work queued there.
                let sent = if queued { groups.len() + 3 } else { groups.len() + 1 };
                Some((b, b.record(&self.device, groups.len() + 3, groups.len(), sent)?))
            });
        #[cfg(feature = "diagnostics")]
        let stamps: Vec<[Option<ID3D12CommandList>; 1]> = bracket
            .iter()
            .flat_map(|(_, l)| l.iter().map(|l| [Some(l.clone())]))
            .collect();
        #[allow(unused_mut)]
        let mut order: Vec<(&[Option<ID3D12CommandList>], Option<usize>)> =
            groups.iter().enumerate().map(|(i, g)| (*g, Some(i))).collect();
        #[cfg(feature = "diagnostics")]
        if !stamps.is_empty() {
            order = groups
                .iter()
                .enumerate()
                .flat_map(|(i, g)| [(&stamps[i][..], None), (*g, Some(i))])
                .chain([(&stamps[groups.len()][..], None)])
                .collect();
        }
        #[cfg(feature = "diagnostics")]
        let (recorded, executed, cpu) = (prepared.elapsed(), qpc(), cpu_busy());
        #[cfg(feature = "diagnostics")]
        let threads = bracket.is_some().then(crate::threadcpu::sample);
        let sends = order.len();
        for (i, &(group, of)) in order.iter().enumerate() {
            let started = std::time::Instant::now();
            #[cfg(feature = "diagnostics")]
            crate::resource::life::note(0, crate::resource::life::SUBMITTED, *submitted, 0);
            // SAFETY: closed lists; the fence and event are ours.
            unsafe {
                // The upload list is the first run, so its group starts the lists.
                match queued.then_some(()).filter(|_| std::ptr::eq(group.as_ptr(), lists.as_ptr())) {
                    Some(()) => {
                        let (before, upload) = group.split_at(group.len() - 1);
                        if !before.is_empty() {
                            crate::ledger::probe(|| self.queue.ExecuteCommandLists(before));
                        }
                        // The bracket's stamps around the other queues' work.
                        #[cfg(feature = "diagnostics")]
                        let inner = stamps.get(groups.len() + 1..);
                        #[cfg(feature = "diagnostics")]
                        if let Some(s) = inner {
                            self.queue.ExecuteCommandLists(&s[0]);
                        }
                        for run in [copies, detiles].into_iter().flatten() {
                            run.run(&self.queue);
                        }
                        #[cfg(feature = "diagnostics")]
                        if let Some(s) = inner {
                            self.queue.ExecuteCommandLists(&s[1]);
                        }
                        crate::ledger::probe(|| self.queue.ExecuteCommandLists(upload));
                    }
                    None => {
                        if !group.is_empty() {
                            crate::ledger::probe(|| self.queue.ExecuteCommandLists(group));
                        }
                    }
                }
                if leaving && i + 1 == sends {
                    *submitted += 1;
                    let left = self.queue.Signal(&self.fence, *submitted).and_then(|()| {
                        self.fence.SetEventOnCompletion(*submitted, self.left_event)
                    });
                    if let Err(e) = left {
                        // Nothing would say when it is done: completed now,
                        // as a waited submission whose wait failed.
                        tracing::warn!(error = %e, "host submission not waited for");
                        leaving = false;
                    }
                } else if each || i + 1 == sends {
                    *submitted += 1;
                    let waited = self
                        .queue
                        .Signal(&self.fence, *submitted)
                        .and_then(|()| self.fence.SetEventOnCompletion(*submitted, self.event));
                    match waited {
                        Ok(()) => {
                            let _held = crate::pause::hold();
                            WaitForSingleObject(self.event, INFINITE);
                        }
                        Err(e) => tracing::warn!(error = %e, "host submission not waited for"),
                    }
                }
            }
            #[cfg(feature = "diagnostics")]
            crate::resource::life::note(0, crate::resource::life::RAN, *submitted, 0);
            let run = of.and_then(|g| g.checked_sub(lead)).and_then(|g| group_runs.get(g).copied());
            #[cfg(feature = "diagnostics")]
            if let Some(r) = run.filter(|_| each) {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                runs[r].account(frequency);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(r) =
                run.filter(|_| each && started.elapsed() > std::time::Duration::from_millis(50))
            {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                let commands = runs[r]
                    .notes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len();
                tracing::warn!(
                    ms = started.elapsed().as_millis(),
                    commands,
                    "slow host list"
                );
                let (slowest, untimed) = runs[r].slowest(frequency, 6);
                for (ms, op) in slowest {
                    tracing::warn!("slow list command, {ms:.1} ms: {op}");
                }
                if untimed > 0 {
                    tracing::warn!(
                        untimed,
                        "slow list: commands not timed (no timestamp slot could be made)"
                    );
                }
            }
            if groups.len() > 1
                && run.is_some()
                && removed_in.is_none()
                // SAFETY: a plain query.
                && unsafe { self.device.GetDeviceRemovedReason() }.is_err()
            {
                removed_in = run;
            }
            let _ = (i, started);
        }
        let _ = &firsts;
        #[cfg(feature = "diagnostics")]
        if let Some((b, _)) = &bracket {
            let (woke, cpu_woke) = (qpc(), cpu_busy());
            if let Some(threads) = &threads {
                crate::threadcpu::account(threads, &crate::threadcpu::sample());
            }
            let kinds = UPLOAD_PARTS_SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((at, upload, ends)) = b.read(&self.queue, groups.len() + 3, kinds.len()) {
                use crate::copystat::{C, add};
                add(C::GpuRecordUs, recorded.as_micros() as u64);
                add(C::GpuLaunchUs, qpc_us(executed, at[0]));
                add(C::GpuWakeUs, qpc_us(at[groups.len()], woke));
                add(C::GpuBracketed, 1);
                // From the launch to the wake: wall time, and processor time
                // (100 ns units to microseconds) of this process and of others.
                let process = cpu_woke.0.saturating_sub(cpu.0) / 10;
                add(C::GpuWindowUs, qpc_us(executed, woke));
                add(C::GpuProcessCpuUs, process);
                add(C::GpuOthersCpuUs, (cpu_woke.1.saturating_sub(cpu.1) / 10).saturating_sub(process));
                for (g, group) in groups.iter().enumerate() {
                    let kind = if g < lead {
                        C::GpuToVideoUs
                    } else if uploads.is_some() && std::ptr::eq(group.as_ptr(), lists.as_ptr()) {
                        C::GpuUploadRunUs
                    } else if g.checked_sub(lead).is_some_and(|g| group_runs.get(g).is_some()) {
                        C::GpuCardUs
                    } else {
                        C::GpuTailUs
                    };
                    let (first, next) = (at[g], at[g + 1]);
                    if matches!(kind, C::GpuCardUs) {
                        add(C::GpuTitleExecutes, 1);
                    }
                    if queued && matches!(kind, C::GpuUploadRunUs) {
                        // Prelude, the other queues' copies and detiling,
                        // the upload list.
                        let (a, b) = (at[groups.len() + 1], at[groups.len() + 2]);
                        add(C::GpuPreludeUs, qpc_us(first, a));
                        add(C::GpuSideQueuesUs, qpc_us(a, b));
                        add(C::GpuUploadWaitUs, qpc_us(b, upload));
                        add(kind, qpc_us(upload, next));
                        // The upload list's parts, each to its stamp; the
                        // last stamp to its end is closing it.
                        let mut from = upload;
                        for (part, &end) in kinds.iter().zip(&ends) {
                            let c = match part {
                                UploadPart::Other => C::GpuUploadOtherUs,
                                UploadPart::Work => C::GpuUploadWorkUs,
                                UploadPart::Readable => C::GpuUploadReadableUs,
                            };
                            add(c, qpc_us(from, end));
                            if matches!(part, UploadPart::Readable) {
                                add(C::GpuUploadTextures, 1);
                            }
                            from = end;
                        }
                        add(C::GpuUploadCloseUs, qpc_us(from, next));
                    } else {
                        add(kind, qpc_us(first, next));
                    }
                }
            }
        }
        // A listed frame's draws, dumped once it is complete.
        #[cfg(feature = "diagnostics")]
        let mut targets: Vec<(usize, String)> = Vec::new();
        #[cfg(feature = "diagnostics")]
        if traced {
            for r in runs {
                for t in r.targets.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                    if !targets.iter().any(|x| x.0 == t.0) {
                        targets.push(t.clone());
                    }
                }
            }
        }
        #[allow(unused_mut)]
        let mut held: Vec<Option<ID3D12CommandList>> = tail.into_iter().collect();
        #[cfg(feature = "diagnostics")]
        held.extend(to_video);
        // What it may write while it runs, for the next one prepared early.
        let writes = (leaving && ours && crate::overlap::on()).then(|| Self::writes(runs, &written_in_place));
        let left = Left {
            runs: runs.iter().map(|&r| r as *const HostList).collect(),
            lists,
            held,
            marks,
            uploads,
            converting,
            removed_in,
            started,
            prepared,
            lending,
            written_in_place,
            #[cfg(feature = "diagnostics")]
            probe: EmptyBoundsProbe {
                bounds_before,
                only_read,
                read_before,
            },
        };
        if leaving {
            if let Some(writes) = writes {
                crate::overlap::running(Some(std::sync::Arc::new(writes)));
            }
            self.leave(left);
            return;
        }
        let completed = self.complete(left);
        // A listed frame: what this submission's lists drew, as it is now
        // (the dumps submit lists of their own); nothing if the device went.
        #[cfg(not(feature = "diagnostics"))]
        let _ = completed;
        #[cfg(feature = "diagnostics")]
        if traced && completed {
            let sub = *submitted;
            drop(submitted);
            crate::capture::dump_submission(sub, &targets);
        }
    }

    /// What a submission of `runs` may write while it runs, for the next one
    /// prepared early (`crate::overlap`).
    fn writes(runs: &[&HostList], in_place: &[(u64, u64)]) -> crate::overlap::Writes {
        let (mut declared, mut tables, mut viewed) = (Vec::new(), Vec::new(), Vec::new());
        let mut anywhere = None;
        for list in runs {
            let deferred = list.deferred();
            if deferred.table_writes {
                anywhere = Some(crate::overlap::Undeclared::Table);
            }
            let mut heaps = 0;
            for step in &deferred.copies {
                match step {
                    Step::GpuWrite(shadow, address, len, _) => {
                        declared.push((std::sync::Arc::as_ptr(shadow) as usize, *address, address + len));
                    }
                    &Step::Memory(key) => tables.push(key),
                    // What its shaders may write through views: the heap's
                    // unordered ranges.
                    Step::Heap(v) if deferred.view_writes => {
                        heaps += 1;
                        viewed.extend(v.unordered());
                    }
                    _ => {}
                }
            }
            if deferred.view_writes && heaps == 0 {
                anywhere.get_or_insert(crate::overlap::Undeclared::Views);
            }
        }
        crate::overlap::Writes::new(
            declared.into_iter(),
            in_place.iter().map(|&(a, n)| (a as usize, (a + n) as usize)).chain(viewed),
            runs.iter().map(|&r| r as *const HostList as usize),
            tables.into_iter(),
            anywhere,
            crate::watch::shown_elsewhere,
        )
    }

    /// Leaves a submitted `left` running: the completer thread completes it
    /// once the GPU is done, and everything that needs it done waits
    /// (`settle`).
    fn leave(&self, left: Left) {
        // The completer serves the one host there is.
        if !host().is_some_and(|h| std::ptr::eq(h, self)) {
            // SAFETY: our event, set when the submission is done.
            unsafe { WaitForSingleObject(self.left_event, INFINITE) };
            self.complete(left);
            return;
        }
        let completer = self.completer.get_or_init(|| {
            let (send, take) = std::sync::mpsc::channel::<Left>();
            let spawned = std::thread::Builder::new()
                .name("victory completer".into())
                .spawn(move || {
                    COMPLETING.set(true);
                    let Some(host) = host() else { return };
                    for left in take {
                        host.land(left);
                    }
                });
            if let Err(e) = spawned {
                fail(format_args!("no completer thread: {e}"));
            }
            send
        });
        {
            let mut flight = self.flight.lock().unwrap_or_else(|e| e.into_inner());
            flight.busy = true;
            flight.gpu_done = None;
        }
        if let Err(back) = completer.send(left) {
            // No completer: completed here.
            // SAFETY: our event, set when the submission is done.
            unsafe { WaitForSingleObject(self.left_event, INFINITE) };
            let gpu_done = std::time::Instant::now();
            self.complete(back.0);
            self.lands(gpu_done);
        }
    }

    /// On the completer: once `left` has run, its completion, then the
    /// title fence signals that waited for it.
    fn land(&self, left: Left) {
        // SAFETY: our event, set when the submission is done.
        unsafe { WaitForSingleObject(self.left_event, INFINITE) };
        let gpu_done = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        {
            self.flight.lock().unwrap_or_else(|e| e.into_inner()).gpu_done = Some(gpu_done);
        }
        self.complete(left);
        self.lands(gpu_done);
    }

    /// The submission left running is complete (its GPU work done at
    /// `gpu_done`): the fence signals given meanwhile, in order, then
    /// whoever waits for it goes on.
    fn lands(&self, gpu_done: std::time::Instant) {
        let mut flight = self.flight.lock().unwrap_or_else(|e| e.into_inner());
        for (fence, value) in flight.signals.drain(..) {
            crate::fence::signal_held(fence as crate::object::This, value, gpu_done);
        }
        crate::overlap::running(None);
        flight.busy = false;
        self.landed.notify_all();
    }

    /// Waits until no submission is left running (at once if none is, or on
    /// the completer itself): before anything that reuses or releases what
    /// one may still run or complete.
    /// Lists held back to merge (`VICTORY_MERGE`) run first.
    pub(crate) fn settle(&self) {
        self.settle_by(Waiter::Other);
    }

    /// [`Host::settle`] by `waiter` (counted in diagnostics).
    pub(crate) fn settle_by(&self, waiter: Waiter) {
        self.flush();
        self.wait_landed_by(waiter);
        // Lists reset since may have held the last copy pinning a pool.
        crate::inplace::retry_releases();
    }

    /// Diagnostics: the lists' waits for a memory value, which nothing
    /// honours, read just before they run: a wait not met yet means the GPU
    /// runs work the console would hold until the CPU or other work writes
    /// that value. The first few are logged, then every 256th, with counts.
    #[cfg(feature = "diagnostics")]
    fn check_memory_waits(runs: &[&HostList]) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SEEN: AtomicU64 = AtomicU64::new(0);
        static DIFFERENT: AtomicU64 = AtomicU64::new(0);
        for list in runs {
            let waits = list.deferred().memory_waits.clone();
            for (address, comparison, reference, bytes) in waits {
                // SAFETY: the title names its own GPU memory, which is CPU
                // memory here; read as the GPU would.
                let now = unsafe {
                    if bytes == 4 {
                        u64::from((address as *const u32).read_volatile())
                    } else {
                        (address as *const u64).read_volatile()
                    }
                };
                let reference = if bytes == 4 { reference & 0xffff_ffff } else { reference };
                let seen = SEEN.fetch_add(1, Relaxed) + 1;
                let different = if now != reference { DIFFERENT.fetch_add(1, Relaxed) + 1 } else { DIFFERENT.load(Relaxed) };
                if seen <= 40 || (now != reference && different <= 40) || seen.is_multiple_of(256) {
                    tracing::warn!(
                        address = format_args!("{address:#x}"),
                        comparison,
                        reference = format_args!("{reference:#x}"),
                        now = format_args!("{now:#x}"),
                        bytes,
                        seen,
                        different,
                        "probe: a list's wait for a memory value, read as it is submitted"
                    );
                }
            }
        }
    }

    /// Whether no submission is left running, waiting up to `limit` for
    /// the running one to land.
    fn landed_within(&self, limit: std::time::Duration) -> bool {
        let flight = self.flight.lock().unwrap_or_else(|e| e.into_inner());
        if !flight.busy {
            return true;
        }
        let (flight, _) = self.landed.wait_timeout(flight, limit).unwrap_or_else(|e| e.into_inner());
        !flight.busy
    }

    /// `settle` without running held-back lists: inside a submission.
    pub(crate) fn wait_landed(&self) {
        self.wait_landed_by(Waiter::Other);
    }

    /// [`Host::wait_landed`] by `waiter` (counted in diagnostics).
    pub(crate) fn wait_landed_by(&self, waiter: Waiter) {
        if COMPLETING.get() {
            return;
        }
        let mut flight = self.flight.lock().unwrap_or_else(|e| e.into_inner());
        let _held = flight.busy.then(crate::pause::hold);
        #[cfg(feature = "diagnostics")]
        let waited = flight.busy.then(std::time::Instant::now);
        #[cfg(not(feature = "diagnostics"))]
        let _ = waiter;
        while flight.busy {
            flight = self.landed.wait(flight).unwrap_or_else(|e| e.into_inner());
        }
        #[cfg(feature = "diagnostics")]
        if let Some(since) = waited {
            let now = std::time::Instant::now();
            let after = flight.gpu_done.map_or(0, |d| now.duration_since(d.max(since)).as_micros() as u64);
            let mut w = LANDED_WAITS.lock().unwrap_or_else(|e| e.into_inner());
            let w = &mut w[waiter as usize];
            w[0] += 1;
            w[1] += now.duration_since(since).as_micros() as u64;
            w[2] += after;
        }
        drop(flight);
        // Nothing runs: a submission prepared early needs no more care.
        crate::overlap::landed();
    }

    /// A title queue's fence signal: held back while a submission is left
    /// running (true), so the title sees the value only once that work is
    /// complete, as on the console; false if nothing is running.
    pub(crate) fn defer_signal(&self, fence: crate::object::This, value: u64) -> bool {
        let mut flight = self.flight.lock().unwrap_or_else(|e| e.into_inner());
        if !flight.busy {
            return false;
        }
        crate::fence::hold(fence);
        flight.signals.push((fence as usize, value));
        true
    }

    /// After a submission has run: what goes back to title memory and the
    /// writes that tell the title it is done. False if the device was
    /// removed.
    fn complete(&self, left: Left) -> bool {
        let Left {
            runs,
            lists,
            held,
            marks,
            uploads,
            converting,
            removed_in,
            started,
            prepared,
            lending,
            written_in_place,
            #[cfg(feature = "diagnostics")]
                probe:
                EmptyBoundsProbe {
                    bounds_before,
                    only_read,
                    read_before,
                },
        } = left;
        // SAFETY: the lists a submission names stay put until it is
        // complete: resetting or releasing one waits for that (`settle`).
        let runs: Vec<&HostList> = runs.iter().map(|&r| unsafe { &*r }).collect();
        let runs = &runs[..];
        let gpu = prepared.elapsed();
        SUBMISSION_US[0].fetch_add((prepared - started).as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_TOTAL_US[0].fetch_add((prepared - started).as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_TOTAL_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        // `VICTORY_RECORD_WHEN=slow-submission>=<ms>`.
        #[cfg(feature = "diagnostics")]
        crate::replay::when::submission(gpu.as_secs_f64() * 1e3);
        // The host resets a device whose submission runs for about 2 s.
        if gpu > std::time::Duration::from_millis(250) {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| {
                    l.pipelines
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                })
                .collect();
            tracing::warn!(
                ms = gpu.as_millis(),
                lists = runs.len(),
                ?pipelines,
                "slow host submission"
            );
        }
        // SAFETY: a plain query.
        if let Err(reason) = unsafe { self.device.GetDeviceRemovedReason() } {
            let what = format!(
                "host GPU device removed after a submission of {} lists{}{}{}{}",
                runs.len(),
                journal_text(),
                self.removal_data(runs),
                last_notes(runs),
                removed_during(runs, removed_in)
            );
            // shortcut: opt-in, for runs that should log a removal and go on
            // (menus, audio, scripts); no device is made again, so nothing
            // draws afterwards and the title's GPU output is lost.
            if !survive_removal() {
                fail(format_args!("{what}"));
            }
            // `fail` adds the reason itself; without it a hang and a fault
            // read alike.
            tracing::error!(
                "{what}; device removed: {reason}; VICTORY_SURVIVE_REMOVAL=1: the run goes on without the GPU"
            );
            REMOVAL_SURVIVED.store(true, Ordering::Relaxed);
            Self::finish_without_gpu(runs);
            return false;
        }
        // What shaders wrote goes back before the bottom-of-pipe writes,
        // which tell the title the GPU is done; each range once per
        // submission, however many dispatches declared it (the world's
        // passes declare the same big ranges dozens of times).
        let copying = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let faults = crate::copystat::page_faults();
        lending.give_back();
        // One list's lock at a time: a submission may name a list twice.
        let mut back: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, bool)> = Vec::new();
        let mut index: std::collections::HashMap<(usize, usize, usize), usize> =
            std::collections::HashMap::new();
        for list in runs {
            let deferred = list.deferred();
            // Shaders that read memory with no copy computed something else
            // than the console's: it stays out of title memory, where it broke
            // the title's own data (runs c1, c4).
            // Every check runs: each classifies its table's misses for
            // the copy-backs after.
            let missed = deferred.missed.iter().fold(false, |any, check| check() | any);
            for step in &deferred.copies {
                if let Step::GpuWrite(shadow, address, len, _) = step {
                    let key = (std::sync::Arc::as_ptr(shadow) as usize, *address, *len);
                    match index.get(&key) {
                        Some(&i) => back[i].3 &= !missed,
                        None => {
                            index.insert(key, back.len());
                            back.push((shadow.clone(), *address, *len, !missed));
                        }
                    }
                }
            }
        }
        // Pages shaders marked first: the copy-backs below end what the
        // copies keep for them.
        let withheld: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = back
            .iter()
            .filter(|b| !b.3)
            .map(|(s, a, n, _)| (s.clone(), *a, *n))
            .collect();
        crate::vramcopy::begin_back();
        let marked = crate::shadow::take_marks(&withheld);
        #[cfg(feature = "diagnostics")]
        crate::overlapprobe::written(
            back.iter()
                .map(|(_, a, n, _)| (*a, a + n))
                .chain(marked.iter().map(|(_, page)| (*page, page + crate::watch::PAGE)))
                .chain(written_in_place.iter().map(|&(a, n)| (a as usize, (a + n) as usize))),
        );
        // `VICTORY_WRITER`: the pipelines of a submission that marked a
        // watched buffer's pages.
        #[cfg(feature = "diagnostics")]
        crate::writer::marked(marked.iter().map(|(_, page)| *page), || {
            runs.iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect()
        });
        crate::shadow::bring_back_due(&marked, &back);
        crate::shadow::copy_back_marked_pages(&marked);
        crate::descriptor::host::note_reads(crate::shadow::take_reads());
        #[cfg(feature = "diagnostics")]
        let ranges_timed = crate::watch::Timed::new(crate::copystat::C::BackRangesUs);
        for (shadow, address, len, goes_back) in &back {
            let (address, len) = (*address, *len);
            if *goes_back {
                let written = shadow.copy_back(address, len);
                COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            } else {
                shadow.keep_writes(address, len);
                crate::memory::note_withheld(len as u64);
            }
        }
        #[cfg(feature = "diagnostics")]
        drop(ranges_timed);
        #[cfg(feature = "diagnostics")]
        let after_timed = crate::watch::Timed::new(crate::copystat::C::BackAfterUs);
        for list in runs {
            for work in &list.deferred().after {
                work();
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::draw::probe_writers_flush();
        for list in runs {
            for work in &list.deferred().read_back {
                work();
            }
        }
        // What shaders wrote in place is written for trackers too, at the
        // addresses and wherever else the title shows those pages (a host
        // copy or a texture over another mapping of them). After the
        // copy-backs: they read a changed page as the title's write and keep
        // its bytes over the shaders', and the declared ranges (up to a whole
        // copy) cover pages the copies' shaders wrote. Each range once,
        // outside the list locks.
        #[cfg(feature = "diagnostics")]
        drop(after_timed);
        #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
        for (i, &(at, len)) in written_in_place.iter().enumerate() {
            #[cfg(feature = "diagnostics")]
            let in_place_timed = crate::watch::Timed::new(crate::copystat::C::InPlaceUs);
            crate::watch::gpu_wrote(at as usize, len as usize);
            #[cfg(feature = "diagnostics")]
            {
                drop(in_place_timed);
                let pages =
                    (at + len).div_ceil(crate::watch::PAGE as u64) - at / crate::watch::PAGE as u64;
                crate::copystat::add(crate::copystat::C::InPlacePages, pages);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(before) = bounds_before.get(i) {
                let new = crate::trail::scan_new_empty_bounds(
                    at as usize,
                    (len as usize).min(1 << 20),
                    before,
                    "-1 beside infinities (empty bounds) appeared while GPU work wrote in place",
                );
                crate::trail::probe_count(true, !new.is_empty());
                // The first few hundred: a run may see thousands.
                static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if let Some(&hit) = new.first()
                    && LOGGED.fetch_add(1, Ordering::Relaxed) < 300
                {
                    let writers: Vec<String> = runs
                        .iter()
                        .flat_map(|l| l.in_place_writers((at, len)))
                        .map(|w| w.to_string())
                        .collect();
                    tracing::warn!(
                        hit = format_args!("{hit:#x}"),
                        range = format_args!("{at:#x}+{len:#x}"),
                        shown_also = ?crate::watch::shown_elsewhere(hit).iter().map(|p| format!("{:#x}", p + hit % crate::watch::PAGE)).collect::<Vec<_>>(),
                        "empty bounds appeared in a range written in place by: {}",
                        writers.join(" || ")
                    );
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        for (&(at, len), before) in only_read.iter().zip(&read_before) {
            let new = crate::trail::scan_new_empty_bounds(
                at as usize,
                (len as usize).min(1 << 20),
                before,
                "-1 beside infinities (empty bounds) appeared while GPU work only read in place",
            );
            crate::trail::probe_count(false, !new.is_empty());
            static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if let Some(&hit) = new.first()
                && LOGGED.fetch_add(1, Ordering::Relaxed) < 300
            {
                tracing::warn!(
                    hit = format_args!("{hit:#x}"),
                    range = format_args!("{at:#x}+{len:#x}"),
                    "empty bounds appeared in a range only read in place (the control)"
                );
            }
        }
        COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
        SUBMISSION_TOTAL_US[2].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::FaultsBack,
            crate::copystat::page_faults().saturating_sub(faults),
        );
        for list in runs {
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        // The submission has run: its conversion lists go back to the pool
        // now, before any dumps submit lists of their own.
        drop(converting);
        // The submission has run and the next waits for it (`settle`).
        release_retired();
        self.log_messages();
        drop((uploads, lists, held, marks));
        true
    }

    /// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
    /// it lies in (by the names we give them) or the title memory copy just
    /// below it; for each list that did not finish, the command it stopped
    /// at and what the draws and dispatches in flight there run (or, in
    /// lists that never started, the pipelines they bind).
    fn removal_data(&self, runs: &[&HostList]) -> String {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return String::new();
        };
        let mut text = String::new();
        let mut fault_va = None;
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
                && fault.PageFaultVA != 0
            {
                let va = fault.PageFaultVA;
                fault_va = Some(va);
                text.push_str(&format!("; page fault at {va:#x}"));
                for (what, head) in [
                    ("inside", fault.pHeadExistingAllocationNode),
                    ("inside freed", fault.pHeadRecentFreedAllocationNode),
                ] {
                    let mut names = Vec::new();
                    let mut node = head;
                    while let Some(n) = node.as_ref()
                        && names.len() < 8
                    {
                        let name = if n.ObjectNameW.is_null() {
                            "unnamed".to_owned()
                        } else {
                            n.ObjectNameW.to_string().unwrap_or_default()
                        };
                        names.push(format!("{name} (type {})", n.AllocationType.0));
                        node = n.pNext;
                    }
                    if !names.is_empty() {
                        text.push_str(&format!("; {what} {names:?}"));
                    }
                    #[cfg(feature = "diagnostics")]
                    for name in names.iter().filter(|_| what == "inside freed") {
                        text.push_str(&crate::resource::life::of(name));
                    }
                }
                text.push_str(&crate::shadow::near(va));
                text.push_str(&crate::descriptor::host::near_heaps(va));
            }
            // Silence would read as "no fault" where the query failed.
            if fault_va.is_none() {
                match dred.GetPageFaultAllocationOutput1() {
                    Ok(_) => text.push_str("; no page fault reported"),
                    Err(e) => text.push_str(&format!("; no page fault data ({e})")),
                }
            }
            // The plain output: the extended one (with marker texts) came
            // back without stopped lists on this host.
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("; no breadcrumbs ({e})"));
                    if !dred_on() {
                        text.push_str(" (device-removed data is off: VICTORY_D3D12_DRED=1 in a diagnostics build)");
                    }
                    // A reset after a long list names its programs even so.
                    let pipelines: std::collections::BTreeSet<String> = runs
                        .iter()
                        .flat_map(|l| {
                            l.pipelines
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone()
                        })
                        .collect();
                    text.push_str(&format!("; pipelines of the submission {pipelines:?}"));
                    return text;
                }
            };
            // The nodes, oldest list first, and which run each is.
            let mut nodes = Vec::new();
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                nodes.push(p);
                node = p.pNext;
            }
            let index: Vec<Option<usize>> = nodes
                .iter()
                .map(|p| runs.iter().position(|r| r.is_node(p)))
                .collect();
            if let Some(last) = nodes.last()
                && index.iter().all(Option::is_none)
            {
                let name = |w: windows::core::PCWSTR, a: *const u8| {
                    let w = (!w.is_null()).then(|| w.to_string().unwrap_or_default());
                    let a = (!a.is_null()).then(|| {
                        std::ffi::CStr::from_ptr(a.cast())
                            .to_string_lossy()
                            .into_owned()
                    });
                    format!("{w:?}/{a:?}")
                };
                tracing::warn!(
                    nodes = nodes.len(),
                    last_pointer = ?last.pCommandList.as_ref().map(|l| l.as_raw()),
                    last_names = %name(last.pCommandListDebugNameW, last.pCommandListDebugNameA),
                    "no breadcrumb node named one of our lists"
                );
            }
            // Every list's progress (done/count), in the runtime's order.
            let progress: Vec<String> = nodes
                .iter()
                .zip(&index)
                .map(|(p, index)| {
                    let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                    format!("{done}/{} {index:?}", p.BreadcrumbCount)
                })
                .collect();
            text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
            for (p, index) in nodes.iter().zip(&index) {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                    let history =
                        std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                    text.push_str(&format!(
                        "; a list stopped at command {done} of {} (op {})",
                        p.BreadcrumbCount, history[done as usize].0
                    ));
                    let run = index.map(|i| runs[i]);
                    // The k-th marker command is the k-th note.
                    #[cfg(feature = "diagnostics")]
                    let markers: Vec<(u32, String)> = run.map_or_else(Vec::new, |r| {
                        let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
                        history
                            .iter()
                            .enumerate()
                            .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                            .zip(notes.iter())
                            .map(|((at, _), (note, range))| {
                                let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                                (at as u32, format!("{note}{}", place.unwrap_or_default()))
                            })
                            .collect()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    let markers: Vec<(u32, String)> = Vec::new();
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = fault_va;
                    if done > 0 {
                        text.push_str(&in_flight(history, &markers, done as usize));
                    } else if let Some(r) = run {
                        let pipelines = r.pipelines.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&format!(", its pipelines {pipelines:?}"));
                    }
                }
            }
        }
        text
    }

    /// Moves the debug layer's messages into our log; returns the first
    /// error among them.
    pub(crate) fn log_messages(&self) -> Option<String> {
        let Some(queue) = &self.messages else {
            return None;
        };
        let mut first_error = None;
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12: {text}");
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// A host render target view of `resource`, valid until it is recorded.
    pub(crate) fn rtv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        // SAFETY: a slot of our heap and a live resource.
        unsafe {
            let mut handle = self.rtvs.GetCPUDescriptorHandleForHeapStart();
            handle.ptr += (slot * self.rtv_size) as usize;
            self.device
                .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }

    /// A slot of CPU-only views, valid until it is recorded.
    pub(crate) fn cpu_view(&self) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_cpu_view.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        // SAFETY: a live heap.
        let mut handle = unsafe { self.cpu_views.GetCPUDescriptorHandleForHeapStart() };
        handle.ptr += (slot * self.cpu_view_size) as usize;
        handle
    }

    /// A host depth view of `resource`, valid until it is recorded.
    pub(crate) fn dsv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        // SAFETY: a slot of our heap and a live resource.
        unsafe {
            let mut handle = self.dsvs.GetCPUDescriptorHandleForHeapStart();
            handle.ptr += (slot * self.dsv_size) as usize;
            self.device
                .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
            handle
        }
    }
}

impl HostList {
    /// The noted commands that took longest on the GPU, longest first, as
    /// (milliseconds, text), and how many noted commands were not timed for
    /// lack of a timestamp slot (diagnostics, timing on, after the list ran).
    #[cfg(feature = "diagnostics")]
    fn slowest(&self, frequency: u64, n: usize) -> (Vec<(f64, String)>, usize) {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let stamps = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        let Some(read) = stamps.read(stamps.written(notes.len())) else {
            tracing::warn!("slow list: its timestamps could not be read back");
            return (Vec::new(), 0);
        };
        let ticks = command_ticks(&read, notes.len());
        let untimed = notes.len() - ticks.len();
        let mut times: Vec<(f64, String)> = ticks
            .into_iter()
            .map(|(i, t)| {
                (
                    t as f64 * 1e3 / frequency.max(1) as f64,
                    notes[i].0.chars().take(slow_note_chars()).collect(),
                )
            })
            .collect();
        times.sort_by(|a, b| b.0.total_cmp(&a.0));
        times.truncate(n);
        (times, untimed)
    }

    /// Adds each timed command's GPU time to [`BY_PROGRAM`] (diagnostics,
    /// timing on, after the list ran): every list, not only slow ones.
    #[cfg(feature = "diagnostics")]
    fn account(&self, frequency: u64) {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let stamps = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        let Some(read) = stamps.read(stamps.written(notes.len())) else {
            return;
        };
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).account();
        let mut by = BY_PROGRAM.lock().unwrap_or_else(|e| e.into_inner());
        let by = by.get_or_insert_with(Default::default);
        let mut kinds = BY_KIND.lock().unwrap_or_else(|e| e.into_inner());
        let kinds = kinds.get_or_insert_with(Default::default);
        for (i, ticks) in command_ticks(&read, notes.len()) {
            let sum = by.entry(program_key(&notes[i].0)).or_default();
            let ms = ticks as f64 * 1e3 / frequency.max(1) as f64;
            sum.0 += ms;
            sum.1 += 1;
            let kind = kinds.entry(kind_key(&notes[i].0)).or_default();
            kind.0 += ms;
            kind.1 += 1;
            // `VICTORY_RECORD_WHEN=slow-dispatch:<hash>>=<ms>`.
            crate::replay::when::timed(&notes[i].0, ms);
        }
    }

    /// Whether `node` of the device-removed data (its breadcrumbs) is this
    /// list.
    fn is_node(&self, node: &D3D12_AUTO_BREADCRUMB_NODE) -> bool {
        // SAFETY: only the pointer and the name text are read: the pointer is
        // compared, never used, and the name is the runtime's copy.
        let (pointer, wide, ansi) = unsafe {
            (
                node.pCommandList.as_ref().map(|l| l.as_raw() as usize),
                (!node.pCommandListDebugNameW.is_null())
                    .then(|| node.pCommandListDebugNameW.to_string().unwrap_or_default()),
                (!node.pCommandListDebugNameA.is_null()).then(|| {
                    std::ffi::CStr::from_ptr(node.pCommandListDebugNameA.cast())
                        .to_string_lossy()
                        .into_owned()
                }),
            )
        };
        let (pointers, name) = (identities(&self.list), list_name(self.id));
        node_is_list(pointer, wide.as_deref(), &pointers, &name)
            || node_is_list(None, ansi.as_deref(), &pointers, &name)
    }

    #[track_caller]
    pub(crate) fn close(&self) {
        #[cfg(feature = "diagnostics")]
        if timing()
            && let Some(host) = host()
        {
            let commands = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len();
            let mut stamps = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
            stamps.reach(&host.device, commands);
            if let Some(end) = end_stamp(commands, stamps.capacity()) {
                stamps.stamp(&host.device, &self.list, end);
            }
            stamps.resolve(&self.list, stamps.written(commands));
            drop(stamps);
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).resolve(&self.list);
        }
        // SAFETY: our list.
        if let Err(e) = unsafe { self.list.Close() } {
            // The commands noted last (`VICTORY_D3D12_DRED=1`): the refused
            // one is among them unless it went unnoted.
            #[cfg(feature = "diagnostics")]
            {
                let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
                let from = notes.len().saturating_sub(LAST_NOTES);
                for (k, (what, _)) in notes.iter().enumerate().skip(from) {
                    tracing::error!(list = self.id, command = k, of = notes.len(), "{what}");
                }
            }
            // Who closed it, and whether a submission was left running
            // meanwhile (`VICTORY_ASYNC`).
            let running = host().map(|h| h.flight.lock().unwrap_or_else(|e| e.into_inner()).busy);
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid                  (list {}, closed at {} on thread {:?}, a submission left running: {running:?})",
                self.id,
                std::panic::Location::caller(),
                std::thread::current().name().unwrap_or("unnamed"),
            ));
        }
    }

    /// Only after the list's last submission finished (every one is waited
    /// for).
    pub(crate) fn reset(&self) {
        *self.deferred() = Deferred::default();
        self.states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.clear_gpu_ops();
        self.pipelines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        #[cfg(feature = "diagnostics")]
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        #[cfg(feature = "diagnostics")]
        self.targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        {
            let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
            (scratch.current, scratch.used) = (0, 0);
        }
        // SAFETY: the list is not executing.
        let reset = unsafe {
            self.allocator
                .Reset()
                .and_then(|()| self.list.Reset(&self.allocator, None))
        };
        if let Err(e) = reset {
            fail(format_args!("a host command list did not reset ({e})"));
        }
    }

    /// Moves a title texture's host copy to `wanted` (a host state) in this
    /// list: the host texture and the state it leaves, if that is a change.
    /// The list's first use of a texture records nothing: its prelude brings
    /// the texture there at submission.
    /// A depth texture with a writable twin (`crate::twin`) has the side
    /// the use needs brought up to date first; unordered access moves the
    /// twin, not the depth texture (nothing returned).
    pub(crate) fn transition(
        &self,
        resource: crate::object::This,
        wanted: u32,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let texture = crate::resource::host_resource(resource)?;
        let copy = crate::resource::host_copy(resource)?;
        if let Some(Some(twin)) = copy.twin.get()
            && crate::twin::route(self, &copy, twin, wanted)
        {
            // The route recorded the twin's barriers and copy on this list.
            self.gpu_op();
            return None;
        }
        let wanted = legal_state(texture, wanted);
        let tracked = self.track(&copy, wanted);
        if tracked.is_some() {
            // The caller records the barrier this asked for.
            self.gpu_op();
        }
        tracked.map(|before| (texture, before))
    }

    /// Stamps the host textures the list holds as used now, at the normal
    /// priority again if they were lowered since it was recorded
    /// (`crate::vram`).
    fn touch_textures(&self) {
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        for (_, _, copy) in states.values() {
            copy.touch();
        }
    }

    /// The list's state for host texture `copy` becomes `wanted` (a legal
    /// one): the state it leaves, if that is a change. Nothing for the
    /// list's first use (its prelude moves the texture there).
    fn track(
        &self,
        copy: &std::sync::Arc<crate::resource::HostTexture>,
        wanted: u32,
    ) -> Option<u32> {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                copy.note_used();
                v.insert((wanted, wanted, copy.clone()));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                (before != wanted).then_some(before)
            }
        }
    }

    /// [`HostList::transition`] for a host texture of ours (a twin's
    /// plane), without twins: the barrier to record, if one is needed.
    pub(crate) fn move_texture(
        &self,
        copy: &std::sync::Arc<crate::resource::HostTexture>,
        wanted: u32,
    ) -> Option<D3D12_RESOURCE_BARRIER> {
        let wanted = legal_state(copy.texture(), wanted);
        let before = self.track(copy, wanted)?;
        Some(transition(
            copy.texture(),
            D3D12_RESOURCE_STATES(before as i32),
            D3D12_RESOURCE_STATES(wanted as i32),
        ))
    }

    /// A use of the depth texture `depth` (with a twin) needing `side`
    /// (`crate::twin::DEPTH` or `TWIN`): whether a copy must be recorded
    /// now (true: into the depth texture). The list's first use is the
    /// prelude's to prepare.
    pub(crate) fn twin_use(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        side: u8,
        writes: bool,
    ) -> Option<bool> {
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        match twins.entry(std::sync::Arc::as_ptr(depth) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(crate::twin::Use::new(depth, side, writes));
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => o.get_mut().again(side, writes),
        }
    }

    /// A copy of ours replaced the compute root signature and pipeline.
    pub(crate) fn need_rebind(&self) {
        self.rebind.store(true, Ordering::Relaxed);
    }

    /// Whether the list's compute root signature and pipeline must be set
    /// again (once).
    pub(crate) fn take_rebind(&self) -> bool {
        self.rebind.swap(false, Ordering::Relaxed)
    }

    /// Marks that the list recorded work the D3D12 queue must run (a draw,
    /// a copy, a clear, a barrier), so its submission cannot be skipped.
    pub(crate) fn gpu_op(&self) {
        self.gpu_ops.store(true, Ordering::Relaxed);
    }

    /// Whether the list recorded work the D3D12 queue must run: a list of
    /// only native-Vulkan ops stays clear.
    pub(crate) fn has_gpu_ops(&self) -> bool {
        self.gpu_ops.load(Ordering::Relaxed)
    }

    /// A reset list records nothing: the marks of what it recorded go.
    pub(crate) fn clear_gpu_ops(&self) {
        self.gpu_ops.store(false, Ordering::Relaxed);
    }

    /// At submission: the list that moves each texture this list uses from
    /// its real state to the one the list starts with; the textures' real
    /// states become those the list ends with.
    fn prelude(&self) -> Option<ID3D12CommandList> {
        // Depth textures and their twins first, from their real states and
        // back: the side each first use needs, made newer.
        let twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let copies = crate::twin::at_submission(twins.values());
        drop(twins);
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = states
            .values()
            .filter_map(|(first, last, copy)| {
                let real = copy.state.swap(*last, Ordering::Relaxed);
                (real != *first).then(|| {
                    transition(
                        copy.texture(),
                        D3D12_RESOURCE_STATES(real as i32),
                        D3D12_RESOURCE_STATES(*first as i32),
                    )
                })
            })
            .collect();
        if barriers.is_empty() && copies.is_empty() {
            return None;
        }
        let (allocator, list) = &self.prelude;
        // SAFETY: the prelude is not executing (every submission is waited
        // for); the textures are live.
        let recorded = unsafe {
            allocator.Reset().and_then(|()| {
                list.Reset(allocator, None)?;
                for (depth, to_depth) in &copies {
                    let Some(Some(twin)) = depth.twin.get() else {
                        continue;
                    };
                    // From each texture's real state to the copy's and back.
                    let mut back = Vec::new();
                    twin.copy(list, depth, *to_depth, &mut |t, wanted| {
                        let real = t.state.load(Ordering::Relaxed);
                        let wanted = legal_state(t.texture(), wanted);
                        (real != wanted).then(|| {
                            back.push(transition(
                                t.texture(),
                                D3D12_RESOURCE_STATES(wanted as i32),
                                D3D12_RESOURCE_STATES(real as i32),
                            ));
                            transition(
                                t.texture(),
                                D3D12_RESOURCE_STATES(real as i32),
                                D3D12_RESOURCE_STATES(wanted as i32),
                            )
                        })
                    });
                    if !back.is_empty() {
                        list.ResourceBarrier(&back);
                    }
                }
                if !barriers.is_empty() {
                    list.ResourceBarrier(&barriers);
                }
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!("a host state prelude did not record ({e})"));
        }
        list.cast().ok()
    }

    /// Notes what the command about to be recorded does, as a marker
    /// command whose text the list keeps (diagnostics, with device-removed
    /// data on): the report pairs the breadcrumbs' marker commands with the
    /// texts in order and names the commands a fault stopped among.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
        self.note(what, None);
    }

    /// As [`HostList::note_op`], for a copy that reads the host GPU range
    /// `(address, bytes)`: the report places the faulting address in it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
        self.note(what, Some(range));
    }

    /// A marker right before an emulated mesh pass's dispatch or draw
    /// ([`crate::mesh`]): without it a hang or a time there names only the
    /// barrier before, not which pass or whose.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_mesh_work(&self, what: &str) {
        self.note(
            || {
                let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
                mesh_work_text(notes.iter().rev().map(|(n, _)| n.as_str()), what)
            },
            None,
        );
    }

    /// An unordered access barrier on every resource, for the title's
    /// barrier or sync `what`: shader writes recorded before it finish
    /// before later work reads or writes. Within one host list, dispatches
    /// and draws may otherwise overlap.
    pub(crate) fn order_shader_writes(&self, what: &'static str) {
        let barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            ..Default::default()
        };
        self.gpu_op();
        #[cfg(feature = "diagnostics")]
        self.note_barrier(what);
        #[cfg(not(feature = "diagnostics"))]
        let _ = what;
        #[cfg(test)]
        {
            self.deferred().write_orders += 1;
        }
        // SAFETY: an open list; no resource named.
        unsafe { self.list.ResourceBarrier(&[barrier]) };
    }

    /// Tests: barriers [`HostList::order_shader_writes`] recorded since the
    /// reset.
    #[cfg(test)]
    pub(crate) fn write_orders(&self) -> u32 {
        self.deferred().write_orders
    }

    /// A marker right before a title barrier, only with `VICTORY_GPU_TIMING`:
    /// a barrier waits for the work before it, and without its own stamp
    /// that wait is charged to the command before it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_barrier(&self, what: &'static str) {
        if timing() {
            self.note(|| what.to_owned(), None);
        }
    }

    #[cfg(feature = "diagnostics")]
    fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
        if dred_on() || notes_without_markers() {
            let at = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len();
            let what = what();
            // A command `VICTORY_PROBE_STATS` names waits as under serial
            // timing: its time is its own, the others' as without the probe.
            let probed = stats_probe().is_some_and(|p| what.contains(p));
            if timing()
                && let Some(host) = host()
            {
                // A stamp does not wait for the work before it: commands
                // with no barrier between them run together, and the next
                // one past a barrier takes their tail. Serial timing makes
                // every stamp wait (the frame slows, each command's time is
                // its own).
                // SAFETY: the list's own type.
                if (serial_timing() || probed) && matches!(unsafe { self.list.GetType() }, D3D12_COMMAND_LIST_TYPE_DIRECT | D3D12_COMMAND_LIST_TYPE_COMPUTE) {
                    let all = D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
                        },
                    };
                    // SAFETY: an open list; a UAV barrier of every resource.
                    unsafe { self.list.ResourceBarrier(&[all]) };
                }
                self.stamps.lock().unwrap_or_else(|e| e.into_inner()).stamp(
                    &host.device,
                    &self.list,
                    at,
                );
            }
            if timing()
                && stats_probe().is_some()
                && let Some(host) = host()
                // SAFETY: the list's own type.
                && unsafe { self.list.GetType() } == D3D12_COMMAND_LIST_TYPE_DIRECT
            {
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).note(&host.device, &self.list, probed);
            }
            traced(&what);
            let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
            const UNICODE: u32 = 0;
            if dred_on() {
                // SAFETY: an open list; the marker is copied when recorded.
                unsafe {
                    self.list
                        .SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
                };
            }
            self.notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((what, range));
        }
    }

    /// Notes a texture the list renders to or writes, in a listed frame.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_target(&self, resource: usize, by: &str) {
        let mut targets = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        if !targets.iter().any(|t| t.0 == resource) {
            targets.push((resource, by.to_owned()));
        }
    }

    /// Notes a pipeline the list binds.
    pub(crate) fn used_pipeline(&self, name: &str) {
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if !pipelines.contains(name) {
            pipelines.insert(name.to_owned());
        }
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies `len` bytes from `src` to `dst` when the list is submitted.
    pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize) {
        let mut deferred = self.deferred();
        deferred
            .copies
            .push(Step::Copy(dst as usize, src as usize, len));
        deferred.refreshed.clear();
    }

    /// Copies `len` bytes of title memory at `src` into the list's upload
    /// memory at `dst` when the list is submitted.
    pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize) {
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src as usize, len));
    }

    /// The list uses `[address, address + len)` of a copy the GPU uses in
    /// place: held until the reset.
    pub(crate) fn keep_in_place(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: u64,
        len: u64,
    ) {
        self.deferred()
            .in_place
            .entry(std::sync::Arc::as_ptr(shadow) as usize)
            .or_insert_with(|| (shadow.clone(), Default::default()))
            .1
            .insert((address, len));
    }

    /// The list's shaders write `[address, address + len)` of a copy the
    /// GPU uses in place ([`HostList::keep_in_place`] too).
    pub(crate) fn keep_in_place_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: u64,
        len: u64,
    ) {
        self.keep_in_place(shadow, address, len);
        let range = (address, len.min(shadow.left(address)));
        let mut deferred = self.deferred();
        deferred.in_place_written.insert(range);
        #[cfg(feature = "diagnostics")]
        if let Some(who) = deferred.writer.clone() {
            let writers = deferred.in_place_writers.entry(range).or_default();
            if writers.len() < 4 && !writers.contains(&who) {
                writers.push(who);
            }
        }
    }

    /// Diagnostics (`VICTORY_PROBE_EMPTY_BOUNDS`): the draw or dispatch
    /// whose views are bound next, named where empty bounds appear in a
    /// range it declared written in place.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_writer(&self, who: impl FnOnce() -> String) {
        if crate::trail::probe_empty_bounds() {
            self.deferred().writer = Some(who().into());
        }
    }

    /// Diagnostics: the list waits for a memory value here (not honoured).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_memory_wait(&self, address: u64, comparison: u32, reference: u64, bytes: usize) {
        self.deferred().memory_waits.push((address, comparison, reference, bytes));
    }

    /// Diagnostics: who declared in-place range `range` written.
    #[cfg(feature = "diagnostics")]
    fn in_place_writers(&self, range: (u64, u64)) -> Vec<std::sync::Arc<str>> {
        self.deferred()
            .in_place_writers
            .get(&range)
            .cloned()
            .unwrap_or_default()
    }

    /// Tests: the list's shaders write `[address, address + len)` in place,
    /// as [`HostList::keep_in_place_write`] declares, without a copy.
    #[cfg(test)]
    pub(crate) fn declare_in_place_write(&self, address: u64, len: u64) {
        self.deferred().in_place_written.insert((address, len));
    }

    /// Brings `[address, address + len)` of a buffer's host copy up to date
    /// when the list is submitted (once per range until a title copy
    /// intervenes), keeping the copy alive until the list is reset.
    pub(crate) fn defer_refresh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let mut deferred = self.deferred();
        let key = (std::sync::Arc::as_ptr(shadow) as usize, address, len);
        if deferred.refreshed.insert(key) {
            deferred
                .copies
                .push(Step::Refresh(shadow.clone(), address, len));
        }
    }

    /// Shaders of the list write `[address, address + len)` of a buffer's
    /// host copy: copied back into title memory once the list has run
    /// (`marked`: the pages they mark).
    pub(crate) fn defer_gpu_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
        marked: bool,
    ) {
        self.deferred()
            .copies
            .push(Step::GpuWrite(shadow.clone(), address, len, marked));
    }

    /// Shaders of the list take views from the heap itself
    /// (`crate::bindless`): what the heap's views reach is brought up to
    /// date at submission (once until a title copy intervenes).
    pub(crate) fn defer_heap(&self, viewed: &std::sync::Arc<crate::bindless::Viewed>) {
        let mut deferred = self.deferred();
        let key = (std::sync::Arc::as_ptr(viewed) as usize, usize::MAX, 0);
        if deferred.refreshed.insert(key) {
            deferred.copies.push(Step::Heap(viewed.clone()));
        }
    }

    /// Shaders of the list read title memory through the page table of
    /// view heap `heap` (`crate::memory::prepare` at submission).
    pub(crate) fn defer_memory(&self, heap: usize) {
        self.deferred().copies.push(Step::Memory(heap));
    }

    /// After the list has run, before its writes go back: `check` says
    /// whether its shaders read title memory with no copy.
    pub(crate) fn defer_missed(&self, check: impl Fn() -> bool + Send + 'static) {
        self.deferred().missed.push(Box::new(check));
    }

    /// The list's shaders mark `bits`: after each submission of the list
    /// its marks are in `bits.data` (before `defer_missed` and
    /// `defer_after` work) and the bitmap is zeroed.
    pub(crate) fn read_marks(&self, bits: &MarkBits) {
        let mut deferred = self.deferred();
        if !deferred
            .marks
            .iter()
            .any(|m| m.gpu.as_raw() == bits.gpu.as_raw())
        {
            deferred.marks.push(bits.clone());
        }
    }

    /// Runs `work` once the list has run (each submission), before its
    /// bottom-of-pipe writes.
    pub(crate) fn defer_after(&self, work: impl Fn() + Send + 'static) {
        self.deferred().after.push(Box::new(work));
    }

    /// Stores `what` (`bytes` of it) at `dst` once the list has run.
    pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
        self.deferred().writes.push((dst as usize, what, bytes));
    }

    /// Runs `work`, a copy of what the list read back into title memory, once
    /// the list has run and before its bottom-of-pipe writes.
    pub(crate) fn defer_read_back(&self, work: impl Fn() + Send + 'static) {
        self.deferred().read_back.push(Box::new(work));
    }

    /// A mapped upload buffer of `size` bytes, alive until the list is
    /// reset.
    ///
    /// shortcut: one buffer per copy; pool them once uploads are frequent.
    pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let (buffer, data) = host.upload_buffer(size)?;
        name(&buffer, || format!("list upload {size:#x}"));
        self.deferred().uploads.push(buffer.clone());
        Some((buffer, data))
    }

    /// `len` bytes of upload memory (256-byte aligned) until the list is
    /// reset: the host GPU address and the CPU pointer.
    pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
        let host = host()?;
        let mut s = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        let len = len.max(1).checked_next_multiple_of(256)?;
        if len > SCRATCH_CHUNK {
            let (buffer, data) = host.upload_buffer(len)?;
            name(&buffer, || format!("list scratch {len:#x}"));
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            self.deferred().uploads.push(buffer);
            return Some((gpu, data));
        }
        while let Some(chunk) = s.chunks.get(s.current) {
            if len <= chunk.capacity - s.used {
                break;
            }
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let next = s
                .chunks
                .last()
                .map_or(FIRST_SCRATCH_CHUNK, |c| 2 * c.capacity);
            let capacity = len
                .next_multiple_of(FIRST_SCRATCH_CHUNK)
                .max(next)
                .min(SCRATCH_CHUNK);
            let (buffer, data) = host.upload_buffer(capacity)?;
            name(&buffer, || format!("list scratch {capacity:#x}"));
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            #[cfg(feature = "diagnostics")]
            tracing::debug!(target: "victory_gpu::scratch", list = ?std::ptr::from_ref(self),
                chunk = s.current, requested = len, capacity, "allocated list scratch");
            s.chunks.push(ScratchChunk {
                _buffer: buffer,
                mapped: data as usize,
                gpu,
                capacity,
            });
            s.used = 0;
        }
        let chunk = &s.chunks[s.current];
        let at = s.used;
        let result = (chunk.gpu + at, (chunk.mapped + at as usize) as *mut u8);
        s.used += len;
        Some(result)
    }

    /// The host address of the list's indirect-work budget, zeroed at each
    /// submission of the list from the first use after a reset on.
    /// Its shaders write memory through a view heap's views, which no
    /// range declares (`crate::overlap`).
    pub(crate) fn note_view_writes(&self) {
        self.deferred().view_writes = true;
    }

    /// Its shaders write memory through the page table, which no range
    /// declares (`crate::overlap`).
    pub(crate) fn note_table_writes(&self) {
        self.deferred().table_writes = true;
    }

    pub(crate) fn budget(&self) -> Option<u64> {
        let (buffer, data) = self
            .budget
            .get_or_init(|| {
                let (b, d) = host()?.shared_buffer(256)?;
                Some((b, d as usize))
            })
            .as_ref()?;
        let mut deferred = self.deferred();
        if !deferred.budget_zeroed {
            deferred.budget_zeroed = true;
            let at = *data;
            // SAFETY: the list's own mapped word, written before it runs.
            deferred.copies.push(Step::Host(Box::new(move || unsafe {
                (at as *mut u32).write_volatile(0)
            })));
            // `defer_after` takes the lock again.
            #[cfg(feature = "diagnostics")]
            {
                drop(deferred);
                // SAFETY: the same word, read once the list has run; the
                // list keeps the buffer.
                self.defer_after(move || crate::indirect::note_spent(unsafe { (at as *const u32).read_volatile() }));
            }
        }
        // SAFETY: a live buffer.
        Some(unsafe { buffer.GetGPUVirtualAddress() })
    }

    /// Keeps `object` alive until the list is reset.
    pub(crate) fn keep(&self, object: &impl Interface) {
        if let Ok(object) = object.cast::<windows::core::IUnknown>() {
            self.deferred().kept.push(object);
        }
    }

    pub(crate) fn keep_pooled(&self, buffer: crate::detile::Pooled) {
        self.deferred().pooled.push(buffer);
    }

    pub(crate) fn with_detile_arena<R>(&self, f: impl FnOnce(&mut crate::detile::Arena) -> R) -> R {
        f(&mut self.deferred().detile_arena)
    }

    /// Whether this is the first time since the reset that the list asks
    /// about `key` (a texture to bring up to date).
    pub(crate) fn first_use(&self, key: usize) -> bool {
        self.deferred().textures.insert(key)
    }

    /// Runs `work` when the list is submitted, in order with its copies;
    /// `work` writes only host memory.
    pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work)));
    }

    /// Brings a texture's staging buffer up to date when the list is
    /// submitted, keeping it alive until the list is reset.
    pub(crate) fn defer_texture(
        &self,
        staging: std::sync::Arc<crate::texture::Staging>,
        resource: usize,
    ) {
        self.deferred()
            .copies
            .push(Step::Texture(staging, resource));
    }

    /// Runs the list's submission-time steps; refreshes go into `batch`
    /// (the title's big buffers, a 174 MB one among them, are read by most
    /// lists of a submission, through many ranges).
    fn run_deferred(&self, batch: &mut Batch) {
        #[cfg(feature = "diagnostics")]
        use crate::copystat::{C, add};
        // A list recorded before a remap holds in-place copies let go
        // (`crate::shadow::let_go`; `crate::inplace::lend` gives it the new
        // pages): how often.
        #[cfg(feature = "diagnostics")]
        {
            let stale = self
                .deferred()
                .in_place
                .values()
                .filter(|(s, _)| s.is_let_go())
                .count();
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if stale > 0 && SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
                tracing::info!(
                    stale,
                    "a list submitted holds in-place copies let go since it was recorded"
                );
            }
        }
        for step in &self.deferred().copies {
            let started = std::time::Instant::now();
            #[cfg(feature = "diagnostics")]
            let _timed = crate::watch::Timed::since(
                started,
                match step {
                    Step::Refresh(..) => C::StepRefreshUs,
                    Step::Copy(..) | Step::Fill(..) => C::StepCopyUs,
                    Step::Host(_) => C::StepWorkUs,
                    Step::GpuWrite(..) => C::StepGpuWriteUs,
                    Step::Texture(..) => C::StepTextureUs,
                    Step::Heap(_) => C::StepHeapUs,
                    Step::Memory(_) => C::StepMemoryUs,
                },
            );
            let copied = match step {
                &Step::Copy(dst, src, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Copies, 1);
                        add(C::CopyBytes, len as u64);
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        use crate::overlapprobe::{Hit, touch};
                        touch(Hit::Copy, dst, dst + len);
                        touch(Hit::Copy, src, src + len);
                    }
                    crate::overlap::pages(crate::overlap::Reason::Copy, dst, dst + len);
                    crate::overlap::pages(crate::overlap::Reason::Copy, src, src + len);
                    batch.title_written();
                    copy_mapped(dst as *mut u8, src as *const u8, len, true);
                    len
                }
                &Step::Fill(dst, src, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Copies, 1);
                        add(C::CopyBytes, len as u64);
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::overlapprobe::touch(crate::overlapprobe::Hit::Copy, src, src + len);
                    crate::overlap::pages(crate::overlap::Reason::Copy, src, src + len);
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                    len
                }
                Step::Refresh(shadow, address, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Refreshes, 1);
                        add(C::RefreshBytes, *len as u64);
                    }
                    batch.add(shadow, *address, *len);
                    continue;
                }
                Step::Host(work) => {
                    work();
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, started.elapsed().as_micros() as u64);
                    }
                    continue;
                }
                Step::GpuWrite(shadow, address, len, marked) => {
                    // The shaders start from the title's data, which a
                    // snapshot must hold (marked ranges keep none).
                    if !marked {
                        batch.flush();
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::overlapprobe::touch(crate::overlapprobe::Hit::Snapshot, *address, address + len);
                    crate::overlap::snapshot(*address, address + len);
                    shadow.writing(*address, *len, *marked);
                    continue;
                }
                Step::Texture(staging, resource) => {
                    if batch.texture_due(staging) {
                        if staging.on_gpu() {
                            batch.convert.push((staging.clone(), *resource));
                        } else {
                            staging.refresh();
                        }
                    }
                    continue;
                }
                Step::Heap(viewed) => {
                    crate::bindless::refresh(viewed, |s, a, l| batch.add(s, a, l));
                    continue;
                }
                &Step::Memory(heap) => {
                    crate::memory::prepare(heap, |s, a, l| batch.add(s, a, l));
                    continue;
                }
            };
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
        }
    }
}

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
///
/// A copy's range brought up to date is not copied again in the submission
/// until a step writes title memory: every list of a world submission using
/// title memory asks for every copy whole. What the title's threads write
/// meanwhile is for later submissions (on the console it would race the
/// GPU).
#[derive(Default)]
struct Batch {
    refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy's refresh is in `refreshes`, by copy (keys are
    /// addresses: a fast hasher, ~400,000 adds a world frame).
    pending: victory_core::hash::FxMap<usize, usize>,
    /// The range of each copy brought up to date since the last title
    /// write, by copy (held, so that its address names no other).
    current: victory_core::hash::FxMap<usize, (std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Staging buffers (by address) refreshed since the last title write.
    textures: std::collections::HashSet<usize>,
    /// Textures the GPU detiles, with their title textures: recorded into
    /// one list that runs before the submission's.
    convert: Vec<(std::sync::Arc<crate::texture::Staging>, usize)>,
}

impl Batch {
    fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let (key, end) = (std::sync::Arc::as_ptr(shadow) as usize, address + len);
        if self
            .current
            .get(&key)
            .is_some_and(|&(_, a, b)| a <= address && end <= b)
        {
            return;
        }
        match self.pending.get(&key) {
            Some(&i) => {
                let (_, from, to) = &mut self.refreshes[i];
                (*from, *to) = ((*from).min(address), (*to).max(end));
            }
            None => {
                self.pending.insert(key, self.refreshes.len());
                self.refreshes.push((shadow.clone(), address, end));
            }
        }
    }

    /// Whether `staging` is still to be refreshed in this submission (and
    /// notes it refreshed).
    fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
        self.textures
            .insert(std::sync::Arc::as_ptr(staging) as *const () as usize)
    }

    /// Before a step that writes title memory: pending refreshes are done
    /// first, and textures are checked again after it.
    fn title_written(&mut self) {
        self.flush();
        self.textures.clear();
        self.current.clear();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BatchInvalidations, 1);
    }

    /// Does the refreshes; returns the bytes copied.
    fn flush(&mut self) -> usize {
        #[cfg(feature = "diagnostics")]
        let _timed = crate::watch::Timed::new(crate::copystat::C::FlushUs);
        self.pending.clear();
        #[cfg(feature = "diagnostics")]
        if !self.refreshes.is_empty() {
            crate::copystat::add(crate::copystat::C::BatchFlushes, 1);
        }
        // Most refreshes find nothing: each of a world submission's
        // thousands of heap-read copies is checked, over 100,000 checks a
        // frame, and the full path's locks and timers cost far more than
        // the check. The rest are done as one step (`Shadow::update_many`).
        let stale: Vec<(&std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = self
            .refreshes
            .iter()
            .filter(|(shadow, from, to)| shadow.stale(*from, to - from))
            .map(|(shadow, from, to)| (shadow, *from, to - from))
            .collect();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(
            crate::copystat::C::CleanSkips,
            (self.refreshes.len() - stale.len()) as u64,
        );
        let mut total = 0;
        if !stale.is_empty() {
            let started = std::time::Instant::now();
            let copied = crate::shadow::Shadow::update_many(&stale);
            let took = started.elapsed();
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::Updates, stale.len() as u64);
                add(C::UpdateNs, took.as_nanos() as u64);
            }
            total = copied.iter().sum();
            PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
            PREPARING[1].fetch_add(total as u64, Ordering::Relaxed);
        }
        drop(stale);
        for (shadow, from, to) in self.refreshes.drain(..) {
            // Kept: the union with what was current if they touch, else
            // the larger.
            let key = std::sync::Arc::as_ptr(&shadow) as usize;
            let (_, a, b) = self.current.entry(key).or_insert((shadow, from, to));
            if from <= *b && *a <= to {
                (*a, *b) = ((*a).min(from), (*b).max(to));
            } else if to - from > *b - *a {
                (*a, *b) = (from, to);
            }
        }
        total
    }
}

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped takes nothing from its
/// first unmapped page on.
///
/// The copy ([`read`]) reports an unmapped page of the source, or of the
/// destination it writes, instead of faulting. Asking `VirtualQuery` first cost about 2 ms per copy in the
/// title's big pools (it walks the page tables to the region's end), which
/// made copies run at 100-200 MB/s; a title destination is asked only once
/// its copy has failed (asked before each, the world's 80 copies per frame
/// cost 60 ms).
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return;
        }
        2 => return,
        _ => {}
    }
    if len == 0 {
        return;
    }
    // The kernel writes the destination: it must not be guarded meanwhile.
    let _writing = title_dst.then(|| crate::watch::gpu_writing(dst as usize, len));
    #[cfg(feature = "diagnostics")]
    if title_dst {
        crate::trail::wrote(dst as usize, len, "copied by a title list", None);
    }
    #[cfg(feature = "diagnostics")]
    let moving = crate::watch::Timed::new(crate::copystat::C::MoveUs);
    // Video memory the title's pools show: mapped while shown, read
    // uncached, so with streaming loads (11 -> 14 MB/s in
    // `streaming_reads_of_video_memory_are_faster` on the laptop).
    if !title_dst && crate::um::title::on_card_any(src as usize, len) {
        if len >= crate::pull::LEAST
            && let Some(host) = host()
            // SAFETY: the caller guarantees `dst` is writable for `len` bytes.
            && unsafe { crate::pull::read(host, src as usize, dst, len) }
        {
            return;
        }
        if crate::um::title::on_card_covers(src as usize, len) {
            // SAFETY: the pool's shown range holds `[src, src + len)`; the
            // caller's destination is `len` bytes it may write.
            unsafe { crate::um::title::read_streaming(dst, src, len) };
            return;
        }
        crate::um::residency::read_through(src as usize, len);
    }
    let whole = read(src, dst, len);
    #[cfg(feature = "diagnostics")]
    drop(moving);
    if whole {
        return;
    }
    // The copy stopped at an unmapped page. One of a title destination ends
    // it: the retries below write the destination themselves (zeros for
    // what cannot be read), and would fault there.
    if title_dst && !crate::texture::committed(dst, len) {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    COPY_PATH.set(2);
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read. A piece that fails is
    // asked of first: memory not committed from there reads as zeros to
    // its end without a fault per page (each a trip through the exception
    // handlers, 10 MB/s in the world's streamed textures).
    let end = src as usize + len;
    let mut at = src as usize;
    while at < end {
        let next = ((at / (64 << 10) + 1) * (64 << 10)).min(end);
        let to = dst.wrapping_add(at - src as usize);
        if read(at as *const u8, to, next - at) {
            at = next;
            continue;
        }
        if let Some(hole) = uncommitted_to(at, end) {
            #[cfg(feature = "diagnostics")]
            {
                crate::copystat::add(crate::copystat::C::Unmapped, (hole - at) as u64);
                HOLES.with(|h| {
                    h[0].set(h[0].get() + (hole - at) as u64);
                    h[1].set(h[1].get() + 1);
                });
            }
            // SAFETY: inside the destination, which is mapped.
            unsafe { to.write_bytes(0, hole - at) };
            at = hole;
            continue;
        }
        #[cfg(feature = "diagnostics")]
        HOLES.with(|h| h[1].set(h[1].get() + 1));
        for_pieces(at, next - at, 4 << 10, |at, n| {
            let to = dst.wrapping_add(at - src as usize);
            if !read(at as *const u8, to, n) {
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                // SAFETY: inside the destination, which is mapped.
                unsafe { to.write_bytes(0, n) };
            }
        });
        at = next;
    }
}

/// Where the memory not committed at `at` ends, at most `end`: none if
/// `at` is committed, or a page disk loads left without bytes lies in it
/// (read from its load, `watch::read_lazy`).
fn uncommitted_to(at: usize, end: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    if n == 0 || info.State == MEM_COMMIT {
        return None;
    }
    let to = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end);
    (to > at && !crate::watch::lazy_within(at, to - at)).then_some(to)
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    read(src, dst.as_mut_ptr(), dst.len())
}

/// Copies `len` bytes from `src` to `dst`: false if a source page is not
/// readable or a destination page not writable (the bytes before that page
/// may have been copied). Pages disk loads left without bytes are read from
/// their loads (`crate::lazy`). By [`crate::safecopy`], which fails where
/// the kernel's copy (`ReadProcessMemory`, which locks the pages it
/// copies) does, without the kernel's cost, unless `VICTORY_SAFE_COPY=0`.
fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    let copied = if crate::safecopy::on() {
        // SAFETY: the caller's destination is `len` bytes it may write; a
        // page of either side that faults fails the copy.
        unsafe { crate::safecopy::copy(dst, src, len) }
    } else {
        read_kernel(src, dst, len)
    };
    copied || {
        #[cfg(feature = "diagnostics")]
        let _timed = crate::watch::Timed::new(crate::copystat::C::LazyReadUs);
        #[cfg(feature = "diagnostics")]
        COPY_PATH.set(COPY_PATH.get().max(1));
        crate::watch::read_lazy(src as usize, dst, len)
    }
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// The slowest way [`copy_mapped`] went on this thread since
    /// [`take_copy_path`]: 0 one copy, 1 through `watch::read_lazy`, 2 in
    /// pieces after a failure (diagnostics).
    static COPY_PATH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    /// Bytes [`copy_mapped`] zeroed as not committed without trying them,
    /// and the pieces it asked `VirtualQuery` of, since [`take_holes`].
    static HOLES: [std::cell::Cell<u64>; 2] = const { [const { std::cell::Cell::new(0) }; 2] };
}

/// `HOLES` on this thread since the last call, and starts over
/// (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn take_holes() -> [u64; 2] {
    HOLES.with(|h| h.each_ref().map(|c| c.replace(0)))
}

/// The slowest way copies went on this thread since the last call, and
/// starts over (diagnostics, see `COPY_PATH`).
#[cfg(feature = "diagnostics")]
pub(crate) fn take_copy_path() -> u8 {
    COPY_PATH.replace(0)
}

/// [`read`] of memory alone.
pub(crate) fn read_kernel(src: *const u8, dst: *mut u8, len: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut done = 0;
    // SAFETY: the destination is `len` bytes the caller may write, host
    // memory or title memory; the kernel checks both ranges, and a page it
    // cannot read or write fails the call instead of faulting.
    unsafe { ReadProcessMemory(GetCurrentProcess(), src.cast(), dst.cast(), len, &mut done) != 0 }
}

/// Copies host memory into title memory after a submission (what shaders
/// wrote), leaving pages that are not mapped alone.
///
/// Through [`read`]: the kernel refuses an unmapped destination page as it
/// does a source page. `WriteProcessMemory` makes the same copy, but asks
/// for the destination's region first, at `VirtualQuery`'s cost (see
/// [`copy_mapped`]): 0.35 ms for each piece of the world's copy-back, 39 ms
/// per frame.
pub(crate) fn write_mapped(dst: *mut u8, src: *const u8, len: usize) {
    let write = |at: usize, n: usize| read(src.wrapping_add(at - dst as usize), at as *mut u8, n);
    if len == 0 || write(dst as usize, len) {
        return;
    }
    for_pieces(dst as usize, len, 64 << 10, |at, n| {
        if !write(at, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                write(at, n);
            });
        }
    });
}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

#[cfg(test)]
mod title_copies {
    use super::{copy_mapped, write_mapped};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        VirtualAlloc, VirtualFree, VirtualProtect,
    };

    const BLOCK: usize = 64 << 10;

    /// Three reserved blocks, the first and the last committed and filled
    /// with `fill`: title memory with an unmapped block in it.
    fn holed(fill: u8) -> *mut u8 {
        // SAFETY: a fresh reservation; the committed blocks are ours to fill.
        unsafe {
            let base =
                VirtualAlloc(std::ptr::null(), 3 * BLOCK, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            for block in [0, 2] {
                let at = base.add(block * BLOCK);
                assert!(!VirtualAlloc(at.cast(), BLOCK, MEM_COMMIT, PAGE_READWRITE).is_null());
                at.write_bytes(fill, BLOCK);
            }
            base
        }
    }

    fn block<'a>(base: *const u8, n: usize) -> &'a [u8] {
        // SAFETY: tests ask for committed blocks only.
        unsafe { std::slice::from_raw_parts(base.add(n * BLOCK), BLOCK) }
    }

    fn release(base: *mut u8) {
        // SAFETY: a reservation of `holed`.
        assert_ne!(unsafe { VirtualFree(base.cast(), 0, MEM_RELEASE) }, 0);
    }

    fn pattern() -> Vec<u8> {
        (0..3 * BLOCK).map(|i| (i % 251) as u8 + 1).collect()
    }

    #[test]
    fn title_copies_reach_mapped_destinations_and_stop_at_unmapped_pages() {
        let from = pattern();
        // All mapped: copied, through a destination that was never asked.
        let to = holed(0xee);
        copy_mapped(to, from.as_ptr(), BLOCK, true);
        assert_eq!(block(to, 0), &from[..BLOCK]);
        release(to);
        // An unmapped block in the destination: nothing faults, and nothing
        // arrives from that block on.
        let to = holed(0xee);
        copy_mapped(to, from.as_ptr(), 3 * BLOCK, true);
        assert!(block(to, 2).iter().all(|&b| b == 0xee));
        release(to);
        // An unmapped block in the source reads as zeros.
        let holes = holed(7);
        let mut to = vec![0xeeu8; 3 * BLOCK];
        copy_mapped(to.as_mut_ptr(), holes, 3 * BLOCK, true);
        assert!(to[..BLOCK].iter().all(|&b| b == 7));
        assert!(to[BLOCK..2 * BLOCK].iter().all(|&b| b == 0));
        assert!(to[2 * BLOCK..].iter().all(|&b| b == 7));
        release(holes);
    }

    #[test]
    fn copies_read_memory_not_committed_as_zeros_to_its_end() {
        use windows_sys::Win32::System::Memory::MEM_DECOMMIT;
        let holes = holed(7);
        // The hole starts 16 KiB into the first block and ends 16 KiB into
        // the last: pieces that fail part way.
        // SAFETY: inside the reservation.
        unsafe {
            let hole = holes.add(BLOCK - (48 << 10));
            assert_ne!(VirtualFree(hole.cast(), 48 << 10, MEM_DECOMMIT), 0);
            assert_ne!(VirtualFree(holes.add(2 * BLOCK).cast(), 16 << 10, MEM_DECOMMIT), 0);
        }
        let mut to = vec![0xeeu8; 3 * BLOCK];
        copy_mapped(to.as_mut_ptr(), holes, 3 * BLOCK, false);
        let (hole, back) = (BLOCK - (48 << 10), 2 * BLOCK + (16 << 10));
        assert!(to[..hole].iter().all(|&b| b == 7));
        assert!(to[hole..back].iter().all(|&b| b == 0));
        assert!(to[back..].iter().all(|&b| b == 7));
        release(holes);
    }

    #[test]
    fn copy_back_writes_mapped_pages_only() {
        let from = pattern();
        let to = holed(0xee);
        write_mapped(to, from.as_ptr(), 3 * BLOCK);
        assert_eq!(block(to, 0), &from[..BLOCK]);
        assert_eq!(block(to, 2), &from[2 * BLOCK..]);
        release(to);
        // Neither aligned nor whole: the bytes around the range stay.
        let to = holed(0xee);
        // SAFETY: inside the first block.
        write_mapped(unsafe { to.add(100) }, from.as_ptr(), BLOCK - 300);
        let first = block(to, 0);
        assert_eq!(first[100..BLOCK - 200], from[..BLOCK - 300]);
        let around = first[..100].iter().chain(&first[BLOCK - 200..]);
        assert!(around.into_iter().all(|&b| b == 0xee));
        // A page that is mapped but not writable is not written either
        // (guarded title blocks are opened before they are copied back).
        let mut old = 0;
        // SAFETY: a committed block of ours.
        let protected =
            unsafe { VirtualProtect(to.add(2 * BLOCK).cast(), BLOCK, PAGE_READONLY, &mut old) };
        assert_ne!(protected, 0);
        // SAFETY: the third block.
        write_mapped(unsafe { to.add(2 * BLOCK) }, from.as_ptr(), BLOCK);
        assert!(block(to, 2).iter().all(|&b| b == 0xee));
        release(to);
    }
}

impl Host {
    /// A buffer in the upload heap, mapped for writing.
    /// A GPU-only buffer of `size` bytes in the copy-destination state.
    pub(crate) fn default_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        self.video_buffer(size, D3D12_RESOURCE_FLAG_NONE)
    }

    /// A buffer in video memory that shaders write.
    pub(crate) fn unordered_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        self.video_buffer(size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)
    }

    fn video_buffer(&self, size: u64, flags: D3D12_RESOURCE_FLAGS) -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        let made = crate::ledger::probe(|| unsafe {
            self.device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut buffer,
            )
        });
        made.ok().and(buffer)
    }

    #[cfg_attr(feature = "diagnostics", track_caller)]
    pub(crate) fn upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of an upload buffer.
        let made = crate::ledger::probe(|| unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        });
        match made {
            Ok(()) => {
                #[cfg(feature = "diagnostics")]
                crate::ledger::note_cpu_buffer(
                    data as usize,
                    size as usize,
                    std::panic::Location::caller(),
                );
                Some((buffer?, data.cast()))
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no upload buffer");
                None
            }
        }
    }
}

/// The swap chain formats a presented texture can be copied into: its own
/// family's.
pub(crate) fn swap_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format.0 {
        27..=32 => DXGI_FORMAT_R8G8B8A8_UNORM,
        87 | 90 | 91 => DXGI_FORMAT_B8G8R8A8_UNORM,
        23..=25 => DXGI_FORMAT_R10G10B10A2_UNORM,
        9..=14 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => return None,
    })
}

const BUFFERS: u32 = 2;

#[derive(Default)]
struct Presentation {
    presenter: Option<Presenter>,
    retry: SwapChainRetry,
}

#[derive(Default)]
struct SwapChainRetry {
    next_attempt: Option<Instant>,
}

impl SwapChainRetry {
    /// A desktop can become presentable again. Keep retrying while limiting
    /// the DXGI calls and warnings during the outage.
    fn attempt<T, E>(
        &mut self,
        now: Instant,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        if self.next_attempt.is_some_and(|next| now < next) {
            return None;
        }
        let result = operation();
        self.next_attempt = result.is_err().then(|| now + Duration::from_secs(1));
        Some(result)
    }
}

struct Presenter {
    swap_chain: IDXGISwapChain3,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    copy: HostList,
    /// What several planes are blended into (`crate::planes`), once made.
    blend: Option<crate::planes::Blend>,
    hwnd: HWND,
    meter: Meter,
}

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
struct Meter {
    since: std::time::Instant,
    frames: u32,
    #[cfg(feature = "diagnostics")]
    copy_stats_frames: u64,
    drawn: u64,
    logged: std::time::Instant,
    /// The caption the window had, once read.
    caption: Option<Vec<u16>>,
    /// `VICTORY_ALTERNATE` ([`crate::switch::alternated`]).
    alternate: Alternate,
}

/// Draws of the world's first frame (as `VICTORY_CAPTURE_WORLD` counts).
const WORLD_DRAWS: u64 = 500;

/// Each measured frame of an alternating run in the world (from the first
/// frame of [`WORLD_DRAWS`]), by side: ms of the frame, preparing it,
/// waiting for the GPU, copying back.
#[derive(Default)]
struct Alternate {
    frame: u64,
    drawn: u64,
    world: bool,
    last: Option<(std::time::Instant, [u64; 3])>,
    sides: [Vec<[f32; 4]>; 2],
}

impl Alternate {
    /// Counts the frame that ended now and starts the next on its side.
    fn frame(&mut self) {
        if crate::switch::alternated().is_none() {
            return;
        }
        let now = std::time::Instant::now();
        let totals = SUBMISSION_TOTAL_US.each_ref().map(|a| a.load(Ordering::Relaxed));
        if let Some((at, before)) = self.last {
            let (kept, measured) = crate::switch::alternate_side(self.frame);
            // The world's frames alone: menus' (paced) would outnumber them.
            let drawn = crate::draw::drawn();
            self.world |= drawn - self.drawn.min(drawn) >= WORLD_DRAWS;
            self.drawn = drawn;
            if measured && self.world {
                let ms = |us: u64| us as f32 / 1000.0;
                let sample = [
                    now.duration_since(at).as_secs_f32() * 1000.0,
                    ms(totals[0] - before[0]),
                    ms(totals[1] - before[1]),
                    ms(totals[2] - before[2]),
                ];
                self.sides[usize::from(!kept)].push(sample);
            }
            self.frame += 1;
        }
        self.last = Some((now, totals));
        crate::switch::alternate_start(self.frame);
    }

    /// The line of the medians so far, if alternating.
    fn line(&self) -> Option<String> {
        let name = crate::switch::alternated()?;
        let median = |side: &[[f32; 4]], k: usize| {
            let mut v: Vec<f32> = side.iter().map(|s| s[k]).collect();
            v.sort_by(f32::total_cmp);
            v.get(v.len() / 2).copied().unwrap_or(0.0)
        };
        let side = |s: &[[f32; 4]]| {
            format!(
                "{} frames, {:.1} ms/frame ({:.1} preparing, {:.1} on the GPU, {:.1} copying back)",
                s.len(),
                median(s, 0),
                median(s, 1),
                median(s, 2),
                median(s, 3)
            )
        };
        Some(format!("alternating {name} (medians of measured frames): in use {}; out of use {}", side(&self.sides[0]), side(&self.sides[1])))
    }
}

impl Meter {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Meter {
            since: now,
            frames: 0,
            #[cfg(feature = "diagnostics")]
            copy_stats_frames: 0,
            drawn: crate::draw::drawn(),
            logged: now,
            caption: None,
            alternate: Alternate::default(),
        }
    }

    /// Counts a presented frame.
    fn frame(&mut self, hwnd: HWND) {
        #[cfg(feature = "diagnostics")]
        tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
        self.frames += 1;
        self.alternate.frame();
        crate::memory::log_frame();
        // `VICTORY_RECORD_WHEN=refused>=<n>` counts per frame.
        #[cfg(feature = "diagnostics")]
        crate::replay::when::frame();
        #[cfg(feature = "diagnostics")]
        {
            let of = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
            crate::budget::frame([
                of(&SUBMISSION_US[0]),
                of(&SUBMISSION_US[1]),
                of(&PREPARING[0]),
                of(&PREPARING[2]),
                of(&COPY_BACK[0]),
                crate::draw::dispatched(),
            ]);
        }
        #[cfg(feature = "diagnostics")]
        crate::watch::frame_done();
        #[cfg(feature = "diagnostics")]
        {
            self.copy_stats_frames += 1;
        }
        let elapsed = self.since.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
        // Of a frame, ms preparing submissions and ms waiting for the GPU.
        let [cpu, gpu] =
            [0, 1].map(|i| SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
        let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
            let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
            PREPARING[i].swap(0, Ordering::Relaxed) as f64 / scale / frames
        });
        let [back_ms, back_mb] =
            [0, 1].map(|i| COPY_BACK[i].swap(0, Ordering::Relaxed) as f64 / [1e3, 1e6][i] / frames);
        let dropped = crate::draw::take_dropped() as f64 / frames;
        let (looked, reach_ms, upload_ms) = crate::bindless::take_split();
        let indirect = crate::list::take_indirect() as f64 / frames;
        let root_views = crate::draw::take_root_view_slots() as f64 / frames;
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        #[cfg(feature = "diagnostics")]
        let waited = crate::pipeline::take_waited();
        // Drained every window, as `drops` is, so both cover the same frames.
        #[cfg(feature = "diagnostics")]
        let missing = crate::pipeline::indirect_missing_line(frames);
        if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
            self.logged = std::time::Instant::now();
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies {copy_ms:.1} ms \
                 {copy_mb:.1} MB, textures {texture_ms:.1} ms {texture_mb:.1} MB; {gpu:.1} on the \
                 GPU; {back_ms:.1} copying back {back_mb:.1} MB), {draws:.0} draws/frame, \
                 dropped {dropped:.0} without a host pipeline ({making} being made) and \
                 {indirect:.0} indirect; {root_views:.0} root-view slots/frame",
                making = crate::pipeline::making()
            );
            tracing::info!("{}", crate::ledger::line());
            if let Some(line) = self.alternate.line() {
                tracing::info!("{line}");
            }
            #[cfg(feature = "diagnostics")]
            crate::ledger::census_start();
            #[cfg(feature = "diagnostics")]
            {
                crate::wsfaults::start();
                crate::wsfaults::log(frames);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(line) = crate::pipeline::deserialize::probe::line() {
                tracing::info!("{line}");
            }
            let (refused, flat_pipelines, flat_draws) = crate::pipeline::fallback_counts();
            if refused > 0 {
                tracing::info!(
                    "refused pixel programs {refused}: {flat_pipelines} pipelines made and {flat_draws} draws run \n                     with a flat substitute (VICTORY_REFUSED_FALLBACK), still counted as refusals"
                );
            }
            let (textures, bytes, used, shared, saved, replaced) =
                crate::resource::texture_counts();
            let (resident, resident_ms) = crate::resource::resident_counts();
            let (stored, unstored) = crate::store::counts();
            tracing::info!(
                "host textures: {textures} ({:.0} MB made, {:.0} MB not made yet: nothing reached them; {:.0} MB of them used by lists, {:.0} MB resident, {:.1} ms/frame making them so, {:.1} ms/frame making them), \
                 title textures sharing one {shared} (saving {:.0} MB), replacing one {replaced}; \
                 copies between textures of one memory {:.1}/frame, depth twin copies {:.1}/frame; \
                 from the texture store {stored} uploads, {unstored} without an entry since the start",
                bytes as f64 / 1e6,
                crate::resource::planned_bytes() as f64 / 1e6,
                used as f64 / 1e6,
                resident as f64 / 1e6,
                resident_ms / frames,
                crate::resource::making_ms() / frames,
                saved as f64 / 1e6,
                crate::texture::ALIAS_COPIES.swap(0, Ordering::Relaxed) as f64 / frames,
                crate::twin::COPIES.swap(0, Ordering::Relaxed) as f64 / frames,
            );
            tracing::info!(
                "texture uploads not from the store since the start: {}",
                crate::store::unfit_line()
            );
            let (reserved, whole, backed, grown, looks, looks_ms) = crate::tiles::counts();
            tracing::info!(
                "reserved host textures since the start: {reserved} ({whole} MB committed whole, {backed} MB backed when made, {grown} MB more as the title mapped levels; {looks} looks at their levels in {looks_ms} ms)"
            );
            if crate::tiles::pool::on() {
                let (free, made) = crate::tiles::pool::counts();
                let (given, given_mb) = crate::resource::reclaimed();
                tracing::info!(
                    "texture pool: {} MB made, {} MB free; {given} textures gave their tiles back ({given_mb} MB) since the start",
                    made >> 20,
                    free >> 20
                );
            }
            crate::upload::log(frames);
            #[cfg(feature = "diagnostics")]
            crate::texture::log_uploads();
            tracing::info!(
                "heap texture uploads per frame: {:.0} textures looked at, {:.1} ms reaching them, {:.1} ms uploading them",
                looked as f64 / frames,
                reach_ms / frames,
                upload_ms / frames
            );
            #[cfg(feature = "diagnostics")]
            {
                let copy_frames = std::mem::take(&mut self.copy_stats_frames) as f64;
                crate::copystat::log(copy_frames);
                log_by_program(copy_frames);
                crate::bindless::log(copy_frames);
                crate::levels::sample();
                crate::shadow::log_views(copy_frames);
                crate::vramcopy::log(copy_frames);
                crate::fence::waits::log(copy_frames);
                log_landed_waits(copy_frames);
                crate::shadow::loose_use::log();
                crate::memory::miss_probe::log();
                let [refused, compiling, other] =
                    crate::pipeline::drops_by_cause(&drops).map(|n| n as f64 / frames);
                tracing::info!(
                    "dropped by cause: refused {refused:.1}, compiling {compiling:.1}, \
                     other {other:.1} draws/frame"
                );
                tracing::info!(
                    pipelines = waited,
                    "draws dropped as still being made waited for these pipelines"
                );
                for (why, n) in drops.iter().take(40) {
                    tracing::info!(
                        "dropped {:.1}/frame without a host pipeline: {why}",
                        *n as f64 / frames
                    );
                }
                if let Some(line) = missing {
                    tracing::info!("{line}");
                }
            }
        }
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let Some(caption) = &self.caption else { return };
        let text = format!(" | VIctory {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame");
        let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

impl Host {
    /// Tick the native-present FPS/draws meter (logs `{fps} fps ... {draws}
    /// draws/frame` and `dropped by cause:`) without creating a swapchain.
    pub(crate) fn tick_native_meter(&self, hwnd: HWND) {
        let mut m = self.native_meter.lock().unwrap_or_else(|e| e.into_inner());
        m.frame(hwnd);
    }

    /// Shows `planes` (host textures, bottom first, each in its host state,
    /// which it stays in) as frame `frame` (saved if captures are on). One
    /// plane is copied as it is; several are blended (`crate::planes`) at
    /// the size of the largest. `None` if nothing was shown; else, in
    /// diagnostics builds, whether the frame was black.
    pub(crate) fn present(&self, planes: &[(&ID3D12Resource, u32)], frame: u64) -> Option<bool> {
        let &(top, _) = planes.last()?;
        // SAFETY: live resources.
        let descs: Vec<D3D12_RESOURCE_DESC> = planes.iter().map(|(t, _)| unsafe { t.GetDesc() }).collect();
        let desc = *descs.last()?;
        let Some(format) = swap_format(desc.Format) else {
            tracing::warn!(format = desc.Format.0, "cannot present this format");
            return None;
        };
        let blended = planes.len() > 1
            && crate::planes::blendable(&descs, format)
            && crate::planes::pass(&self.device).is_some();
        if planes.len() > 1 && !blended {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                let formats: Vec<i32> = descs.iter().map(|d| d.Format.0).collect();
                tracing::warn!(?formats, "planes not blended: only the top one is shown");
            });
        }
        let (width, height) = if blended {
            descs.iter().fold((0, 0), |(w, h), d| (w.max(d.Width as u32), h.max(d.Height)))
        } else {
            (desc.Width as u32, desc.Height)
        };
        // Its copy list and the swap chain are reused: nothing of the last
        // frame still runs (`VICTORY_ASYNC`).
        self.settle_by(Waiter::Present);
        let mut presentation = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        let Presentation { presenter, retry } = &mut *presentation;
        if presenter.is_none() {
            *presenter = match retry
                .attempt(Instant::now(), || self.presenter(width, height, format))?
            {
                Ok(p) => Some(p),
                Err((step, e)) => {
                    tracing::warn!(error = %e, step, width, height, format = format.0, "no swap chain");
                    return None;
                }
            };
        }
        let p = presenter.as_mut()?;
        if (p.width, p.height, p.format) != (width, height, format) {
            let resized = retry.attempt(Instant::now(), || {
                // SAFETY: no back buffer is held; every submission was waited for.
                unsafe {
                    p.swap_chain.ResizeBuffers(
                        BUFFERS,
                        width,
                        height,
                        format,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                }
            })?;
            match resized {
                Ok(()) => (p.width, p.height, p.format) = (width, height, format),
                Err(e) => {
                    tracing::warn!(error = %e, width, height, format = format.0, "swap chain not resized");
                    return None;
                }
            }
        }
        if blended && !p.blend.as_ref().is_some_and(|b| (b.width, b.height, b.format) == (width, height, format)) {
            p.blend = crate::planes::Blend::new(&self.device, width, height, format)
                .inspect_err(|e| tracing::warn!(error = %e, width, height, "no texture to blend planes into"))
                .ok();
        }
        let blend = p.blend.as_ref().filter(|_| blended).zip(crate::planes::pass(&self.device));
        // Blended planes are read by the pass and the output copied; else the
        // top plane alone is copied.
        let (shown, read) = match blend {
            Some((b, _)) => (
                &b.output,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_COPY_SOURCE,
            ),
            None => (top, D3D12_RESOURCE_STATE_COPY_SOURCE),
        };
        let sources: Vec<(&ID3D12Resource, D3D12_RESOURCE_STATES)> = match blend {
            Some(_) => crate::planes::kept(planes.len())
                .into_iter()
                .map(|i| (planes[i].0, D3D12_RESOURCE_STATES(planes[i].1 as i32)))
                .collect(),
            None => vec![(top, D3D12_RESOURCE_STATES(planes[planes.len() - 1].1 as i32))],
        };
        // SAFETY: our swap chain, list, blend and live source textures.
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            p.copy.reset();
            let list = &p.copy.list;
            let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = sources
                .iter()
                .filter(|(_, s)| *s != read)
                .map(|(t, s)| transition(t, *s, read))
                .collect();
            barriers.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST));
            list.ResourceBarrier(&barriers);
            if let Some((b, pass)) = blend {
                let kept: Vec<&ID3D12Resource> = sources.iter().map(|(t, _)| *t).collect();
                b.record(&self.device, list, pass, &kept, crate::planes::PREMULTIPLIED);
            }
            list.CopyResource(&back, shown);
            #[cfg(feature = "diagnostics")]
            let capture = crate::capture::wanted(frame)
                .then(|| crate::capture::read_back(&self.device, list, shown))
                .flatten();
            // The top plane's alpha, which decides how planes blend.
            #[cfg(feature = "diagnostics")]
            let census = (blend.is_some() && crate::capture::wanted(frame))
                .then(|| crate::capture::read_back(&self.device, list, top))
                .flatten();
            #[cfg(feature = "diagnostics")]
            let probe = crate::capture::probe(&self.device, list, shown);
            #[cfg(not(feature = "diagnostics"))]
            let _ = frame;
            let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = sources
                .iter()
                .filter(|(_, s)| *s != read)
                .map(|(t, s)| transition(t, read, *s))
                .collect();
            if let Some((b, _)) = blend {
                barriers.push(transition(
                    &b.output,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ));
            }
            barriers.push(transition(&back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT));
            list.ResourceBarrier(&barriers);
            p.copy.close();
            self.execute(&[&p.copy]);
            #[cfg(feature = "diagnostics")]
            if let Some((buffer, footprint)) = capture {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
            #[cfg(feature = "diagnostics")]
            if let Some((buffer, footprint)) = census {
                crate::planes::log_census(frame, &buffer, &footprint);
            }
            // The frame recorder's frame ends here (`VICTORY_RECORD`).
            #[cfg(feature = "diagnostics")]
            match blend {
                Some((b, _)) => crate::replay::record::present(&b.output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                None => crate::replay::record::present(top, sources[0].1),
            }
            let _ = p.swap_chain.Present(0, DXGI_PRESENT(0));
            p.meter.frame(p.hwnd);
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<Presenter, (&'static str, windows::core::Error)> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height).map_err(|e| ("window", e))?,
        };
        TITLE_HWND.store(hwnd.0 as usize, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
                .map_err(|e| ("DXGI factory", e))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: BUFFERS,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swap_chain = factory
                .CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)
                .and_then(|chain| chain.cast::<IDXGISwapChain3>())
                .map_err(|e| ("swap chain", e))?;
            let copy = self.new_list().map_err(|e| ("copy list", e))?;
            copy.close();
            tracing::info!(width, height, format = format.0, "presenting to a window");
            Ok(Presenter {
                swap_chain,
                width,
                height,
                format,
                copy,
                blend: None,
                hwnd,
                meter: Meter::new(),
            })
        }
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one.
/// The title's window handle, published so the native Vulkan swapchain can
/// present to it (Stage 2).
pub(crate) static TITLE_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Ensure `TITLE_HWND` is set (creating a window if the title has none) before
/// the first native present, so `IDXGISwapChain3` is bypassed entirely.
pub(crate) fn ensure_title_hwnd(width: u32, height: u32) {
    if TITLE_HWND.load(std::sync::atomic::Ordering::Relaxed) != 0 { return; }
    let hwnd = title_window().or_else(|| window(width, height).ok());
    if let Some(h) = hwnd {
        TITLE_HWND.store(h.0 as usize, std::sync::atomic::Ordering::Relaxed);
    }
}
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// `state` without the bits the host texture's flags forbid: the console
/// lets the title name states its own resources allow (unordered access on
/// a depth target, whose host copy cannot have both).
pub(crate) fn legal_state(texture: &ID3D12Resource, state: u32) -> u32 {
    // SAFETY: a plain query.
    legal_for(unsafe { texture.GetDesc() }.Flags.0 as u32, state)
}

/// [`legal_state`] for a texture with resource flags `flags`.
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits)
}

impl Host {
    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    #[cfg_attr(feature = "diagnostics", track_caller)]
    pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = crate::ledger::probe(|| unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    b.Map(0, None, Some(&mut data))
                })
        });
        match made {
            Ok(()) => {
                #[cfg(feature = "diagnostics")]
                crate::ledger::note_cpu_buffer(
                    data as usize,
                    size as usize,
                    std::panic::Location::caller(),
                );
                Some((buffer?, data.cast()))
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no shared buffer");
                None
            }
        }
    }

    /// A written-pages bitmap of `bytes` bytes ([`MarkBits`]): zeroed, in
    /// video memory, with its mapped, zeroed readback buffer.
    pub(crate) fn mark_bits(&self, bytes: u64) -> Option<MarkBits> {
        let bytes = bytes.max(4);
        let buffer = |kind, flags, state| -> windows::core::Result<ID3D12Resource> {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: kind,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a committed buffer (zeroed: no
            // CREATE_NOT_ZEROED flag).
            crate::ledger::probe(|| unsafe {
                self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut made,
                )
            })?;
            made.ok_or_else(windows::core::Error::empty)
        };
        let made = buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
        )
        .and_then(|gpu| {
            // Readback buffers stay in the copy destination state.
            let readback = buffer(
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?;
            let mut data = std::ptr::null_mut();
            // SAFETY: our readback buffer of `bytes` bytes, mapped for good.
            unsafe {
                readback.Map(0, None, Some(&mut data))?;
                std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
            }
            Ok(MarkBits {
                gpu,
                readback,
                data: data as usize,
                bytes,
            })
        });
        made.inspect_err(|e| tracing::warn!(error = %e, bytes, "no written-pages bitmap"))
            .ok()
    }

    /// The submission's last list, for the bitmaps its lists' shaders
    /// marked: each goes into its readback buffer and is zeroed for the
    /// next submission. Its own `ExecuteCommandLists`, so each bitmap is
    /// back in the common state (buffers decay there after a call).
    fn read_marks(&self, marks: &[MarkBits]) -> Option<ID3D12CommandList> {
        /// Bytes of zeros the bitmaps are cleared from, at most per copy.
        const ZEROS: u64 = 1 << 19;
        struct Tail(
            ID3D12CommandAllocator,
            ID3D12GraphicsCommandList,
            ID3D12Resource,
        );
        // SAFETY: used only in `execute`, one submission at a time.
        unsafe impl Send for Tail {}
        // SAFETY: as above.
        unsafe impl Sync for Tail {}
        static TAIL: OnceLock<Option<Tail>> = OnceLock::new();
        let made = TAIL.get_or_init(|| {
            let zeros = self.mark_bits(ZEROS)?.gpu;
            // SAFETY: plain object creation.
            unsafe {
                let allocator: ID3D12CommandAllocator = self
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                    .ok()?;
                let list: ID3D12GraphicsCommandList = self
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                    .ok()?;
                list.Close().ok()?;
                name(&list, || "written-pages readback".into());
                Some(Tail(allocator, list, zeros))
            }
        });
        let Some(Tail(allocator, list, zeros)) = made else {
            fail(format_args!("no list to read written-pages bitmaps back"));
        };
        let each = |before, after| -> Vec<D3D12_RESOURCE_BARRIER> {
            marks
                .iter()
                .map(|m| transition(&m.gpu, before, after))
                .collect()
        };
        // SAFETY: the list is not executing (every submission is waited
        // for); the bitmaps, their readback buffers and the zeros are live.
        let recorded = unsafe {
            allocator.Reset().and_then(|()| {
                list.Reset(allocator, None)?;
                let mut first = each(
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                );
                first.push(transition(
                    zeros,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ));
                list.ResourceBarrier(&first);
                for m in marks {
                    list.CopyBufferRegion(&m.readback, 0, &m.gpu, 0, m.bytes);
                }
                list.ResourceBarrier(&each(
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                for m in marks {
                    for at in (0..m.bytes).step_by(ZEROS as usize) {
                        list.CopyBufferRegion(&m.gpu, at, zeros, 0, (m.bytes - at).min(ZEROS));
                    }
                }
                let mut last = each(D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON);
                last.push(transition(
                    zeros,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                ));
                list.ResourceBarrier(&last);
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!(
                "the written-pages readback did not record ({e})"
            ));
        }
        list.cast().ok()
    }
}

/// A written-pages bitmap that shaders mark with atomics on hot dwords,
/// kept in video memory: from system memory each mark crossed PCIe (85x a
/// mark in video memory on a GTX 1070). `gpu` is what shaders mark;
/// after each submission of a list that names it ([`HostList::read_marks`])
/// it is copied into `readback`, mapped at `data`, and zeroed.
#[derive(Clone)]
pub(crate) struct MarkBits {
    pub(crate) gpu: ID3D12Resource,
    readback: ID3D12Resource,
    /// The readback buffer's mapping: the marks of the last submission
    /// that copied them; the host clears what it reads.
    pub(crate) data: usize,
    pub(crate) bytes: u64,
}

/// Host resources that view heap slots stopped viewing while a submission
/// may have been running ([`retire`]).
static RETIRED: Mutex<Vec<ID3D12Resource>> = Mutex::new(Vec::new());

/// Keeps `resource` alive until the GPU work running now (or the next
/// submission's) has run: title threads rewrite view heap slots while the
/// GPU runs, and a shader that took the old descriptor still reads what it
/// views.
pub(crate) fn retire(resource: ID3D12Resource) {
    RETIRED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(resource);
}

/// Times [`release_retired`] ran: a point after which no GPU work that was
/// running before it still runs.
static QUIET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times a submission had run with none running ([`QUIET`]): view
/// heap slots given up before such a point may be taken again after it.
pub(crate) fn quiet_points() -> u64 {
    QUIET.load(Ordering::Acquire)
}

/// A quiet point ([`QUIET`]) without releasing retired resources (tests:
/// another test's may be waiting for its own check).
#[cfg(test)]
pub(crate) fn quiet_point() {
    QUIET.fetch_add(1, Ordering::Release);
}

/// After a submission has run, with none running: the retired resources go.
pub(crate) fn release_retired() {
    QUIET.fetch_add(1, Ordering::Release);
    let retired = std::mem::take(&mut *RETIRED.lock().unwrap_or_else(|e| e.into_inner()));
    drop(retired);
    crate::shadow::blocks_cooled();
}

/// Diagnostics: a noted command running a shader `VICTORY_TRACE_SHADERS`
/// names (hashes, comma-separated) is logged with what it binds, the first
/// 500.
#[cfg(feature = "diagnostics")]
fn traced(what: &str) {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let hashes = HASHES.get_or_init(|| {
        let v = std::env::var("VICTORY_TRACE_SHADERS").unwrap_or_default();
        v.split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_owned)
            .collect()
    });
    if hashes.iter().any(|h| what.contains(h.as_str()))
        && LOGGED.fetch_add(1, Ordering::Relaxed) < 500
    {
        tracing::info!("traced command: {what}");
    }
}

/// Diagnostics, `VICTORY_GPU_TIMING`: every command of the list during
/// whose run (each list alone) the device was found removed.
fn removed_during(runs: &[&HostList], list: Option<usize>) -> String {
    #[cfg(feature = "diagnostics")]
    if let Some(i) = list {
        let notes = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = format!(
            "; removed while list {i} ran alone ({} commands):",
            notes.len()
        );
        for (k, (n, _)) in notes.iter().enumerate() {
            text.push_str(&format!(" [{k}] {n}"));
        }
        return text;
    }
    let _ = (runs, list);
    String::new()
}

/// [`HostList::note_mesh_work`]'s text: `what`, and the pipeline of the
/// last compute pass among the list's notes, newest first.
#[cfg(feature = "diagnostics")]
fn mesh_work_text<'a>(mut newest_first: impl Iterator<Item = &'a str>, what: &str) -> String {
    let pipeline = newest_first
        .find_map(|n| n.strip_prefix("emulated mesh: compute pass "))
        .map_or("", |rest| rest.split(" | ").next().unwrap_or(rest));
    format!("emulated mesh work: {what} {pipeline}")
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (diagnostics, with
/// `VICTORY_D3D12_DRED`).
fn last_notes(runs: &[&HostList]) -> String {
    #[cfg(feature = "diagnostics")]
    {
        let mut text = String::new();
        for (i, r) in runs.iter().enumerate() {
            let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
            for (n, _) in notes.iter().rev().take(6).rev() {
                text.push_str(&format!(
                    "; list {i} of {}, of its {}: {n}",
                    runs.len(),
                    notes.len()
                ));
            }
        }
        text
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
        String::new()
    }
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads (diagnostics).
#[cfg(feature = "diagnostics")]
fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`: diagnostics builds with
/// device-removed data on).
fn in_flight(
    history: &[D3D12_AUTO_BREADCRUMB_OP],
    markers: &[(u32, String)],
    done: usize,
) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done]
        .iter()
        .rposition(barrier)
        .map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    // A long block shows the commands around the one it stopped at.
    let from = from.max(done.saturating_sub(6)).min(done);
    let mut shown = 0;
    for i in from..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// A window of the given client size, owned by its own message thread.
pub(crate) fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        // A frame larger than the screen (a 3840x2160 interface plane)
        // gets a window that fits, halved until it does; the swap chain
        // keeps the frame's size and is stretched to it.
        let (mut w, mut h) = (width as i32, height as i32);
        let (screen_w, screen_h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        while screen_w > 0 && screen_h > 0 && (w > screen_w || h > screen_h) && w > 1 && h > 1 {
            (w, h) = (w / 2, h / 2);
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Non-blocking window message pump, called per native present so the title's
/// window state stays live (prevents the +0x23cf683 null write).
pub(crate) fn pump_pending() {
    let mut message = MSG::default();
    // SAFETY: peeks this thread's messages without blocking.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) != windows::core::BOOL(0) {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
mod batch {
    // Batch::texture_due lives here; `mod tests` is already taken at the top of this file
    use super::Batch;
    use std::sync::Arc;

    #[test]
    fn a_texture_is_checked_once_per_submission() {
        let mut batch = Batch::default();
        let (a, b) = (Arc::new([0u8; 16]), Arc::new([0u8; 16]));
        // The first list sampling each texture checks it ...
        assert!(batch.texture_due(&a));
        assert!(batch.texture_due(&b));
        // ... later lists of the same submission do not.
        assert!(!batch.texture_due(&a));
        assert!(!batch.texture_due(&a.clone()));
        assert!(!batch.texture_due(&b));
    }

    #[test]
    fn title_writes_make_textures_due_again() {
        let mut batch = Batch::default();
        let a = Arc::new(1u32);
        assert!(batch.texture_due(&a));
        assert!(!batch.texture_due(&a));
        // A copy into title memory or work that may write it may have
        // changed the texture's memory.
        batch.title_written();
        assert!(batch.texture_due(&a));
        assert!(!batch.texture_due(&a));
        // A fresh submission starts over.
        let mut next = Batch::default();
        assert!(next.texture_due(&a));
    }

    /// A host copy of tracked title memory: a submission whose lists all ask
    /// for it whole copies the one page the title wrote, once, and again
    /// only after a step that writes title memory.
    #[test]
    fn a_copy_is_refreshed_once_per_submission_by_the_pages_written() {
        use crate::watch::PAGE;
        let p = crate::watch::tests::pool(4);
        let len = 4 * PAGE;
        crate::shadow::register(p, p as u64, len as u64);
        let Some(copy) = crate::shadow::find(p as u64, len as u64) else {
            crate::shadow::unregister(p, p as u64);
            return; // no host GPU here
        };
        let mut batch = Batch::default();
        batch.add(&copy, p, len);
        assert_eq!(batch.flush(), len, "all of it at first");
        // SAFETY: our pool, guarded since the copy took it.
        unsafe { ((p + PAGE + 8) as *mut u8).write_volatile(7) };
        // The next submission: two lists ask for the copy.
        let mut batch = Batch::default();
        batch.add(&copy, p, len);
        batch.add(&copy, p + 100, 200);
        assert_eq!(batch.flush(), PAGE, "the page written");
        assert_eq!(copy.read_host((p + PAGE + 8) as u64, 1)[0], 7);
        // Nothing left to copy, so a flush skips it; a skipped range counts
        // as up to date all the same.
        assert!(!copy.stale(p, len));
        let mut idle = Batch::default();
        idle.add(&copy, p, len);
        assert_eq!(idle.flush(), 0);
        assert_eq!(idle.current.len(), 1);
        // SAFETY: as above.
        unsafe { (p as *mut u8).write_volatile(1) };
        batch.add(&copy, p, len);
        assert_eq!(batch.flush(), 0, "nothing again in the submission");
        // Only the page written is stale.
        assert!(copy.stale(p, len) && copy.stale(p + 8, 4));
        assert!(!copy.stale(p + PAGE, 3 * PAGE) && !copy.stale(p, 0));
        batch.title_written();
        batch.add(&copy, p, len);
        assert_eq!(batch.flush(), PAGE, "after a title write, what changed");
        crate::shadow::unregister(p, p as u64);
        drop(copy);
        crate::watch::tests::free(p);
    }

    /// The hashing a submission does for textures in physical-page memory,
    /// with every list checking the textures it samples (before) and with
    /// each checked once (after). Run with
    /// `cargo test --release -p victory-gpu -- --ignored --nocapture texture_checks`.
    #[test]
    #[ignore = "benchmark"]
    fn texture_checks_per_submission() {
        const TEXTURES: usize = 48;
        const SIZE: usize = 4 << 20;
        const LISTS: usize = 12;
        let textures: Vec<Arc<Vec<u8>>> = (0..TEXTURES)
            .map(|t| Arc::new((0..SIZE).map(|i| (i * 31 + t) as u8).collect()))
            .collect();
        let submit = |dedupe: bool| {
            let mut batch = Batch::default();
            let mut hashed = 0usize;
            let started = std::time::Instant::now();
            for _ in 0..LISTS {
                for t in &textures {
                    if !dedupe || batch.texture_due(t) {
                        std::hint::black_box(blake3::hash(t));
                        hashed += 1;
                    }
                }
            }
            (started.elapsed(), hashed)
        };
        submit(false); // warm up
        let (before, n_before) = submit(false);
        let (after, n_after) = submit(true);
        assert_eq!((n_before, n_after), (TEXTURES * LISTS, TEXTURES));
        println!(
            "{LISTS} lists sampling {TEXTURES} textures of {} MiB: \
             before {n_before} hashes in {before:?}, after {n_after} in {after:?} ({:.1}x)",
            SIZE >> 20,
            before.as_secs_f64() / after.as_secs_f64()
        );
    }
}

#[cfg(all(test, windows, feature = "diagnostics"))]
mod mesh_work {
    #[test]
    fn mesh_work_notes_name_the_last_compute_pass() {
        let notes = [
            "indirect kind 1 max 1",
            "emulated mesh: compute pass [mesh b, pixel c] | c: u9=0x1",
            "emulated mesh: compute pass [mesh a, pixel c]",
        ];
        assert_eq!(
            super::mesh_work_text(notes.into_iter(), "draw, 2 groups"),
            "emulated mesh work: draw, 2 groups [mesh b, pixel c]"
        );
        assert_eq!(
            super::mesh_work_text(std::iter::empty(), "x"),
            "emulated mesh work: x "
        );
    }
}
