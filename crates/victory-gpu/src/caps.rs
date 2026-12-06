//! What the host GPU can do, asked once, decided by pure functions.
//!
//! **The rule:** only this module asks the host GPU what it can do. Code
//! elsewhere reads a [`Caps`] field or a planner; the one question a snapshot
//! cannot answer, about a single resource, is in `per_resource`.
//! `cargo xtask policy` rejects a query made anywhere else; the few calls it
//! allows elsewhere, and why, are data in `xtask/src/capability.rs`.
//!
//! [`Caps`] is a snapshot of one device, filled when the device is created
//! (`Caps::probe`, Windows only) and never changed after. Every field that a
//! query can fail to fill is an `Option`: `None` means "unknown" and every
//! planner treats it as "not supported". The planners (`wave_plan`,
//! `binding_plan`, `memory_plan`, ...) are pure functions of `&Caps`; they
//! never see the vendor or the driver, so the whole decision table runs in
//! tests with invented caps and no GPU (`reference` holds the adapter classes
//! tests use). How to add a capability, test its fallback and review a
//! change: `docs/gpus.md`.
//!
//! Vendor, device and driver are data for the log. The one door to a
//! vendor-specific behaviour is [`WORKAROUNDS`]: an entry names a bug and a
//! bounded driver range, and corrects the caps the driver reported, so the
//! planners stay vendor-free.
//!
//! Not here: live figures (video memory in use changes every frame; the
//! budget policy samples it itself) and descriptor or heap code (which does not
//! call [`binding_plan`] today).

#[cfg(windows)]
pub(crate) mod per_resource;
mod planner;
#[cfg(windows)]
mod probe;
#[cfg(windows)]
pub(crate) mod vulkan;
pub mod reference;
#[cfg(test)]
mod tests;
#[cfg(all(test, windows))]
mod address_probe;

pub use planner::{
    BackendKind, BindingClass, BindingPlan, BudgetSource, FALLBACK_BUDGET, GraphicsBindPlan, MemoryBackendPlan, MemoryBackendTier, MemoryPlan,
    TextureStoragePlan, UnifiedMemoryPlan, WaveNeed, WavePlan, aniso_point_mip, atomics64_heap, backend_plan, barycentrics,
    binding_plan, doubles, format_choice, gpu_upload_copies, graphics_bind_plan, heap_indexing, memory_backend, memory_plan, mesh_shaders,
    min_lod_clamp, reserved_address_space, reserved_textures, texture_storage_plan, TITLE_ADDRESS_BITS, unified_memory,
    wave64_native, wave_plan,
};

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Lane counts of one wave the host can run (`WaveLaneCountMin`/`Max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaveLanes {
    pub min: u32,
    pub max: u32,
}

/// A shader model in D3D's own encoding: `0x66` is 6.6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ShaderModel(pub u32);

impl ShaderModel {
    pub const SM6_6: Self = Self(0x66);
}

/// Memory as the adapter reports it when the device is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryCaps {
    /// The OS budget for this process, local segment
    /// (`QueryVideoMemoryInfo`), when the query worked.
    pub budget: Option<u64>,
    /// `DedicatedVideoMemory` (small and meaningless on a UMA part).
    pub dedicated: u64,
    /// `SharedSystemMemory`.
    pub shared: u64,
}

/// How the device opens memory it did not allocate as a heap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExistingHeaps {
    /// It does not (no `ID3D12Device3`).
    #[default]
    None,
    /// Whole allocations only: an address that starts one
    /// (`ID3D12Device3::OpenExistingHeapFromAddress`).
    Whole,
    /// Any page-aligned part of an allocation
    /// (`ID3D12Device13::OpenExistingHeapFromAddress1`).
    Part,
}

/// What the card driver's title-memory alias does, asked by using it once
/// (`crate::um::driver`): a driver buffer shown at an address the process
/// chose, the same address on the card. Only the RADV that
/// `tools/radv-um/setup.sh` builds has it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnifiedMemoryCaps {
    /// A buffer of the driver's, written through its own mapping, reads the
    /// same at an address of ours it was shown at.
    pub shows_at_address: bool,
    /// The driver took the title's address range as card addresses
    /// (`crate::um::SPACE`).
    pub takes_title_space: bool,
    /// Single pages of a pool move between system and video memory and
    /// keep their bytes.
    pub moves_pages: bool,
    /// The driver runs the console's ray-tracing node test.
    pub node_test: bool,
    /// Video memory a CPU-visible memory type offers (resizable BAR), less
    /// what is kept for the host; `None` when there is no such type.
    pub card_room: Option<u64>,
}

/// Fastest CPU write-tracking mechanism available from the OS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum DirtyTracker {
    /// Fallback: `VirtualProtect(PAGE_READONLY)` + vectored exception handler.
    #[default]
    Veh,
    /// Win32/Wine `MEM_WRITE_WATCH` (`GetWriteWatch`), zero fault traps.
    WriteWatch,
    /// Native Linux `userfaultfd` write-protect (`UFFDIO_WRITEPROTECT`).
    UserfaultfdWp,
}

/// Mechanism to discard clean `DiskLazy` host RAM pages back to disk without
/// unmapping their virtual range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiscardMode {
    #[default]
    None,
    /// Win32 `DiscardVirtualMemory` / `MEM_RESET`.
    DiscardVirtualMemory,
    /// Native Linux `madvise(MADV_DONTNEED)`.
    MadviseDontNeed,
}

/// OS-level virtual memory capabilities probed once at startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OsMemoryCaps {
    pub dirty_tracking: DirtyTracker,
    pub discard_pages: DiscardMode,
    pub io_uring: bool,
}

/// Host native Vulkan capabilities (Phase 3 native Vulkan backend, bypassing
/// vkd3d-proton on Linux). `None` when not probed or unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VulkanCaps {
    pub buffer_device_address: bool,
    pub sparse_residency_buffer: bool,
    pub sparse_residency_image_2d: bool,
    pub descriptor_buffer: bool,
    pub subgroup64: bool,
    pub memory_budget: bool,
    pub native_swizzle: bool,
    pub external_memory_host: bool,
    /// `shaderInt64`: the emitted SPIR-V declares `Int64`.
    pub shader_int64: bool,
    /// Vulkan 1.3 `dynamicRendering`: graphics passes need it.
    pub dynamic_rendering: bool,
    /// `VkPhysicalDeviceLimits::maxPerStageDescriptorSampledImages`: sampled
    /// images one shader stage may read. `0` when the probe could not read it.
    pub max_per_stage_descriptor_sampled_images: u32,
    /// `VkPhysicalDeviceLimits::maxDescriptorSetSampledImages`: sampled images
    /// one descriptor set may hold. `0` when the probe could not read it.
    pub max_descriptor_set_sampled_images: u32,
    /// `VkPhysicalDeviceLimits::maxPerStageDescriptorStorageImages`: storage
    /// images one shader stage may write. `0` when the probe could not read it.
    pub max_per_stage_descriptor_storage_images: u32,
}

/// Who the adapter is. For logs and [`WORKAROUNDS`] only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    /// `CheckInterfaceSupport` user-mode driver version (a packed 64-bit
    /// number), when the call worked.
    pub driver_version: Option<u64>,
    /// A software adapter (WARP).
    pub software: bool,
}

/// What a device reports it supports, for one device creation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caps {
    /// Increases with every probe in the process: a holder that keeps
    /// something derived from a `Caps` compares it to know it is stale after
    /// the device was lost and made again.
    pub generation: u64,
    pub adapter: AdapterInfo,
    /// `None` also when the device reports no wave operations.
    pub wave: Option<WaveLanes>,
    pub shader_model: Option<ShaderModel>,
    /// `ResourceBindingTier`: 1, 2 or 3.
    pub binding_tier: Option<u8>,
    /// `TiledResourcesTier`: 0 (none) to 4.
    pub tiled_tier: Option<u8>,
    /// `MaxGPUVirtualAddressBitsPerResource`: the address space one resource
    /// may span. One reserved buffer over every title address needs
    /// [`TITLE_ADDRESS_BITS`].
    pub va_bits_per_resource: Option<u8>,
    /// `MeshShaderTier`: 0 (none) or 1.
    pub mesh_tier: Option<u8>,
    /// `AtomicInt64OnTypedResourceSupported` (OPTIONS9).
    pub typed_atomics64: Option<bool>,
    /// `AtomicInt64OnDescriptorHeapResourceSupported` (OPTIONS11).
    pub heap_atomics64: Option<bool>,
    /// `AnisoFilterWithPointMipSupported` (OPTIONS19).
    pub aniso_point_mip: Option<bool>,
    /// `DoublePrecisionFloatShaderOps` (OPTIONS).
    pub doubles: Option<bool>,
    /// `BarycentricsSupported` (OPTIONS3).
    pub barycentrics: Option<bool>,
    /// The adapter shares memory with the CPU (`CacheCoherentUMA` is not
    /// required).
    pub uma: Option<bool>,
    /// `GPUUploadHeapSupported` (OPTIONS16): buffers in video memory the CPU
    /// maps (`D3D12_HEAP_TYPE_GPU_UPLOAD`, a resizable BAR).
    pub gpu_upload_heap: Option<bool>,
    pub memory: MemoryCaps,
    /// The OS non-local (GTT / shared system memory) budget for this process
    /// (`DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL`), when the query worked.
    pub non_local_budget: Option<u64>,
    /// OS-level dirty-tracking and page-discard capabilities.
    pub os_memory: OsMemoryCaps,
    /// Native host Vulkan capabilities (Phase 3), `None` when absent.
    pub vulkan_native: Option<VulkanCaps>,
    /// Whether the hardware/driver can sample console 64 KiB tiled textures
    /// in place without detiling.
    pub native_swizzle: Option<bool>,
    /// Which form of opening existing memory as a heap the device has
    /// (`OpenExistingHeapFromAddress`): the GPU then uses title memory in
    /// place, without a host copy (`crate::shadow`).
    pub existing_heaps: ExistingHeaps,
    /// The card driver's title-memory alias: `None` when it was not asked
    /// (`VICTORY_UM` off, or not Windows) or the driver has none.
    pub unified_memory: Option<UnifiedMemoryCaps>,
    /// `D3D12_FORMAT_SUPPORT1` bits of each format the probe was asked for,
    /// by `DXGI_FORMAT` value. A format that was not asked for is absent,
    /// and absent means unsupported.
    pub formats: BTreeMap<u32, u32>,
    /// Ids of the [`WORKAROUNDS`] entries applied to these caps.
    pub workarounds: Vec<&'static str>,
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// `VICTORY_NATIVE_VK_GRAPHICS=0`, read once. The native Vulkan graphics path
/// is off when this is set; callers fall back to D3D12.
pub fn graphics_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("VICTORY_NATIVE_VK_GRAPHICS").as_deref() == Some(std::ffi::OsStr::new("0")))
}

/// `VICTORY_NATIVE_VK_COMPUTE=0`, read once. The native Vulkan compute path is
/// off when this is set; callers fall back to D3D12.
pub fn compute_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("VICTORY_NATIVE_VK_COMPUTE").as_deref() == Some(std::ffi::OsStr::new("0")))
}

impl Caps {
    /// Nothing known: every query failed. The planners' most conservative
    /// input.
    pub fn unknown() -> Self {
        Self::default()
    }

    /// A fresh generation number (probes use it; tests may too).
    pub fn next_generation() -> u64 {
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
    }

    /// Whether `format` was probed with every bit of `flags` supported.
    pub fn format_supports(&self, format: u32, flags: u32) -> bool {
        self.formats.get(&format).is_some_and(|have| have & flags == flags)
    }

    /// Correct what the driver reported using `table`, once, at probe time.
    /// Returns how many entries applied.
    pub fn apply_workarounds(&mut self, table: &[Workaround]) -> usize {
        let mut applied = 0;
        for w in table {
            if w.matches(&self.adapter) {
                (w.fix)(self);
                self.workarounds.push(w.id);
                applied += 1;
            }
        }
        applied
    }

    /// The device's figures as the run digest shows them (`cargo xtask`
    /// reads the line they are logged in): `n/a` where the device did not
    /// say.
    pub fn digest(&self) -> String {
        let n = |v: Option<u8>| v.map_or_else(|| "n/a".to_owned(), |v| v.to_string());
        format!(
            "wave {}, binding tier {}, mesh tier {}, shader model {}",
            self.wave.map_or_else(|| "n/a".to_owned(), |w| format!("{}-{}", w.min, w.max)),
            n(self.binding_tier),
            n(self.mesh_tier),
            self.shader_model.map_or_else(|| "n/a".to_owned(), |m| format!("{:#x}", m.0)),
        )
    }

    /// One line for the log: what was found, what is unknown, who the
    /// adapter is (data, never a branch).
    pub fn summary(&self) -> String {
        fn o<T: fmt::Display>(v: Option<T>) -> String {
            v.map_or_else(|| "?".into(), |v| v.to_string())
        }
        format!(
            "{} (vendor {:#06x}, device {:#06x}{}): waves {}, SM {}, binding tier {}, \
             tiled tier {}, VA bits per resource {}, mesh tier {}, UMA {}, GPU upload heaps {}, budget {}, \
             existing heaps {:?}, unified memory {:?}, workarounds {:?}",
            self.adapter.name,
            self.adapter.vendor_id,
            self.adapter.device_id,
            if self.adapter.software { ", software" } else { "" },
            self.wave.map_or_else(|| "?".into(), |w| format!("{}..{}", w.min, w.max)),
            self.shader_model.map_or_else(|| "?".into(), |m| format!("{:#x}", m.0)),
            o(self.binding_tier),
            o(self.tiled_tier),
            o(self.va_bits_per_resource),
            o(self.mesh_tier),
            o(self.uma),
            o(self.gpu_upload_heap),
            o(self.memory.budget),
            self.existing_heaps,
            self.unified_memory,
            self.workarounds,
        )
    }
}

/// A clean refusal: what the host lacks, what was needed, what it has. Its
/// `Display` is the log line; it names no vendor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub feature: &'static str,
    pub need: String,
    pub have: String,
}

impl Refusal {
    pub(crate) fn new(feature: &'static str, need: impl Into<String>, have: impl Into<String>) -> Self {
        Self { feature, need: need.into(), have: have.into() }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the host GPU lacks {}: needs {}, has {}", self.feature, self.need, self.have)
    }
}

/// A known driver bug, corrected in the caps. Every entry names the bug and a
/// bounded driver range: an entry without both is rejected by a test.
pub struct Workaround {
    pub id: &'static str,
    pub vendor_id: u32,
    /// Matches this device only, or every device of the vendor.
    pub device_id: Option<u32>,
    /// Matches driver versions in `[from, below)`; both bounds required.
    pub driver_from: u64,
    pub driver_below: u64,
    /// The bug, with a reference a reader can follow.
    pub bug: &'static str,
    /// Overwrites the wrong field (for example clears a feature the driver
    /// claims but breaks).
    pub fix: fn(&mut Caps),
}

impl Workaround {
    fn matches(&self, a: &AdapterInfo) -> bool {
        a.vendor_id == self.vendor_id
            && self.device_id.is_none_or(|d| d == a.device_id)
            && a.driver_version.is_some_and(|v| (self.driver_from..self.driver_below).contains(&v))
    }
}

/// Known bugs. Empty until a real device is seen to lie: add an entry with
/// its evidence (`docs/gpus.md`).
pub static WORKAROUNDS: &[Workaround] = &[];

/// Whether native Vulkan graphics is the active backend (env-gated).
pub fn native_graphics_active() -> bool {
    std::env::var("VICTORY_NATIVE_VK_GRAPHICS").ok().as_deref() == Some("1")
}
