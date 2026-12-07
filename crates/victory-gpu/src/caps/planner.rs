//! Pure planners: `&Caps` in, a decision out. No vendor, no driver, no GPU.
//!
//! Rules every planner here follows (a test enforces the first two):
//! 1. Unknown (`None`) is "not supported", never a guess.
//! 2. A better device never gets a worse plan: tiers are compared with
//!    `>=`, never `==`.
//! 3. A refusal carries what was needed and what the host has.

use super::{Caps, DirtyTracker, DiscardMode, ExistingHeaps, Refusal, ShaderModel};

/// Lane counts a shader needs to give the same results as on the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaveNeed {
    /// The shader does not depend on how many lanes a wave has.
    Any,
    /// It needs a wave of `min` to `max` lanes (the console's wave64
    /// programs: 64 to 64).
    Lanes {
        min: u32,
        max: u32,
        /// The stage can pin a wave size (`[WaveSize]`: compute, mesh and
        /// amplification shaders only).
        pinnable: bool,
    },
}

/// How to run a shader that has a [`WaveNeed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WavePlan {
    /// The host's wave size is what the shader needs; nothing to ask for.
    Native,
    /// The host can run several sizes: pin this one (`[WaveSize(n)]`,
    /// shader model 6.6).
    Pinned(u32),
    Refuse(Refusal),
}

/// Which wave size serves `need` on this host.
pub fn wave_plan(caps: &Caps, need: WaveNeed) -> WavePlan {
    let WaveNeed::Lanes { min, max, pinnable } = need else {
        return WavePlan::Native;
    };
    let wanted = format!("waves of {min} to {max} lanes");
    let Some(host) = caps.wave else {
        return WavePlan::Refuse(Refusal::new("wave size", wanted, "unknown"));
    };
    let have = format!("{} to {}", host.min, host.max);
    let (lo, hi) = (min.max(host.min), max.min(host.max));
    if lo > hi {
        return WavePlan::Refuse(Refusal::new("wave size", wanted, have));
    }
    if host.min == host.max {
        return WavePlan::Native;
    }
    // Any size the host may pick is acceptable: nothing to ask for.
    if min <= host.min && host.max <= max {
        return WavePlan::Native;
    }
    // The host picks its own size within a range: only a pin is sure.
    if !pinnable {
        return WavePlan::Refuse(Refusal::new(
            "a wave size this stage can pin",
            format!("{wanted}, host range {have}"),
            "no pinning in this stage",
        ));
    }
    if caps.shader_model.is_none_or(|m| m < ShaderModel::SM6_6) {
        return WavePlan::Refuse(Refusal::new(
            "wave size pinning (shader model 6.6)",
            format!("{wanted}, host range {have}"),
            caps.shader_model.map_or_else(|| "unknown".into(), |m| format!("{:#x}", m.0)),
        ));
    }
    // Sizes are powers of two: the largest one inside the overlap.
    match (lo..=hi).rev().find(|n| n.is_power_of_two()) {
        Some(n) => WavePlan::Pinned(n),
        None => WavePlan::Refuse(Refusal::new("wave size", wanted, have)),
    }
}

/// Whether a console wave of 64 must be asked for as waves of 64: the host
/// cannot run waves of 32 (so two of them cannot stand in for one) and can run
/// 64. When false (also with an unknown range), a program the translator can
/// place runs as two waves of 32, which any host that offers 32 lanes takes.
pub fn wave64_native(caps: &Caps) -> bool {
    caps.wave.is_some_and(|w| w.min > 32 && w.max >= 64)
}

/// Whether pixel shaders may read `SV_Barycentrics`: a translated program
/// that does is refused where they may not.
pub fn barycentrics(caps: &Caps) -> bool {
    caps.barycentrics == Some(true)
}

/// Whether shaders may compute in double precision: a translated program
/// that does is refused where they may not.
pub fn doubles(caps: &Caps) -> bool {
    caps.doubles == Some(true)
}

/// Whether sampling with a least-level clamp is native (tiled resources
/// tier 2 or better).
pub fn min_lod_clamp(caps: &Caps) -> bool {
    caps.tiled_tier.is_some_and(|t| t >= 2)
}

/// Whether host textures may be reserved, their levels backed only once the
/// title maps them (`crate::resource::tiles`): tiled resources tier 2 or
/// better, where reading a tile not mapped returns zeros and writing one
/// does nothing; below, reading one is undefined and textures are
/// committed whole.
pub fn reserved_textures(caps: &Caps) -> bool {
    caps.tiled_tier.is_some_and(|t| t >= 2)
}

/// Address bits of the title's GPU addresses (all below 2^40).
pub const TITLE_ADDRESS_BITS: u8 = 40;

/// Whether one reserved buffer can be the title's whole GPU address space
/// (`memory-model-choice`, "Reserved buffer"): a resource may span
/// [`TITLE_ADDRESS_BITS`], and tiles left unmapped read zeros (tier 2, as
/// [`reserved_textures`]). A device that does not say how many bits is
/// refused.
pub fn reserved_address_space(caps: &Caps) -> Result<(), Refusal> {
    let bits = caps.va_bits_per_resource.unwrap_or(0);
    if bits < TITLE_ADDRESS_BITS {
        let have = caps.va_bits_per_resource.map_or_else(|| "unknown".into(), |b| b.to_string());
        return Err(Refusal::new("address bits per resource", TITLE_ADDRESS_BITS.to_string(), have));
    }
    if !reserved_textures(caps) {
        let have = caps.tiled_tier.map_or_else(|| "unknown".into(), |t| t.to_string());
        return Err(Refusal::new("tiled resources tier", "2", have));
    }
    Ok(())
}

/// Whether the host runs mesh shaders as translated ones need them (mesh
/// shader tier 1 and shader model 6.6).
pub fn mesh_shaders(caps: &Caps) -> bool {
    caps.mesh_tier.is_some_and(|t| t >= 1) && caps.shader_model.is_some_and(|m| m >= ShaderModel::SM6_6)
}

/// Whether 64-bit atomics work on typed resources reached through the
/// descriptor heap (both caps must say so).
pub fn atomics64_heap(caps: &Caps) -> bool {
    caps.typed_atomics64 == Some(true) && caps.heap_atomics64 == Some(true)
}

/// Whether a sampler may filter anisotropically with point mip selection;
/// where not, translated samplers take the nearest filter the host has.
pub fn aniso_point_mip(caps: &Caps) -> bool {
    caps.aniso_point_mip == Some(true)
}

/// Whether host copies of title memory go in video memory the CPU maps
/// (`crate::upload`): the device offers GPU upload heaps and has video
/// memory of its own. On a UMA part that heap is system memory anyway, and
/// the copies keep the write-back pages the CPU reads fast.
pub fn gpu_upload_copies(caps: &Caps) -> bool {
    caps.gpu_upload_heap == Some(true) && caps.uma == Some(false)
}

/// How title memory is the card driver's own (`crate::um`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnifiedMemoryPlan {
    /// Pages of title memory move between system and video memory as they
    /// are used; otherwise each pool stays where it was made.
    pub paging: bool,
    /// Bytes of video memory title pools may take; 0 keeps them all in
    /// system memory the card reads over the bus.
    pub card_room: u64,
}

/// Whether title memory can be the card driver's own memory, shown to the
/// title at its addresses and used by the card at the same ones, with no
/// host copy. Needs the driver's alias at an address of ours, the title's
/// address range taken as card addresses, and the device opening that range
/// as heaps (`existing_heaps`), which is how D3D12 reaches it.
pub fn unified_memory(caps: &Caps) -> Result<UnifiedMemoryPlan, Refusal> {
    let Some(um) = caps.unified_memory else {
        return Err(Refusal::new("a title-memory alias in the card driver", "one", "none"));
    };
    if !um.shows_at_address {
        return Err(Refusal::new("driver memory shown at an address of ours", "yes", "no"));
    }
    if !um.takes_title_space {
        return Err(Refusal::new("the title's address range as card addresses", "yes", "no"));
    }
    if caps.existing_heaps == ExistingHeaps::None {
        return Err(Refusal::new("existing memory opened as a heap", "Whole or Part", "None"));
    }
    Ok(UnifiedMemoryPlan { paging: um.moves_pages, card_room: um.card_room.unwrap_or(0) })
}

/// Whether translated shaders can reach their descriptors. All of them index
/// the descriptor heaps directly (SM 6.6 `ResourceDescriptorHeap`, root
/// signatures flagged heap-directly-indexed), which D3D12 guarantees only
/// with shader model 6.6 and resource binding tier 3 together (DirectX-Specs,
/// "HLSL Dynamic Resources"). There is no fallback binding path.
pub fn heap_indexing(caps: &Caps) -> Result<(), Refusal> {
    if caps.shader_model.is_some_and(|m| m >= ShaderModel::SM6_6) && caps.binding_tier.is_some_and(|t| t >= 3) {
        return Ok(());
    }
    Err(Refusal::new(
        "heap-indexed descriptors",
        "shader model 6.6 and resource binding tier 3",
        format!(
            "shader model {}, binding tier {}",
            caps.shader_model.map_or_else(|| "unknown".into(), |m| format!("{:#x}", m.0)),
            caps.binding_tier.map_or_else(|| "unknown".into(), |t| t.to_string()),
        ),
    ))
}

/// How much the binding model allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingClass {
    /// Tier 3: no limit on the descriptors a table may span.
    Bindless,
    /// Tier 2: unbounded SRV tables, bounded CBV/UAV counts.
    Tables,
    /// Tier 1, or unknown: fixed counts per stage; assume the least.
    Slots,
}

/// What descriptor heap and root signature code may rely on. Limits are the
/// D3D12 specification's per tier; a driver may allow more, never less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingPlan {
    pub class: BindingClass,
    /// Views in one shader-visible heap the tier guarantees; `None`: the
    /// tier sets no bound, so try the size wanted and treat a creation
    /// failure as the refusal.
    pub max_views: Option<u32>,
    /// Samplers in one shader-visible heap (every tier).
    pub max_samplers: u32,
}

pub fn binding_plan(caps: &Caps) -> BindingPlan {
    match caps.binding_tier {
        Some(t) if t >= 3 => BindingPlan {
            class: BindingClass::Bindless,
            max_views: None,
            max_samplers: 2048,
        },
        Some(2) => BindingPlan {
            class: BindingClass::Tables,
            max_views: Some(1_000_000),
            max_samplers: 2048,
        },
        _ => BindingPlan {
            class: BindingClass::Slots,
            max_views: Some(1_000_000),
            max_samplers: 2048,
        },
    }
}

/// Where a memory budget came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetSource {
    /// The OS's budget for this process.
    Queried,
    /// Dedicated video memory (a discrete card, query failed).
    Dedicated,
    /// Half the shared memory (a UMA part, query failed).
    SharedHalf,
    /// Nothing known: [`FALLBACK_BUDGET`].
    Fallback,
}

/// The budget when the adapter reports nothing (a guess).
pub const FALLBACK_BUDGET: u64 = 4 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPlan {
    pub budget: u64,
    pub source: BudgetSource,
}

/// The video memory budget at device creation. A UMA part's dedicated figure
/// (often 128 MiB) is not its memory: its shared figure is.
pub fn memory_plan(caps: &Caps) -> MemoryPlan {
    let m = &caps.memory;
    let plan = |budget, source| MemoryPlan { budget, source };
    if let Some(b) = m.budget.filter(|&b| b > 0) {
        return plan(b, BudgetSource::Queried);
    }
    if caps.uma == Some(true) && m.shared > 0 {
        return plan(m.shared / 2, BudgetSource::SharedHalf);
    }
    if caps.uma == Some(false) && m.dedicated > 0 {
        return plan(m.dedicated, BudgetSource::Dedicated);
    }
    // UMA unknown: the larger figure (a small dedicated one may be a UMA
    // part's window, not its memory).
    if caps.uma.is_none() && m.dedicated > m.shared / 2 {
        return plan(m.dedicated, BudgetSource::Dedicated);
    }
    if m.shared > 0 {
        return plan(m.shared / 2, BudgetSource::SharedHalf);
    }
    plan(FALLBACK_BUDGET, BudgetSource::Fallback)
}

/// The first of `candidates` (`(DXGI_FORMAT, required support bits)`) the
/// host supports; the order is the preference, the last is the fallback.
pub fn format_choice(caps: &Caps, candidates: &[(u32, u32)]) -> Result<u32, Refusal> {
    candidates
        .iter()
        .find(|&&(f, flags)| caps.format_supports(f, flags))
        .map(|&(f, _)| f)
        .ok_or_else(|| {
            Refusal::new(
                "a usable format",
                format!("one of {:?}", candidates.iter().map(|c| c.0).collect::<Vec<_>>()),
                "none probed as supported",
            )
        })
}

/// Top-level GPU graphics backend selected by [`backend_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// Standard D3D12 backend (native Windows or Wine/vkd3d-proton).
    D3D12,
    /// Native Vulkan backend (Phase 3, bypassing vkd3d-proton).
    VulkanNative,
}

/// The native Vulkan backend when the run asked for it and the probed
/// Vulkan device covers what it needs (64-bit buffer device addresses,
/// sparse buffers and 2D images, `shaderInt64`, dynamic rendering); D3D12
/// otherwise. One backend serves the whole run: what the Vulkan backend
/// cannot serve it refuses and counts, it never hands to D3D12.
pub fn backend_plan(caps: &Caps) -> BackendKind {
    if caps.vulkan_requested
        && caps.vulkan_native.is_some_and(|v| {
            v.buffer_device_address
                && v.sparse_residency_buffer
                && v.sparse_residency_image_2d
                && v.shader_int64
                && v.dynamic_rendering
        })
    {
        BackendKind::VulkanNative
    } else {
        BackendKind::D3D12
    }
}

/// How the GPU addresses the Title VMM's 40-bit virtual address space.
/// Ordered from weakest fallback to fastest hardware tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryBackendTier {
    /// Tier 3: bounded software page table (`memory.rs`) over single-home heaps.
    SoftwareTable,
    /// Tier 2: one `2^40` D3D12 reserved buffer (`CreateReservedResource` + batched `UpdateTileMappings`).
    ReservedBuffer,
    /// Tier 1: native hardware VA (Vulkan BDA/sparse, patched RADV alias, or true UMA).
    UnifiedNative,
}

/// Complete memory-management plan derived purely from [`Caps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryBackendPlan {
    pub tier: MemoryBackendTier,
    pub sparse_tile_pool: bool,
    pub rebar_direct_wc: bool,
    pub native_swizzle: bool,
    pub dirty_tracking: DirtyTracker,
    pub discard_pages: DiscardMode,
}

/// Selects the Title VMM backing tier and OS/hardware fast paths from [`Caps`].
pub fn memory_backend(caps: &Caps) -> MemoryBackendPlan {
    let vulkan_ok = backend_plan(caps) == BackendKind::VulkanNative;
    let um_ok = unified_memory(caps).is_ok();
    let tier = if vulkan_ok || um_ok {
        MemoryBackendTier::UnifiedNative
    } else if reserved_address_space(caps).is_ok() {
        MemoryBackendTier::ReservedBuffer
    } else {
        MemoryBackendTier::SoftwareTable
    };
    let native_swizzle =
        caps.native_swizzle == Some(true) || caps.vulkan_native.is_some_and(|v| v.native_swizzle);
    let sparse_tile_pool = reserved_textures(caps) || vulkan_ok;
    let rebar_direct_wc = gpu_upload_copies(caps) || um_ok || vulkan_ok;
    MemoryBackendPlan {
        tier,
        sparse_tile_pool,
        rebar_direct_wc,
        native_swizzle,
        dirty_tracking: caps.os_memory.dirty_tracking,
        discard_pages: caps.os_memory.discard_pages,
    }
}

/// How sampled console textures are stored in VRAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TextureStoragePlan {
    /// Fallback: whole committed host textures.
    Committed,
    /// Universal baseline (Tiled Tier 2+ / Vulkan sparse): reserved/sparse
    /// textures backed by one budgeted VRAM tile pool (NULL unmap = 0).
    SparseTilePool,
    /// Hardware/driver fast path: zero-copy native 64 KiB swizzle sampling.
    NativeSwizzle,
}

pub fn texture_storage_plan(caps: &Caps) -> TextureStoragePlan {
    let m = memory_backend(caps);
    if m.native_swizzle {
        TextureStoragePlan::NativeSwizzle
    } else if m.sparse_tile_pool {
        TextureStoragePlan::SparseTilePool
    } else {
        TextureStoragePlan::Committed
    }
}

/// What the native Vulkan graphics path may bind, derived purely from [`Caps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsBindPlan {
    /// The native Vulkan backend draws ([`backend_plan`] is `VulkanNative`).
    pub enabled: bool,
    /// How many sampled images one shader stage may read (`maxPerStageDescriptorSampledImages`).
    pub max_per_stage_sampled_images: u32,
    /// How many sampled images one descriptor set may hold (`maxDescriptorSetSampledImages`).
    pub max_descriptor_set_sampled_images: u32,
}

/// Selects the native Vulkan graphics path and its SRV limits from [`Caps`].
///
/// `enabled` follows [`backend_plan`]. The SRV counts come from the probed
/// `VulkanCaps` limits; `0` means unknown, which callers treat as "no
/// multi-SRV" and refuse the draw.
pub fn graphics_bind_plan(caps: &Caps) -> GraphicsBindPlan {
    let enabled = backend_plan(caps) == BackendKind::VulkanNative;
    let v = caps.vulkan_native;
    GraphicsBindPlan {
        enabled,
        max_per_stage_sampled_images: v.map_or(0, |v| v.max_per_stage_descriptor_sampled_images),
        max_descriptor_set_sampled_images: v.map_or(0, |v| v.max_descriptor_set_sampled_images),
    }
}
