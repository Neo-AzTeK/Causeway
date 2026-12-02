//! The card driver's title-memory alias, through Vulkan inside the process.
//!
//! Wine's `vulkan-1.dll` reaches the host's RADV. The patched RADV takes a
//! private structure (`AliasInfo`, structure type 1000999001) in the chain of
//! `vkMapMemory2`/`vkUnmapMemory2`; its `protection` bits pick the operation:
//! show a buffer's pages at an address of ours (and the same card address),
//! hide them, take an address range as card addresses, make or drop a pool
//! of single pages, move pages between system and video memory, report
//! usage, and answer whether the card runs the ray-tracing node test. An
//! unpatched driver ignores the structure and fails or maps elsewhere,
//! which every probe below detects.
//!
//! Vulkan's ABI is written out here (a few structures and entry points)
//! rather than taken from a binding crate: nothing else of Vulkan is used.

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::Memory as mem;

use super::{SPACE, card_room};
use crate::caps::{AdapterInfo, UnifiedMemoryCaps};

const K64: usize = 64 << 10;

// Structure types.
const APPLICATION_INFO: u32 = 0;
const INSTANCE_CREATE_INFO: u32 = 1;
const DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const DEVICE_CREATE_INFO: u32 = 3;
const MEMORY_ALLOCATE_INFO: u32 = 5;
const EXPORT_MEMORY_ALLOCATE_INFO: u32 = 1_000_072_002;
const MEMORY_MAP_INFO: u32 = 1_000_271_000;
const MEMORY_UNMAP_INFO: u32 = 1_000_271_001;
const MEMORY_ALIAS_INFO_RADV: u32 = 1_000_999_001;

const API_1_4: u32 = (1 << 22) | (4 << 12);
const PHYSICAL_DEVICE_DISCRETE: u32 = 2;
const HANDLE_OPAQUE_WIN32: u32 = 2;

// Memory property flags.
const DEVICE_LOCAL: u32 = 1;
const HOST_VISIBLE: u32 = 2;
const HOST_COHERENT: u32 = 4;
const HOST_CACHED: u32 = 8;

// `AliasInfo::protection`: the low bits are read and write access of a
// mapping; each high bit names one operation of the patched driver.
pub(crate) const READ_WRITE: u32 = 3;
/// Take `[address, address + size)` as card addresses.
const ALIAS_SPACE: u32 = 0x8000_0000;
/// With `PLACE`: the pages move later, when first used.
pub(crate) const HIDDEN: u32 = 0x4000_0000;
/// Show the anchor's zero page over a range (reads zeros, no backing).
#[expect(dead_code, reason = "title pools, docs/TODO/radv-unified-memory.md step 2")]
pub(crate) const REVEAL: u32 = 0x2000_0000;
/// Ask whether the card runs the ray-tracing node test.
const NODE_TEST: u32 = 0x1000_0000;
/// Make (map) or drop (unmap) a pool of single pages.
const PAGED: u32 = 0x0800_0000;
/// Move pages of a pool between system and video memory.
const PLACE: u32 = 0x0400_0000;
/// With `PAGED` or `PLACE`: video memory.
const ON_CARD: u32 = 0x0200_0000;
/// Report the pools' bytes in system and video memory.
const USAGE: u32 = 0x0100_0000;

#[repr(C)]
struct ApplicationInfo {
    kind: u32,
    next: *const c_void,
    name: *const u8,
    version: u32,
    engine: *const u8,
    engine_version: u32,
    api: u32,
}

#[repr(C)]
struct InstanceCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    application: *const ApplicationInfo,
    layers: u32,
    layer_names: *const *const u8,
    extensions: u32,
    extension_names: *const *const u8,
}

/// `VkPhysicalDeviceProperties`, its tail (limits, sparse properties) kept
/// as opaque bytes of at least its size.
#[repr(C)]
struct DeviceProperties {
    api: u32,
    driver: u32,
    vendor: u32,
    device: u32,
    kind: u32,
    name: [u8; 256],
    rest: [u64; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MemoryType {
    flags: u32,
    heap: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MemoryHeap {
    size: u64,
    flags: u32,
}

#[repr(C)]
struct MemoryProperties {
    types: u32,
    kinds: [MemoryType; 32],
    heaps: u32,
    heap: [MemoryHeap; 16],
}

#[repr(C)]
struct QueueCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    family: u32,
    count: u32,
    priorities: *const f32,
}

#[repr(C)]
struct DeviceCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    queues: u32,
    queue_infos: *const QueueCreateInfo,
    layers: u32,
    layer_names: *const *const u8,
    extensions: u32,
    extension_names: *const *const u8,
    features: *const c_void,
}

#[repr(C)]
struct ExportInfo {
    kind: u32,
    next: *const c_void,
    handles: u32,
}

#[repr(C)]
struct AllocateInfo {
    kind: u32,
    next: *const c_void,
    size: u64,
    memory_type: u32,
}

/// The patched driver's structure (`VkMemoryAliasInfoRADV`).
#[repr(C)]
struct AliasInfo {
    kind: u32,
    next: *const c_void,
    address: *mut c_void,
    size: u64,
    protection: u32,
}

#[repr(C)]
struct MapInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    memory: u64,
    offset: u64,
    size: u64,
}

#[repr(C)]
struct UnmapInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    memory: u64,
}

type CreateInstance = unsafe extern "system" fn(*const InstanceCreateInfo, *const c_void, *mut usize) -> i32;
type EnumerateDevices = unsafe extern "system" fn(usize, *mut u32, *mut usize) -> i32;
type GetProperties = unsafe extern "system" fn(usize, *mut DeviceProperties);
type GetMemoryProperties = unsafe extern "system" fn(usize, *mut MemoryProperties);
type CreateDevice = unsafe extern "system" fn(usize, *const DeviceCreateInfo, *const c_void, *mut usize) -> i32;
type Allocate = unsafe extern "system" fn(usize, *const AllocateInfo, *const c_void, *mut u64) -> i32;
type Free = unsafe extern "system" fn(usize, u64, *const c_void);
type Map = unsafe extern "system" fn(usize, u64, u64, u64, u32, *mut *mut c_void) -> i32;
type Map2 = unsafe extern "system" fn(usize, *const MapInfo, *mut *mut c_void) -> i32;
type Unmap2 = unsafe extern "system" fn(usize, *const UnmapInfo) -> i32;

/// One Vulkan device of ours on the card D3D12 uses, and the entry points
/// the alias needs.
pub(crate) struct Driver {
    device: usize,
    allocate: Allocate,
    free: Free,
    map: Map,
    map2: Map2,
    unmap2: Unmap2,
    /// The memory type of cached system memory.
    pub(crate) ram: u32,
    /// The size of its heap: what the card can map of system memory at
    /// once (the kernel's GTT), every user's together.
    pub(crate) ram_heap: u64,
    /// The memory type of video memory the CPU maps, and the bytes of it
    /// title pools may take; `None` without a resizable BAR.
    #[cfg_attr(not(test), expect(dead_code, reason = "pools on the card, docs/TODO/radv-unified-memory.md step 4"))]
    pub(crate) vram: Option<(u32, u64)>,
    /// 64 KiB of ours every pool operation names as its memory (the patched
    /// driver keys pools by address, not by this handle).
    anchor: u64,
    pub(crate) caps: UnifiedMemoryCaps,
}

// SAFETY: the handles are plain numbers and Vulkan's memory calls are free
// threaded for distinct memory objects; the anchor is only named, never
// mapped or freed, after `load`.
unsafe impl Send for Driver {}
// SAFETY: as for `Send`.
unsafe impl Sync for Driver {}

/// The driver, made at the first call when `VICTORY_UM` is on; `None` when it
/// is off, on a failure to make it, or when the driver has no alias.
pub(crate) fn driver(adapter: &AdapterInfo) -> Option<&'static Driver> {
    static DRIVER: OnceLock<Option<Driver>> = OnceLock::new();
    DRIVER
        .get_or_init(|| {
            if !crate::switch::on("VICTORY_UM") {
                return None;
            }
            let made = load(adapter);
            match &made {
                Some(d) => tracing::info!(caps = ?d.caps, "unified memory: the card driver's alias"),
                None => tracing::warn!(
                    "unified memory: VICTORY_UM is on and the card driver has no title-memory alias \
                     (not the RADV of tools/radv-um/setup.sh, or VK_DRIVER_FILES not set)"
                ),
            }
            made.filter(|d| d.caps.shows_at_address)
        })
        .as_ref()
}

/// What the driver's alias does, for `Caps::unified_memory`.
pub(crate) fn caps(adapter: &AdapterInfo) -> Option<UnifiedMemoryCaps> {
    driver(adapter).map(|d| d.caps)
}

fn symbol<T: Copy>(library: *mut c_void, name: &CStr) -> Option<T> {
    assert_eq!(size_of::<T>(), size_of::<usize>());
    // SAFETY: a lookup in a loaded library by a NUL-terminated name.
    let at = unsafe { GetProcAddress(library, name.as_ptr().cast()) }?;
    // SAFETY: `T` is the entry point's function pointer type (checked to be
    // pointer sized above); Vulkan's loader exports it under this name.
    Some(unsafe { std::mem::transmute_copy(&at) })
}

/// The video-memory type the CPU maps and its heap's size, when the BAR
/// reaches at least 4 GiB of it.
fn bar_memory(memory: &MemoryProperties) -> Option<(u32, u64)> {
    let kinds = &memory.kinds[..(memory.types as usize).min(32)];
    let kind = kinds.iter().position(|k| k.flags == DEVICE_LOCAL | HOST_VISIBLE | HOST_COHERENT)?;
    let heap = memory.heap.get(kinds[kind].heap as usize)?.size;
    if heap < 4 << 30 {
        tracing::info!(mb = heap >> 20, "unified memory: the CPU reaches little of video memory (resizable BAR off); title memory stays in system memory");
        return None;
    }
    Some((kind as u32, heap))
}

/// The discrete physical device that is D3D12's adapter (same vendor and
/// device ids), else the first discrete one.
fn pick(devices: &[usize], properties: GetProperties, adapter: &AdapterInfo) -> Option<usize> {
    let mut first = None;
    for &physical in devices {
        // SAFETY: zeroed plain data the call fills.
        let mut p: DeviceProperties = unsafe { std::mem::zeroed() };
        // SAFETY: a physical device of the instance, a structure of its size.
        unsafe { properties(physical, &mut p) };
        if p.kind != PHYSICAL_DEVICE_DISCRETE {
            continue;
        }
        if p.vendor == adapter.vendor_id && p.device == adapter.device_id {
            return Some(physical);
        }
        first.get_or_insert(physical);
    }
    first
}

fn load(adapter: &AdapterInfo) -> Option<Driver> {
    // SAFETY: loading a system library by a NUL-terminated name.
    let library = unsafe { LoadLibraryA(c"vulkan-1.dll".as_ptr().cast()) };
    if library.is_null() {
        return None;
    }
    let create_instance: CreateInstance = symbol(library, c"vkCreateInstance")?;
    let enumerate: EnumerateDevices = symbol(library, c"vkEnumeratePhysicalDevices")?;
    let properties: GetProperties = symbol(library, c"vkGetPhysicalDeviceProperties")?;
    let memory_properties: GetMemoryProperties = symbol(library, c"vkGetPhysicalDeviceMemoryProperties")?;
    let create_device: CreateDevice = symbol(library, c"vkCreateDevice")?;
    let allocate: Allocate = symbol(library, c"vkAllocateMemory")?;
    let free: Free = symbol(library, c"vkFreeMemory")?;
    let map: Map = symbol(library, c"vkMapMemory")?;
    let map2: Map2 = symbol(library, c"vkMapMemory2")?;
    let unmap2: Unmap2 = symbol(library, c"vkUnmapMemory2")?;

    let application = ApplicationInfo {
        kind: APPLICATION_INFO,
        next: std::ptr::null(),
        name: c"victory".as_ptr().cast(),
        version: 0,
        engine: c"victory".as_ptr().cast(),
        engine_version: 0,
        api: API_1_4,
    };
    let instance_info = InstanceCreateInfo {
        kind: INSTANCE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        application: &application,
        layers: 0,
        layer_names: std::ptr::null(),
        extensions: 0,
        extension_names: std::ptr::null(),
    };
    let mut instance = 0usize;
    // SAFETY: valid structures that outlive the call.
    if unsafe { create_instance(&instance_info, std::ptr::null(), &mut instance) } != 0 {
        return None;
    }
    let mut devices = [0usize; 8];
    let mut count = devices.len() as u32;
    // SAFETY: `count` says how many handles `devices` holds.
    unsafe { enumerate(instance, &mut count, devices.as_mut_ptr()) };
    let physical = pick(&devices[..(count as usize).min(devices.len())], properties, adapter)?;
    // SAFETY: zeroed plain data the call fills.
    let mut memory: MemoryProperties = unsafe { std::mem::zeroed() };
    // SAFETY: a physical device of the instance, a structure of its size.
    unsafe { memory_properties(physical, &mut memory) };
    let kinds = &memory.kinds[..(memory.types as usize).min(32)];
    let ram = kinds.iter().position(|k| k.flags == HOST_VISIBLE | HOST_COHERENT | HOST_CACHED)? as u32;
    let ram_heap = memory.heap.get(kinds[ram as usize].heap as usize).map_or(0, |h| h.size);
    let vram = bar_memory(&memory).map(|(kind, heap)| (kind, card_room(heap)));

    let priority = 1.0f32;
    let queue = QueueCreateInfo {
        kind: DEVICE_QUEUE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        family: 0,
        count: 1,
        priorities: &priority,
    };
    let extension = c"VK_KHR_external_memory_win32".as_ptr().cast::<u8>();
    let device_info = DeviceCreateInfo {
        kind: DEVICE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        queues: 1,
        queue_infos: &queue,
        layers: 0,
        layer_names: std::ptr::null(),
        extensions: 1,
        extension_names: &extension,
        features: std::ptr::null(),
    };
    let mut device = 0usize;
    // SAFETY: valid structures that outlive the call.
    if unsafe { create_device(physical, &device_info, std::ptr::null(), &mut device) } != 0 {
        return None;
    }
    let mut driver = Driver {
        device,
        allocate,
        free,
        map,
        map2,
        unmap2,
        ram,
        ram_heap,
        vram,
        anchor: 0,
        caps: UnifiedMemoryCaps { card_room: vram.map(|(_, room)| room), ..UnifiedMemoryCaps::default() },
    };
    let (anchor, window) = driver.memory_of(K64 as u64, ram)?;
    driver.anchor = anchor;
    driver.caps.shows_at_address = driver.shows_at_ours(anchor, window);
    if !driver.caps.shows_at_address {
        return Some(driver);
    }
    driver.caps.takes_title_space = driver.declare(SPACE.0, SPACE.1 - SPACE.0);
    driver.caps.moves_pages = driver.pages_move();
    driver.caps.node_test = driver.op(std::ptr::null_mut(), 0, NODE_TEST, 0, 0);
    Some(driver)
}

impl Driver {
    /// Whether the anchor's first page, written through the driver's own
    /// mapping (`window`), reads the same at an address of ours it is shown
    /// at; that address is given back after.
    fn shows_at_ours(&self, anchor: u64, window: usize) -> bool {
        // SAFETY: a fresh private reservation of ours.
        let probe = unsafe { mem::VirtualAlloc(std::ptr::null(), K64, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) };
        if probe.is_null() {
            return false;
        }
        const MARK: u64 = 0x756e_6966_6965_6421;
        let shown = self.show(anchor, 0, K64, probe as usize)
            // SAFETY: `window` maps the anchor's 64 KiB; `probe` shows the
            // same pages once `show` succeeded.
            && unsafe {
                (window as *mut u64).write_volatile(MARK);
                (probe as *const u64).read_volatile() == MARK
            };
        self.hide(probe as usize, K64);
        // SAFETY: our reservation, released whole.
        unsafe { mem::VirtualFree(probe, 0, mem::MEM_RELEASE) };
        shown
    }

    /// Whether a page of a pool keeps its bytes when moved to video memory,
    /// marked to move back later, and moved back.
    fn pages_move(&self) -> bool {
        let Some(window) = self.paged(K64 as u64, false) else {
            return false;
        };
        const MARK: u64 = 0x7061_6765_6d6f_7665;
        // SAFETY: `window` maps the pool's 64 KiB until `paged_gone`.
        unsafe { (window as *mut u64).write_volatile(MARK) };
        // SAFETY: as above; read only before `paged_gone`.
        let read = || unsafe { (window as *const u64).read_volatile() };
        let moved = self.place(window, 0, K64, true, false)
            && read() == MARK
            && self.place(window, 0, K64, false, true)
            && self.place(0, 0, 0, false, false)
            && read() == MARK
            && self.usage().is_some();
        self.paged_gone(window);
        moved
    }

    /// `vkMapMemory2` of `memory` with the alias structure: true when the
    /// driver took it. `out` receives the driver's answer.
    fn map_alias(&self, memory: u64, offset: u64, size: u64, alias: &AliasInfo, out: &mut *mut c_void) -> bool {
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (alias as *const AliasInfo).cast(),
            flags: 0,
            memory,
            offset,
            size,
        };
        // SAFETY: valid structures that outlive the call; the patched
        // driver reads the alias from the chain, an unpatched one ignores
        // it and maps `memory` (ours) as usual.
        unsafe { (self.map2)(self.device, &info, out) == 0 }
    }

    fn unmap_alias(&self, alias: &AliasInfo) -> bool {
        let info = UnmapInfo {
            kind: MEMORY_UNMAP_INFO,
            next: (alias as *const AliasInfo).cast(),
            flags: 0,
            memory: self.anchor,
        };
        // SAFETY: as in `map_alias`.
        unsafe { (self.unmap2)(self.device, &info) == 0 }
    }

    /// An operation named by `protection` on the anchor.
    fn op(&self, address: *mut c_void, size: u64, protection: u32, offset: u64, len: u64) -> bool {
        let alias = AliasInfo { kind: MEMORY_ALIAS_INFO_RADV, next: std::ptr::null(), address, size, protection };
        let mut out = std::ptr::null_mut();
        self.map_alias(self.anchor, offset, len, &alias, &mut out)
    }

    /// Memory of `bytes` of type `memory_type`, exportable to D3D12, and the
    /// driver's own mapping of it.
    pub(crate) fn memory_of(&self, bytes: u64, memory_type: u32) -> Option<(u64, usize)> {
        let export = ExportInfo { kind: EXPORT_MEMORY_ALLOCATE_INFO, next: std::ptr::null(), handles: HANDLE_OPAQUE_WIN32 };
        let info = AllocateInfo { kind: MEMORY_ALLOCATE_INFO, next: (&raw const export).cast(), size: bytes, memory_type };
        let mut memory = 0u64;
        // SAFETY: valid structures that outlive the call.
        let made = unsafe { (self.allocate)(self.device, &info, std::ptr::null(), &mut memory) };
        if made != 0 {
            tracing::warn!(mb = bytes >> 20, memory_type, result = made, "unified memory: the driver gave no memory");
            return None;
        }
        let mut window = std::ptr::null_mut();
        // SAFETY: memory of ours, mapped whole (`VK_WHOLE_SIZE`).
        let mapped = unsafe { (self.map)(self.device, memory, 0, u64::MAX, 0, &mut window) };
        if mapped != 0 || window.is_null() {
            tracing::warn!(mb = bytes >> 20, memory_type, result = mapped, "unified memory: the driver's memory not mapped");
            self.free_memory(memory);
            return None;
        }
        Some((memory, window as usize))
    }

    pub(crate) fn free_memory(&self, memory: u64) {
        // SAFETY: memory of ours that nothing shows any more.
        unsafe { (self.free)(self.device, memory, std::ptr::null()) };
    }

    /// Show `len` bytes of `memory` from `offset` at our address `at`,
    /// readable and writable; the card uses the same address.
    pub(crate) fn show(&self, memory: u64, offset: u64, len: usize, at: usize) -> bool {
        self.show_as(memory, 0, offset, len, at, READ_WRITE)
    }

    /// Show `len` bytes at `at` with `protection`: of `memory` from `offset`,
    /// or of the page pool at `paged` (its window) when that is not 0.
    pub(crate) fn show_as(&self, memory: u64, paged: usize, offset: u64, len: usize, at: usize, protection: u32) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: paged as u64,
            protection,
        };
        let mut out = std::ptr::null_mut();
        let memory = if paged != 0 { self.anchor } else { memory };
        self.map_alias(memory, offset, len as u64, &alias, &mut out) && out as usize == at
    }

    /// Reads of `[at, at + len)` see zeros, with nothing behind them.
    #[expect(dead_code, reason = "title pools, docs/TODO/radv-unified-memory.md step 2")]
    pub(crate) fn reveal(&self, at: usize, len: usize) -> bool {
        self.show_as(self.anchor, 0, 0, len, at, REVEAL)
    }

    /// Take back what is shown over `[at, at + len)`.
    pub(crate) fn hide(&self, at: usize, len: usize) -> bool {
        let alias =
            AliasInfo { kind: MEMORY_ALIAS_INFO_RADV, next: std::ptr::null(), address: at as *mut c_void, size: len as u64, protection: 0 };
        self.unmap_alias(&alias)
    }

    /// Take `[at, at + len)` as card addresses.
    fn declare(&self, at: usize, len: usize) -> bool {
        self.op(at as *mut c_void, 0, ALIAS_SPACE, 0, len as u64)
    }

    /// A pool of `bytes` of single pages, in video memory if `card`; its
    /// window (the driver's mapping of it).
    pub(crate) fn paged(&self, bytes: u64, card: bool) -> Option<usize> {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: std::ptr::null_mut(),
            size: 0,
            protection: PAGED | if card { ON_CARD } else { 0 },
        };
        let mut out = std::ptr::null_mut();
        if !self.map_alias(self.anchor, K64 as u64, bytes, &alias, &mut out) || out.is_null() {
            tracing::warn!(mb = bytes >> 20, card, "unified memory: the driver gave no pool of pages");
            return None;
        }
        Some(out as usize)
    }

    /// Drop the page pool whose window is `window`.
    pub(crate) fn paged_gone(&self, window: usize) {
        let alias =
            AliasInfo { kind: MEMORY_ALIAS_INFO_RADV, next: std::ptr::null(), address: window as *mut c_void, size: 0, protection: PAGED };
        self.unmap_alias(&alias);
    }

    /// Move `len` bytes of the pool at `window`, from `offset`, to video
    /// memory (`card`) or system memory; `later` marks them to move at their
    /// next use instead. `place(0, 0, 0, ..)` carries out what was marked.
    pub(crate) fn place(&self, window: usize, offset: u64, len: usize, card: bool, later: bool) -> bool {
        let protection = PLACE | if card { ON_CARD } else { 0 } | if later { HIDDEN } else { 0 };
        self.op(std::ptr::null_mut(), window as u64, protection, offset, len as u64)
    }

    /// Bytes of page pools in system memory and in video memory.
    pub(crate) fn usage(&self) -> Option<(u64, u64)> {
        let mut usage = [0u64; 4];
        self.op(usage.as_mut_ptr().cast(), 0, USAGE, 0, 0).then_some((usage[0], usage[1]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe on this machine's driver. Run with `VICTORY_UM=1` and the
    /// environment of `tools/radv-um/env.sh`; skipped otherwise.
    #[test]
    fn probe_on_this_driver() {
        if !crate::switch::on("VICTORY_UM") {
            println!("skipped: VICTORY_UM off");
            return;
        }
        let caps = caps(&AdapterInfo::default());
        println!("unified memory caps: {caps:?}");
        if let Some(d) = driver(&AdapterInfo::default()) {
            println!("ram type {}, vram {:?}, usage {:?}", d.ram, d.vram, d.usage());
        }
    }
}
