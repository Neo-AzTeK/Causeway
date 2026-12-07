//! Single-home Title Virtual Memory Manager (VMM), 64 KiB page granularity.
//!
//! Tracks the authoritative home of every committed title page across the
//! 40-bit console address space (`docs/memory.md`, "Multi-tier `Caps` VMM and
//! backend architecture"). GPU backends (Tier 1 Native Vulkan / Unified, Tier 2
//! D3D12 `2^40` Reserved Buffer, Tier 3 Software Table) implement
//! [`GpuMemoryBackend`] and are selected purely from [`crate::caps::Caps`].

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use crate::caps::{Caps, DiscardMode, MemoryBackendPlan, memory_backend};

/// Console virtual page granularity (64 KiB).
pub const PAGE_SIZE: u64 = 64 << 10;

/// Allocation usage class derived from console allocation attributes and load paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocClass {
    /// Backed by a disk load source (`dstorage`); clean pages may be discarded
    /// back to disk under host RAM/GTT pressure without losing data.
    DiskLazy,
    /// GPU-only memory (e.g., console protection bit `0x800`); zero CPU dirty tracking.
    GpuOnly,
    /// CPU→GPU write-combined stream (`PAGE_WRITECOMBINE`); ReBAR / GPUUploadHeap direct.
    WriteCombine,
    /// General CPU+GPU read-write memory; tracked by the `Caps`-ranked dirty tracker.
    ReadWrite,
}

/// The single authoritative backing location of one 64 KiB title page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageHome {
    /// Not backed anywhere (reads zero).
    Unmapped,
    /// Unbacked in RAM/VRAM; bytes live on disk at `(source_id, offset)` until faulted/streamed.
    DiskLazy { source_id: u64, offset: u64 },
    /// Resident in host system RAM (CPU-accessible).
    HostRam,
    /// Resident in device-local VRAM.
    DeviceVram,
    /// Shared driver-owned unified memory (Tier 1 Vulkan BDA / patched RADV / UMA).
    DriverUnified { on_card: bool },
}

/// Metadata for one tracked 64 KiB title page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageEntry {
    pub class: AllocClass,
    pub home: PageHome,
    /// Monotonic frame/tick stamp of the last GPU or CPU access.
    pub last_access: u64,
    /// True if a `DiskLazy` page was materialized in RAM/VRAM and has not been
    /// written by the CPU or GPU since (safe to discard back to disk).
    pub clean_disk_copy: bool,
}

/// Summary of tracked bytes per [`PageHome`] category.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VmmUsage {
    pub disk_lazy_bytes: u64,
    pub host_ram_bytes: u64,
    pub device_vram_bytes: u64,
    pub unified_vram_bytes: u64,
    pub unified_ram_bytes: u64,
    pub discardable_ram_bytes: u64,
}

/// Backend interface implemented by Tier 1 (Native Vulkan / Unified), Tier 2
/// (D3D12 `2^40` Reserved Buffer), and Tier 3 (Software Table).
pub trait GpuMemoryBackend: Send + Sync {
    /// Maps a contiguous run of `pages` 64 KiB pages starting at `base_addr`
    /// to `home` in the GPU page tables.
    fn map_pages(&self, base_addr: u64, pages: usize, home: PageHome) -> bool;

    /// Unmaps `pages` 64 KiB pages starting at `base_addr` (reads zero on
    /// Tiled Tier 2+ / Vulkan sparse).
    fn unmap_pages(&self, base_addr: u64, pages: usize) -> bool;

    /// Flushes any batched GPU tile-mapping updates queued by [`Self::map_pages`]
    /// / [`Self::unmap_pages`].
    fn flush_mappings(&self);
}

/// Central page directory tracking one authoritative [`PageHome`] per 64 KiB
/// title page.
pub struct TitleVmm {
    plan: MemoryBackendPlan,
    pages: Mutex<BTreeMap<u64, PageEntry>>,
    backend: Mutex<Vec<&'static dyn GpuMemoryBackend>>,
}

impl TitleVmm {
    pub fn new(caps: &Caps) -> Self {
        Self {
            plan: memory_backend(caps),
            pages: Mutex::new(BTreeMap::new()),
            backend: Mutex::new(Vec::new()),
        }
    }

    /// Attaches the Tier 1/Tier 2 [`GpuMemoryBackend`] (`VkSparseBackend` and/or
    /// `ReservedBufferBackend`) so VMM page updates flush into hardware page
    /// tables. Multiple backends (native VK + D3D12 reserved VA) are fanned out.
    pub fn attach_backend(&self, backend: &'static dyn GpuMemoryBackend) {
        let mut v = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        if !v.iter().any(|b| std::ptr::eq(*b, backend)) {
            v.push(backend);
        }
    }

    pub fn flush_backend(&self) {
        let v = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        for b in v.iter() {
            b.flush_mappings();
        }
    }

    pub fn plan(&self) -> MemoryBackendPlan {
        self.plan
    }

    /// Registers `[addr, addr + len)` under `class` and initial `home`.
    pub fn register_range(&self, addr: u64, len: u64, class: AllocClass, home: PageHome, tick: u64) {
        if len == 0 {
            return;
        }
        let first = addr / PAGE_SIZE;
        let last = (addr.saturating_add(len) - 1) / PAGE_SIZE;
        let mut map = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        for page in first..=last {
            let page_home = match home {
                PageHome::DiskLazy { source_id, offset } => {
                    let delta = page.saturating_sub(first) * PAGE_SIZE;
                    PageHome::DiskLazy { source_id, offset: offset.saturating_add(delta) }
                }
                other => other,
            };
            map.insert(
                page,
                PageEntry {
                    class,
                    home: page_home,
                    last_access: tick,
                    clean_disk_copy: matches!(class, AllocClass::DiskLazy)
                        && matches!(page_home, PageHome::HostRam | PageHome::DriverUnified { .. }),
                },
            );
        }
    }

    /// Removes `[addr, addr + len)` when the title unmaps/frees the range.
    pub fn unregister_range(&self, addr: u64, len: u64) {
        if len == 0 {
            return;
        }
        let first = addr / PAGE_SIZE;
        let last = (addr.saturating_add(len) - 1) / PAGE_SIZE;
        let mut map = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        for page in first..=last {
            map.remove(&page);
        }
    }

    /// Marks `[addr, addr + len)` as written by CPU or GPU, making it non-discardable.
    pub fn mark_written(&self, addr: u64, len: u64, tick: u64) {
        if len == 0 {
            return;
        }
        let first = addr / PAGE_SIZE;
        let last = (addr.saturating_add(len) - 1) / PAGE_SIZE;
        let mut map = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        for (_, entry) in map.range_mut(first..=last) {
            entry.last_access = tick;
            entry.clean_disk_copy = false;
            if entry.class == AllocClass::DiskLazy {
                entry.class = AllocClass::ReadWrite;
            }
        }
    }

    /// Updates the authoritative home of a single page (e.g., after promotion/demotion).
    pub fn set_home(&self, addr: u64, home: PageHome, tick: u64) {
        let page = addr / PAGE_SIZE;
        let mut map = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&page) {
            entry.home = home;
            entry.last_access = tick;
            entry.clean_disk_copy = entry.class == AllocClass::DiskLazy
                && matches!(home, PageHome::HostRam | PageHome::DriverUnified { on_card: false });
        }
    }

    /// Queries the authoritative entry for the 64 KiB page containing `addr`.
    pub fn get(&self, addr: u64) -> Option<PageEntry> {
        self.pages.lock().unwrap_or_else(|e| e.into_inner()).get(&(addr / PAGE_SIZE)).copied()
    }

    /// Picks up to `target_bytes` of oldest clean `DiskLazy` pages currently
    /// resident in RAM so the dual-pool governor can discard them back to disk.
    pub fn pick_discardable(&self, target_bytes: u64, min_age_ticks: u64, now_tick: u64) -> Vec<u64> {
        let needed = target_bytes.div_ceil(PAGE_SIZE) as usize;
        if needed == 0 {
            return Vec::new();
        }
        let map = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        let mut candidates: Vec<(u64, u64)> = map
            .iter()
            .filter(|(_, e)| {
                e.clean_disk_copy
                    && matches!(e.home, PageHome::HostRam | PageHome::DriverUnified { on_card: false })
                    && now_tick.saturating_sub(e.last_access) >= min_age_ticks
            })
            .map(|(&page, e)| (e.last_access, page))
            .collect();
        candidates.sort_unstable_by_key(|&(stamp, _)| stamp);
        candidates.into_iter().take(needed).map(|(_, page)| page * PAGE_SIZE).collect()
    }

    /// Discards clean RAM pages at `addrs` back to the OS using the `Caps`-selected
    /// discard primitive, returning how many bytes were discarded.
    pub fn discard_host_pages(&self, addrs: &[u64]) -> u64 {
        if addrs.is_empty() {
            return 0;
        }
        let mut freed = 0u64;
        for &addr in addrs {
            if discard_os_page(addr, PAGE_SIZE, self.plan.discard_pages) {
                freed += PAGE_SIZE;
            }
        }
        freed
    }

    /// Summarizes tracked bytes by authoritative home.
    pub fn usage(&self) -> VmmUsage {
        let map = self.pages.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = VmmUsage::default();
        for entry in map.values() {
            match entry.home {
                PageHome::Unmapped => {}
                PageHome::DiskLazy { .. } => out.disk_lazy_bytes += PAGE_SIZE,
                PageHome::HostRam => {
                    out.host_ram_bytes += PAGE_SIZE;
                    if entry.clean_disk_copy {
                        out.discardable_ram_bytes += PAGE_SIZE;
                    }
                }
                PageHome::DeviceVram => out.device_vram_bytes += PAGE_SIZE,
                PageHome::DriverUnified { on_card: true } => out.unified_vram_bytes += PAGE_SIZE,
                PageHome::DriverUnified { on_card: false } => {
                    out.unified_ram_bytes += PAGE_SIZE;
                    if entry.clean_disk_copy {
                        out.discardable_ram_bytes += PAGE_SIZE;
                    }
                }
            }
        }
        out
    }
}

#[cfg(windows)]
fn discard_os_page(addr: u64, len: u64, mode: DiscardMode) -> bool {
    match mode {
        DiscardMode::DiscardVirtualMemory => {
            use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
            type DiscardFn = unsafe extern "system" fn(*mut core::ffi::c_void, usize) -> u32;
            static FN: OnceLock<Option<DiscardFn>> = OnceLock::new();
            // SAFETY: `GetModuleHandleA`/`GetProcAddress` take NUL-terminated literals,
            // and the exported `DiscardVirtualMemory` has the `DiscardFn` signature.
            let f = *FN.get_or_init(|| unsafe {
                let k32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
                if k32.is_null() {
                    return None;
                }
                let p = GetProcAddress(k32, c"DiscardVirtualMemory".as_ptr().cast())?;
                Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, DiscardFn>(p))
            });
            // SAFETY: caller passes a committed host-RAM page range of `len` bytes.
            f.is_some_and(|discard| unsafe { discard(addr as *mut core::ffi::c_void, len as usize) == 0 })
        }
        DiscardMode::MadviseDontNeed | DiscardMode::None => false,
    }
}

#[cfg(not(windows))]
fn discard_os_page(_addr: u64, _len: u64, _mode: DiscardMode) -> bool {
    false
}

/// Process-wide VMM initialized once the host device's [`Caps`] are probed.
static GLOBAL: OnceLock<TitleVmm> = OnceLock::new();
static TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Monotonic tick counter for VMM access stamps.
pub fn next_tick() -> u64 {
    TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub fn init(caps: &Caps) -> &'static TitleVmm {
    GLOBAL.get_or_init(|| TitleVmm::new(caps))
}

pub fn global() -> Option<&'static TitleVmm> {
    GLOBAL.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::reference;

    #[test]
    fn vmm_tracks_single_home_and_discardable_disk_lazy_pages() {
        let vmm = TitleVmm::new(&reference::amd_rdna2_vkd3d());
        assert_eq!(vmm.plan().tier, crate::caps::MemoryBackendTier::ReservedBuffer);

        vmm.register_range(0x1_0000_0000, 3 * PAGE_SIZE, AllocClass::DiskLazy, PageHome::HostRam, 10);
        vmm.register_range(0x2_0000_0000, 2 * PAGE_SIZE, AllocClass::WriteCombine, PageHome::DeviceVram, 10);

        let u = vmm.usage();
        assert_eq!(u.host_ram_bytes, 3 * PAGE_SIZE);
        assert_eq!(u.discardable_ram_bytes, 3 * PAGE_SIZE);
        assert_eq!(u.device_vram_bytes, 2 * PAGE_SIZE);

        // Writing the middle page makes it non-discardable and promotes class to ReadWrite.
        vmm.mark_written(0x1_0001_0000, PAGE_SIZE, 20);
        assert_eq!(vmm.get(0x1_0001_0000).unwrap().class, AllocClass::ReadWrite);
        assert!(!vmm.get(0x1_0001_0000).unwrap().clean_disk_copy);
        assert_eq!(vmm.usage().discardable_ram_bytes, 2 * PAGE_SIZE);

        // Only the 2 clean pages older than min_age_ticks are picked for discard.
        let picked = vmm.pick_discardable(4 * PAGE_SIZE, 5, 25);
        assert_eq!(picked, vec![0x1_0000_0000, 0x1_0002_0000]);

        vmm.unregister_range(0x1_0000_0000, 3 * PAGE_SIZE);
        assert_eq!(vmm.usage().host_ram_bytes, 0);
    }
}
