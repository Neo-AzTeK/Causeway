//! Heaps, committed and placed resources, and resource sizes.
//!
//! Heaps and resources are host memory and a resource's GPU address is its
//! CPU address, as on the console; textures also get a host copy, and
//! buffers a host copy when a draw reads them (`shadow`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;
use std::ptr::NonNull;

use victory_formats::texture;

use crate::object::{
    self, E_INVALIDARG, E_OUTOFMEMORY, HEAP, HRESULT, Iid, Object, RESOURCE, S_OK, Table, This,
    guid,
};

/// The interfaces every device child also answers for.
pub(crate) const PAGEABLE_IIDS: [Iid; 3] = [
    guid(
        0x63ee58fb,
        0x1268,
        0x4835,
        [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6],
    ),
    guid(
        0x905db94b,
        0xa00c,
        0x4140,
        [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57],
    ),
    guid(
        0xc4fec28f,
        0x7966,
        0x4e95,
        [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8],
    ),
];
const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x6b3b2502,
        0x6e51,
        0x45b3,
        [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];
const RESOURCE_IIDS: [Iid; 4] = [
    guid(
        0x696442be,
        0xa72e,
        0x4059,
        [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

const KIB_64: u64 = 64 << 10;
const MIB_4: u64 = 4 << 20;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapProperties {
    kind: u32,
    cpu_pages: u32,
    pool: u32,
    creation_nodes: u32,
    visible_nodes: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeapDesc {
    size: u64,
    properties: HeapProperties,
    alignment: u64,
    flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ResourceDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationInfo {
    size: u64,
    alignment: u64,
}

const _: () = assert!(size_of::<HeapProperties>() == 20);
const _: () = assert!(size_of::<HeapDesc>() == 48);
const _: () = assert!(size_of::<ResourceDesc>() == 56);

const BUFFER: u32 = 1;
const TEXTURE_3D: u32 = 4;

/// Bytes per element and the element's width in texels (4 for block
/// compression), by DXGI format number. `None` for 1-bit and video
/// formats. The console adds 116/117 (10-bit float color), 118-120 (16-bit
/// depth with 8-bit stencil, two planes: 3 bytes per texel), 189 (signed
/// 10-bit color), 190 (two 4-bit channels) and 191 (24/8 color).
pub(crate) fn element(format: u32) -> Option<(u64, u64)> {
    Some(match format {
        1..=4 => (16, 1),
        5..=8 => (12, 1),
        9..=22 => (8, 1),
        23..=47 | 67 | 87..=93 | 116 | 117 | 189 | 191 => (4, 1),
        118..=120 => (3, 1),
        48..=59 | 68 | 69 | 85 | 86 | 115 => (2, 1),
        60..=65 | 190 => (1, 1),
        70..=72 | 79..=81 => (8, 4),
        73..=78 | 82..=84 | 94..=99 => (16, 4),
        _ => return None,
    })
}

/// A texture's layout in console memory, as the console's layout library
/// gives it (`victory-hle`'s `xg` serves the same): the description's
/// layout field is `0x100 | swizzle mode`, 1 linear, 0 the library's pick.
pub(crate) fn texture_layout(desc: &ResourceDesc) -> Option<texture::Texture> {
    use texture::{Dimension, Swizzle, TextureDesc};
    const TEXTURE_1D: u32 = 2;
    const TEXTURE_2D: u32 = 3;
    const RENDER_TARGET: u32 = 1;
    const DEPTH: u32 = 2;
    let dimension = match desc.dimension {
        TEXTURE_1D => Dimension::Tex1d,
        TEXTURE_2D => Dimension::Tex2d,
        TEXTURE_3D => Dimension::Tex3d,
        _ => return None,
    };
    let swizzle = match desc.layout {
        0 if dimension == Dimension::Tex1d => Swizzle::LINEAR,
        0 if desc.flags & DEPTH != 0 => Swizzle::SW_64KB_Z_X,
        0 if desc.flags & RENDER_TARGET != 0 => Swizzle::SW_64KB_R_X,
        0 => Swizzle::SW_4KB_S,
        1 => Swizzle::LINEAR,
        l if l & !0xff == 0x100 => Swizzle(l & 0xff),
        _ => return None,
    };
    texture::Texture::new(&TextureDesc {
        dimension,
        width: u32::try_from(desc.width).ok()?,
        height: desc.height,
        depth_or_array: u32::from(desc.depth_or_array_size),
        mips: u32::from(desc.mip_levels),
        format: desc.format,
        samples: desc.sample_count.max(1),
        swizzle,
    })
    .ok()
}

/// Bytes and alignment a resource takes: buffers their width (64 KiB
/// aligned), textures their console layout (formats it does not know:
/// every mip of every array slice and sample, packed, 64 KiB aligned),
/// rounded up to the alignment.
fn footprint(desc: &ResourceDesc) -> Option<AllocationInfo> {
    if desc.dimension != BUFFER
        && let Some(t) = texture_layout(desc)
    {
        // As the console: the layout's own alignment unless more is asked
        // (4 KiB for 4 KiB modes, where PC says 64 KiB). The title keeps these sizes in its texture tables, and its streaming
        // asserts when they disagree with the streamed layout.
        let alignment = desc.alignment.max(t.alignment);
        if !alignment.is_power_of_two() {
            return None;
        }
        return Some(AllocationInfo {
            size: t.size.checked_next_multiple_of(alignment)?,
            alignment,
        });
    }
    let bytes = if desc.dimension == BUFFER {
        desc.width
    } else {
        let (element, block) = element(desc.format)?;
        let (depth, slices) = if desc.dimension == TEXTURE_3D {
            (u64::from(desc.depth_or_array_size), 1)
        } else {
            (1, u64::from(desc.depth_or_array_size))
        };
        let height = u64::from(desc.height);
        let mips = mip_count(desc);
        let mut chain = 0u64;
        for mip in 0..mips.min(64) {
            let w = (desc.width >> mip).max(1).div_ceil(block);
            let h = (height >> mip).max(1).div_ceil(block);
            let d = (depth >> mip).max(1);
            chain = chain.checked_add(w.checked_mul(h)?.checked_mul(d)?.checked_mul(element)?)?;
        }
        chain
            .checked_mul(slices)?
            .checked_mul(u64::from(desc.sample_count.max(1)))?
    };
    if bytes == 0 {
        return None;
    }
    let minimum = if desc.sample_count > 1 { MIB_4 } else { KIB_64 };
    let alignment = desc.alignment.max(minimum);
    if !alignment.is_power_of_two() {
        return None;
    }
    Some(AllocationInfo {
        size: bytes.checked_next_multiple_of(KIB_64)?,
        alignment,
    })
}

/// A format as the host has it. The console's 16-bit depth with stencil
/// (and its typeless views) has no PC format: the 24-bit ones stand in.
/// Safely detiles mip 0 of a 2D title texture into linear bytes for Vulkan SRV
/// upload, returning `(width, height, vk_format, linear_bytes)`.
#[cfg(windows)]
pub(crate) fn detile_mip0(resource: This) -> Option<(u32, u32, ash::vk::Format, Vec<u8>)> {
    let (ptr, desc) = texture_memory(resource)?;
    let (vk_fmt, block_dim, block_bytes) = crate::vk::dxgi_to_vk_format(pc_format(desc.format))?;
    let tex = texture_layout(&desc)?;
    let plane = tex.planes.first()?;
    let tiled_len = usize::try_from(plane.layout.size).ok()?;
    if tiled_len == 0 || !crate::texture::committed(ptr as *const u8, tiled_len) {
        return None;
    }
    let (tw, th) = (desc.width as u32, desc.height);
    let blocks_x = tw.div_ceil(block_dim) as usize;
    let blocks_y = th.div_ceil(block_dim) as usize;
    let row_pitch = blocks_x.saturating_mul(block_bytes as usize);
    let lin_len = row_pitch.saturating_mul(blocks_y);
    if lin_len == 0 {
        return None;
    }
    let mut linear = vec![0u8; lin_len];
    // SAFETY: `committed(ptr, tiled_len)` verified readable memory.
    let tiled = unsafe { std::slice::from_raw_parts(ptr as *const u8, tiled_len) };
    plane
        .layout
        .detile(tiled, 0, 0, &mut linear, row_pitch, lin_len)
        .ok()?;
    Some((tw, th, vk_fmt, linear))
}

pub(crate) fn pc_format(format: u32) -> u32 {
    match format {
        118 => 45,
        119 => 46,
        120 => 47,
        other => other,
    }
}

/// Writable stand-ins: (a format the host may lack rendering to or writing,
/// one it may have both for that holds what the first does). A texture the
/// title renders to or writes in the first is made in the second where the
/// host needs it; its views and targets take the stand-in. On NVIDIA: the
/// console's R9G9B9E5 final colour (no rendering, no writes), and its
/// B5G5R5A1 (no unordered access), which compute shaders write and later
/// passes read; with its writes dropped they read zeros.
/// A stand-in keeps at least as many mantissa bits as the format it stands
/// for, so its stand-in is R16G16B16A16 float (10 bits) for R9G9B9E5's 9.
/// R11G11B10's 6 and 5 bits were seen to give hard steps in the dark parts
/// of the upscaled picture; that they are the cause is not yet shown.
/// shortcut: the texture's bytes are the stand-in's, so what the title
/// reads of them on the CPU, uploads into it, or copies between it and a
/// texture of the first format is wrong or left out; B5G5R5A1 keeps more
/// bits than the console would (its 1-bit alpha does not round).
const STAND_INS: [(u32, u32); 2] = [(67, 10), (86, 28)];

/// The format the host makes a texture the title renders to or writes in
/// `format` in: its stand-in ([`STAND_INS`]) where the host has rendering
/// or unordered access to the stand-in and lacks one for `format`, else
/// `format`.
pub(crate) fn written_format(format: u32) -> u32 {
    active_stand_ins()
        .iter()
        .find(|&&(f, _)| f == format)
        .map_or(format, |&(_, s)| s)
}

/// Whether one of `a`, `b` is a format and the other its stand-in in use
/// (no copy between them is valid on the host).
pub(crate) fn mixes_stand_in(a: u32, b: u32) -> bool {
    active_stand_ins()
        .iter()
        .any(|&(f, s)| (a, b) == (f, s) || (a, b) == (s, f))
}

/// The [`STAND_INS`] this host needs, found once.
fn active_stand_ins() -> &'static [(u32, u32)] {
    static ACTIVE: std::sync::OnceLock<Vec<(u32, u32)>> = std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| {
        #[cfg(windows)]
        if let Some(host) = crate::host::host() {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
            let both = TARGET | UNORDERED;
            let takes = |f: u32| {
                let support =
                    crate::caps::per_resource::format_support(&host.device, DXGI_FORMAT(f as i32));
                flags_the_format_takes(support, both)
            };
            let needed = stand_ins_needed(&STAND_INS, takes);
            // Which formats the host renders to or writes (1 rendering,
            // 4 unordered access) decides the frame's final colour on some
            // adapters: said once.
            let kept: Vec<(u32, u32, u32)> = STAND_INS
                .iter()
                .map(|&(f, s)| (f, takes(f), takes(s)))
                .collect();
            tracing::info!(
                ?needed,
                ?kept,
                "writable stand-ins (format, its uses, the stand-in's uses)"
            );
            return needed;
        }
        tracing::warn!("writable stand-ins asked before the host device: none");
        Vec::new()
    })
}

/// The pairs of `pairs` whose first format lacks a use of both
/// (rendering, unordered access) that its stand-in has; `takes` gives
/// the uses a format keeps of both.
fn stand_ins_needed(pairs: &[(u32, u32)], takes: impl Fn(u32) -> u32) -> Vec<(u32, u32)> {
    const BOTH: u32 = 1 | 4; // rendering, unordered access
    pairs
        .iter()
        .copied()
        .filter(|&(f, s)| takes(f) != BOTH && takes(s) == BOTH)
        .collect()
}

/// The typeless format of a format's family (itself if it has none).
pub(crate) fn family(format: u32) -> u32 {
    const FAMILIES: [(u32, u32); 22] = [
        (1, 4),
        (5, 8),
        (9, 14),
        (15, 18),
        (19, 22),
        (23, 25),
        (27, 32),
        (33, 38),
        (39, 43),
        (44, 47),
        (48, 52),
        (53, 59),
        (60, 64),
        (70, 72),
        (73, 75),
        (76, 78),
        (79, 81),
        (82, 84),
        (90, 91),
        (92, 93),
        (94, 96),
        (97, 99),
    ];
    match format {
        87 => 90,
        88 => 92,
        f => FAMILIES
            .iter()
            .find(|&&(first, last)| (first..=last).contains(&f))
            .map_or(f, |&(first, _)| first),
    }
}

/// sRGB formats and their linear twins.
pub(crate) const SRGB: [(u32, u32); 3] = [(29, 28), (91, 87), (93, 88)];

/// The format a view of a title texture must name when its host copy is
/// typeless (see [`DEPTH_FORMATS`], [`SRGB`]): the title's own; `None` if
/// the host copy is typed.
pub(crate) fn view_format(this: This) -> Option<u32> {
    let own = pc_format(resource(this).desc.format);
    let host = host_resource(this)?;
    // SAFETY: a live resource.
    let format = unsafe { host.GetDesc() }.Format.0 as u32;
    // A written stand-in is typed: its own format views it.
    (format != own && format != written_format(own)).then_some(own)
}

/// Depth formats with their typeless family: depth textures that shaders
/// read are made typeless on the host, which only allows views of
/// typeless depth resources.
pub(crate) const DEPTH_FORMATS: [(u32, u32); 4] = [(20, 19), (40, 39), (45, 44), (55, 53)];

/// Mip levels, the full chain for 0.
fn mip_count(desc: &ResourceDesc) -> u32 {
    let depth = if desc.dimension == TEXTURE_3D {
        u64::from(desc.depth_or_array_size)
    } else {
        1
    };
    match desc.mip_levels {
        0 => {
            64 - desc
                .width
                .max(u64::from(desc.height))
                .max(depth)
                .max(1)
                .leading_zeros()
        }
        n => u32::from(n),
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlacedFootprint {
    pub(crate) offset: u64,
    pub(crate) format: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) depth: u32,
    pub(crate) row_pitch: u32,
}

impl PlacedFootprint {
    /// The bytes it spans in a buffer: every row pitched but the last.
    pub(crate) fn bytes(&self) -> Option<u64> {
        let (element, block) = element(self.format)?;
        let lines = u64::from(self.height).div_ceil(block) * u64::from(self.depth);
        let last = u64::from(self.width).div_ceil(block) * element;
        Some(u64::from(self.row_pitch) * lines.saturating_sub(1) + last)
    }
}
const _: () = assert!(size_of::<PlacedFootprint>() == 32);

const NO_FOOTPRINT: PlacedFootprint = PlacedFootprint {
    offset: u64::MAX,
    format: 0,
    width: 0,
    height: 0,
    depth: 0,
    row_pitch: 0,
};

/// One subresource's upload footprint (offset 0), row count and unpadded row size.
fn subresource(desc: &ResourceDesc, index: u32) -> Option<(PlacedFootprint, u32, u64)> {
    const PITCH: u64 = 256;
    if desc.dimension == BUFFER {
        let footprint = PlacedFootprint {
            offset: 0,
            format: 0,
            width: u32::try_from(desc.width).ok()?,
            height: 1,
            depth: 1,
            row_pitch: u32::try_from(desc.width.next_multiple_of(PITCH)).ok()?,
        };
        return (index == 0).then_some((footprint, 1, desc.width));
    }
    let mips = mip_count(desc);
    let slices = if desc.dimension == TEXTURE_3D {
        1
    } else {
        u32::from(desc.depth_or_array_size).max(1)
    };
    let mip = index % mips;
    let plane = index / mips / slices;
    let depth_stencil = matches!(desc.format, 19..=22 | 44..=47);
    // Each plane contains all the mip levels and array slices. Depth and
    // stencil copies use separate formats and 512-byte row alignment.
    let (format, pitch_alignment) = match (depth_stencil, plane) {
        (true, 0) => (39, 512), // DXGI_FORMAT_R32_TYPELESS
        (true, 1) => (60, 512), // DXGI_FORMAT_R8_TYPELESS
        (false, 0) => (desc.format, PITCH),
        _ => return None,
    };
    let (element, block) = element(format)?;
    let width = (desc.width >> mip).max(1).next_multiple_of(block);
    let height = (u64::from(desc.height) >> mip)
        .max(1)
        .next_multiple_of(block);
    let depth = if desc.dimension == TEXTURE_3D {
        (u32::from(desc.depth_or_array_size) >> mip).max(1)
    } else {
        1
    };
    let row_size = width / block * element;
    let footprint = PlacedFootprint {
        offset: 0,
        format,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        depth,
        row_pitch: u32::try_from(row_size.next_multiple_of(pitch_alignment)).ok()?,
    };
    Some((footprint, u32::try_from(height / block).ok()?, row_size))
}

/// Places subresources at 512-byte boundaries in an upload buffer.
/// Row pitch is aligned to 512 bytes for depth/stencil planes and 256 bytes
/// otherwise. Unknown sizes give the documented all-ones values.
pub(crate) extern "system" fn copyable_footprints(
    _: This,
    desc: *const ResourceDesc,
    first: u32,
    count: u32,
    base: u64,
    layouts: *mut PlacedFootprint,
    rows: *mut u32,
    row_sizes: *mut u64,
    total: *mut u64,
) {
    const PLACEMENT: u64 = 512;
    // SAFETY: the title passes a description (null is tolerated).
    let desc = unsafe { desc.as_ref() };
    let mut end = base;
    let mut known = desc.is_some();
    for i in 0..count {
        let one = desc.and_then(|d| subresource(d, first + i));
        let (layout, row_count, row_size) = match one {
            Some((mut footprint, row_count, row_size)) => {
                footprint.offset = end.next_multiple_of(PLACEMENT);
                let pitch = u64::from(footprint.row_pitch);
                let lines = u64::from(row_count) * u64::from(footprint.depth);
                end = footprint.offset + pitch * lines.saturating_sub(1) + row_size;
                (footprint, row_count, row_size)
            }
            None => {
                known = false;
                (NO_FOOTPRINT, u32::MAX, u64::MAX)
            }
        };
        let i = i as usize;
        // SAFETY: each output is null or holds `count` entries.
        unsafe {
            if !layouts.is_null() {
                layouts.add(i).write(layout);
            }
            if !rows.is_null() {
                rows.add(i).write(row_count);
            }
            if !row_sizes.is_null() {
                row_sizes.add(i).write(row_size);
            }
        }
    }
    if !known {
        tracing::warn!(?desc, "no footprint for this resource");
    }
    if !total.is_null() {
        // SAFETY: checked non-null.
        unsafe { total.write(if known { end - base } else { u64::MAX }) };
    }
}

/// Device method: the footprint of resources placed one after another.
/// Returns a 16-byte value, through a hidden first argument. Invalid input
/// gives the documented size `u64::MAX`.
pub(crate) extern "system" fn allocation_info(
    out: *mut AllocationInfo,
    _: This,
    _visible: u32,
    count: u32,
    descs: *const ResourceDesc,
) -> *mut AllocationInfo {
    let descs = if descs.is_null() {
        &[][..]
    } else {
        // SAFETY: the title passes `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
    };
    // SAFETY: the caller passes room for the value.
    unsafe { out.write(place(descs.iter(), |_, _| ())) };
    out
}

/// The newer description: the plain one, then a sampler feedback mip
/// region (width, height, depth).
#[repr(C)]
pub(crate) struct ResourceDesc1 {
    desc: ResourceDesc,
    mip_region: [u32; 3],
}
const _: () = assert!(size_of::<ResourceDesc1>() == 72);

/// Where one resource goes in [`allocation_info2`]'s placement.
#[repr(C)]
pub(crate) struct AllocationInfo1 {
    offset: u64,
    alignment: u64,
    size: u64,
}

/// Device method 0x360 (`ID3D12Device8`): [`allocation_info`] for newer
/// descriptions, also telling where each resource goes.
pub(crate) extern "system" fn allocation_info2(
    out: *mut AllocationInfo,
    _: This,
    _visible: u32,
    count: u32,
    descs: *const ResourceDesc1,
    each: *mut AllocationInfo1,
) -> *mut AllocationInfo {
    let descs = if descs.is_null() {
        &[][..]
    } else {
        // SAFETY: the title passes `count` descriptions.
        unsafe { std::slice::from_raw_parts(descs, count as usize) }
    };
    let total = place(descs.iter().map(|d| &d.desc), |i, info| {
        if !each.is_null() {
            // SAFETY: the title passes room for `count` entries.
            unsafe { each.add(i).write(info) };
        }
    });
    // SAFETY: the caller passes room for the value.
    unsafe { out.write(total) };
    out
}

/// Resources placed one after another: the whole footprint, telling `each`
/// where every resource goes. Unknown sizes give the documented `u64::MAX`.
fn place<'a>(
    descs: impl Iterator<Item = &'a ResourceDesc>,
    mut each: impl FnMut(usize, AllocationInfo1),
) -> AllocationInfo {
    let mut total = AllocationInfo {
        size: 0,
        alignment: KIB_64,
    };
    for (i, desc) in descs.enumerate() {
        let Some(one) = footprint(desc) else {
            tracing::warn!(?desc, "no size for this resource");
            each(
                i,
                AllocationInfo1 {
                    offset: u64::MAX,
                    alignment: 0,
                    size: u64::MAX,
                },
            );
            return AllocationInfo {
                size: u64::MAX,
                alignment: 0,
            };
        };
        tracing::debug!(?desc, ?one, "allocation info");
        let offset = total.size.next_multiple_of(one.alignment);
        each(
            i,
            AllocationInfo1 {
                offset,
                alignment: one.alignment,
                size: one.size,
            },
        );
        total.size = offset + one.size;
        total.alignment = total.alignment.max(one.alignment);
    }
    total
}

/// Zeroed host memory standing in for GPU memory.
pub(crate) struct Memory {
    ptr: NonNull<u8>,
    layout: Layout,
    /// Set when the memory came from the title's allocator, with these
    /// allocation attributes (it goes back there).
    attributes: Option<u64>,
}

pub type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
pub type FreeRoutine = extern "system" fn(*mut c_void, u64);
static ALLOCATOR: std::sync::OnceLock<(AllocRoutine, FreeRoutine)> = std::sync::OnceLock::new();

/// Committed resources get their memory from the title's general
/// allocator, as on the console, where titles hook it to place graphics
/// memory themselves (the title places its back buffers in a
/// block of its own and checks they fill it). The runtime names it before
/// the device exists.
pub fn use_allocator(alloc: AllocRoutine, free: FreeRoutine) {
    let _ = ALLOCATOR.set((alloc, free));
}

/// Maps the physical pages behind one range of title memory at another,
/// `(to, from, len)` (`from` 0 unmaps); false on failure.
pub type PageMapper = fn(u64, u64, u64) -> bool;
static PAGE_MAPPER: std::sync::OnceLock<PageMapper> = std::sync::OnceLock::new();

/// The runtime's page mapper, for the queues' page-mapping copies (memory
/// is the runtime's, as on the console).
pub fn use_page_mapper(mapper: PageMapper) {
    let _ = PAGE_MAPPER.set(mapper);
}

pub(crate) fn page_mapper() -> Option<PageMapper> {
    PAGE_MAPPER.get().copied()
}

/// Allocation attributes for resource memory: allocator id, page size
/// (bits 14-15: 2 MiB pages from 2 MiB up, else 64 KiB), alignment as log2
/// (bits 24-28) and memory type (bits 29-32: write-combined for GPU-only
/// heaps, cacheable for the CPU-visible ones).
/// shortcut: the console runtime's own choice of page size and memory type
/// is not known; this is the plausible one.
fn resource_attributes(info: AllocationInfo, heap_kind: u32) -> u64 {
    const GRAPHICS_ALLOCATOR: u64 = 128 << 16;
    const DEFAULT_HEAP: u32 = 1;
    let pages: u64 = if info.size >= 2 << 20 { 2 } else { 1 };
    let memory: u64 = if heap_kind == DEFAULT_HEAP { 1 } else { 3 };
    let alignment = u64::from(info.alignment.max(1).trailing_zeros());
    GRAPHICS_ALLOCATOR | pages << 14 | alignment << 24 | memory << 29
}

impl Memory {
    /// A committed resource's memory: from the title's allocator if the
    /// runtime named one, else our own; zeroed either way.
    fn for_resource(info: AllocationInfo, heap_kind: u32) -> Result<Memory, HRESULT> {
        let Some(&(alloc, _)) = ALLOCATOR.get() else {
            return Memory::new(info);
        };
        let layout = Layout::from_size_align(info.size as usize, info.alignment as usize)
            .map_err(|_| E_INVALIDARG)?;
        let attributes = resource_attributes(info, heap_kind);
        let ptr =
            NonNull::new(alloc(layout.size(), attributes).cast::<u8>()).ok_or(E_OUTOFMEMORY)?;
        // SAFETY: the allocator handed out `size` bytes.
        unsafe { ptr.as_ptr().write_bytes(0, layout.size()) };
        Ok(Memory {
            ptr,
            layout,
            attributes: Some(attributes),
        })
    }

    /// `size` zeroed bytes aligned to `alignment` (a power of two).
    pub(crate) fn zeroed(size: u64, alignment: u64) -> Result<Memory, HRESULT> {
        Memory::new(AllocationInfo { size, alignment })
    }

    pub(crate) fn address(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    fn new(info: AllocationInfo) -> Result<Memory, HRESULT> {
        let layout = usize::try_from(info.size)
            .ok()
            .zip(usize::try_from(info.alignment).ok())
            .filter(|&(size, _)| size > 0)
            .and_then(|(size, align)| Layout::from_size_align(size, align).ok())
            .ok_or(E_INVALIDARG)?;
        // SAFETY: the size is non-zero.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or(E_OUTOFMEMORY)?;
        Ok(Memory {
            ptr,
            layout,
            attributes: None,
        })
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        match (self.attributes, ALLOCATOR.get()) {
            (Some(attributes), Some(&(_, free))) => free(self.ptr.as_ptr().cast(), attributes),
            // SAFETY: allocated in `new` with this layout.
            _ => unsafe { dealloc(self.ptr.as_ptr(), self.layout) },
        }
    }
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: HeapDesc,
    memory: Memory,
}

pub(crate) extern "system" fn create_heap(
    _: This,
    desc: *const HeapDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(
        size = desc.size,
        kind = desc.properties.kind,
        flags = format_args!("{:#x}", desc.flags),
        "heap"
    );
    if desc.alignment != 0 && !desc.alignment.is_power_of_two() {
        return E_INVALIDARG;
    }
    let info = AllocationInfo {
        size: desc.size,
        alignment: desc.alignment.max(KIB_64),
    };
    let memory = match Memory::new(info) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    let heap = Box::new(Heap {
        object: Object::new(&HEAP_FUNCTIONS),
        desc,
        memory,
    });
    object::hand_out(HEAP, heap, iid, &HEAP_IIDS, out)
}

extern "system" fn heap_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(HEAP, iid, object::is(iid, &HEAP_IIDS).then_some(this), out)
}
extern "system" fn heap_release(this: This) -> u32 {
    object::release_boxed::<Heap>(this)
}
extern "system" fn heap_desc(this: This, out: *mut HeapDesc) {
    if !out.is_null() {
        // SAFETY: `this` is a heap; the title passes room for a description.
        unsafe { out.write((*this.cast::<Heap>()).desc) };
    }
}

/// A resource's memory: its own, or a range of a heap it holds a reference
/// to.
enum Backing {
    Committed(Memory),
    Placed {
        heap: This,
        offset: u64,
    },
    /// Memory the title mapped itself, at this address.
    Address(*mut u8),
}

impl Drop for Backing {
    fn drop(&mut self) {
        if let Backing::Placed { heap, .. } = *self {
            heap_release(heap);
        }
    }
}

#[repr(C)]
struct Resource {
    object: Object,
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    /// A texture's host copy. A buffer has none here:
    /// `crate::shadow` makes and keeps buffers' copies on use.
    #[cfg(windows)]
    host: Option<std::sync::Arc<HostTexture>>,
}

/// A title texture's host copy and the state it is in. The title's barriers
/// name console states (looser than the host's), so we transition from this
/// one. Lists that use the texture hold it until they are reset: the title
/// may release a resource whose commands it recorded but not yet submitted
/// (console memory outlives the object; a host texture must outlive the
/// lists that name it).
///
/// One per texture memory: title textures at the same address with the same shape and
/// element size share it, each viewing it in its own format.
#[cfg(windows)]
pub(crate) struct HostTexture {
    /// The host resource and the formats views may take besides its own
    /// family (the castable formats the host took), made when first reached
    /// ([`HostTexture::texture`]).
    made: std::sync::OnceLock<(
        windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        Vec<u32>,
    )>,
    /// A reserved texture's tiles (`crate::tiles`), set as it is made; none
    /// for a committed one.
    tiles: std::sync::OnceLock<std::sync::Arc<crate::tiles::Tiles>>,
    /// What residency makes resident and evicts: the resource, or a
    /// reserved one's tile heaps; shared with its [`LIVE`] entry.
    pages: Pages,
    /// What it is made from, and the castable formats asked for; `None`
    /// for a texture made at once (twins).
    plan: Option<(Plan, Vec<u32>)>,
    pub(crate) state: std::sync::atomic::AtomicU32,
    /// The subresources host copies and resolves wrote: their contents are
    /// the host's, not title memory's (`crate::texture::HostWritten`).
    pub(crate) host_written: std::sync::Arc<crate::texture::HostWritten>,
    /// Its uploads from title memory (`crate::texture`), made on first use.
    pub(crate) staging: std::sync::Mutex<Option<std::sync::Arc<crate::texture::Staging>>>,
    /// A depth texture's writable twin (`crate::twin`), made with its first
    /// unordered access view; `None` inside if it has none.
    pub(crate) twin: std::sync::OnceLock<Option<crate::twin::Twin>>,
    /// Bytes it takes on the host GPU (a reserved one's grow with its tiles,
    /// under the [`RAISED`] lock); shared with its [`LIVE`] entry.
    bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// A list used it (counted once); shared with its [`LIVE`] entry.
    used: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Its [`residency`] level, raised (under its lock) and lowered from
    /// [`NORMAL`] to [`LOWERED`] by [`lower_idle`]; shared with its [`LIVE`]
    /// entry.
    residency: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// When a list or a view last reached it ([`now_ms`]); shared with its
    /// [`LIVE`] entry.
    last_used: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The title memory and console layout it was made for
    /// (`crate::levels`).
    #[cfg(feature = "diagnostics")]
    pub(crate) title: std::sync::OnceLock<(u64, victory_formats::texture::Layout)>,
}

/// Host textures in video memory only once the GPU may reach them. The
/// title makes far more textures than it draws with (streaming: 8 GB made,
/// 3 GB used), and a GPU of 8 GB pages them all over the bus. Title
/// textures are made only when first reached ([`HostTexture::texture`]: the
/// driver commits a made texture's size in system memory, resident or not),
/// and made not resident; anything handing their host resource
/// out (views, barriers, copies, lists: [`host_resource`], [`host_copy`])
/// raises them to [`LOW`], a list's use to [`NORMAL`]. Heap-indexing
/// shaders read any view of the heap, so a view is enough to need
/// residency. Raised textures are made resident before the next submission
/// runs ([`make_resident`], under the submission lock): a texture raised
/// while recording a list is resident when the list runs.
// Lowered to the lowest priority again when video memory nears the
// adapter's budget and no list reached the texture for a while, and evicted
// (made [`NOT_RESIDENT`] again) once idle long if no heap slot holds it
// ([`lower_idle`], [`heap_holds`], policy in `crate::vram`).
#[cfg(windows)]
mod residency {
    /// Not resident: made so, nothing reached it yet.
    pub(super) const NOT_RESIDENT: u8 = 0;
    /// Resident at the lowest priority, lowered there from [`NORMAL`]
    /// because no list reached it for a while (`lower_idle`), and nothing
    /// asked for it since (a view asking raises it to [`LOW`]): of what is
    /// resident, the share the process can do without, so not counted
    /// against the line for textures shaders read (`crate::vram`).
    pub(super) const LOWERED: u8 = 1;
    /// Resident at the lowest priority: it has a view (or a use outside
    /// lists) and no list used it since it was made or lowered, so the
    /// memory manager moves it out of video memory first.
    pub(super) const LOW: u8 = 2;
    /// Resident at the normal priority: a list used it.
    pub(super) const NORMAL: u8 = 3;

    /// Whether a level is at the lowest priority.
    pub(super) fn lowest(level: u8) -> bool {
        level == LOW || level == LOWERED
    }

    /// Of host textures raised in order (each with its level before and
    /// after; one texture's raises come in rising order), those to make
    /// resident (raised from [`NOT_RESIDENT`]) and the priority level each
    /// raised one ends at, once per texture (`key` tells them apart).
    pub(super) fn plan<T: Clone>(
        raised: &[(T, u8, u8)],
        key: impl Fn(&T) -> usize,
    ) -> (Vec<T>, Vec<(T, u8)>) {
        let make = raised
            .iter()
            .filter(|r| r.1 == NOT_RESIDENT)
            .map(|r| r.0.clone())
            .collect();
        let mut last = std::collections::HashMap::new();
        for (i, r) in raised.iter().enumerate() {
            last.insert(key(&r.0), i);
        }
        let levels = raised
            .iter()
            .enumerate()
            .filter(|&(i, r)| last[&key(&r.0)] == i)
            .map(|(_, r)| (r.0.clone(), r.2))
            .collect();
        (make, levels)
    }
}
#[cfg(windows)]
use residency::{LOW, LOWERED, NORMAL, NOT_RESIDENT};

/// Host textures raised since the last submission ([`residency`]): the
/// resource and its level before and after.
#[cfg(windows)]
static RAISED: std::sync::Mutex<Vec<(Pages, u8, u8)>> = std::sync::Mutex::new(Vec::new());
/// Bytes of live host textures made resident (or made so), and the time
/// making them resident took since the last stats line (microseconds).
#[cfg(windows)]
static RESIDENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static RESIDENT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Time making host textures on their first reach took since the last
/// stats line (microseconds).
#[cfg(windows)]
static MAKING_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Bytes of live host textures lowering lowered and nothing asked for
/// since ([`LOWERED`]).
#[cfg(windows)]
pub(crate) fn lowered_bytes() -> u64 {
    LOWERED_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Bytes of live host textures made resident ([`RESIDENT`]).
#[cfg(windows)]
pub(crate) fn resident_bytes() -> u64 {
    RESIDENT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Makes the host textures raised since the last submission resident and
/// sets their priorities ([`residency`]). The submission's caller holds
/// the submission lock, so raises that came before it are all here.
#[cfg(windows)]
pub(crate) fn make_resident(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
) {
    // Held through the calls: a raise seen by another thread (its fast
    // path) is resident before that thread's submission runs.
    let mut raised = RAISED.lock().unwrap_or_else(|e| e.into_inner());
    revive(&mut raised);
    apply(device, &mut raised);
    // The lists after this wait on the GPU for every residency asked so
    // far, the texture queue's included ([`make_resident_now`]).
    if let Some(r) = residing(device) {
        r.queue_waits(queue);
    }
    // After the raises: a texture lowered now ends at the lowest priority
    // its level says.
    lower_idle(device);
}

#[cfg(test)]
thread_local! {
    /// Residency asked for on this thread is not waited for, nor textures
    /// made, as outside tests (tests of the texture queue's later writes);
    /// other tests wait, so their slots are written when served.
    pub(crate) static TEXTURES_ASYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether making textures resident blocks until they are
/// (`VICTORY_TEXTURES_WAIT=1`, for runs compared with ones before it was
/// asynchronous). Without it, residency is asked for on the GPU timeline
/// ([`Residing`]) and the CPU goes on.
#[cfg(windows)]
pub(crate) fn residency_waits() -> bool {
    #[cfg(test)]
    if !TEXTURES_ASYNC.get() {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_TEXTURES_WAIT").is_ok_and(|v| v == "1"))
}

/// Residency asked for without blocking (`ID3D12Device3::EnqueueMakeResident`):
/// each request signals `fence` with the next value once its objects are
/// resident; lists that may reach them wait on the GPU for the last value
/// asked ([`Residing::queue_waits`]), heap slots of them are written once
/// the CPU sees it reached ([`resident_by`]).
#[cfg(windows)]
struct Residing {
    device: windows::Win32::Graphics::Direct3D12::ID3D12Device3,
    fence: windows::Win32::Graphics::Direct3D12::ID3D12Fence,
    /// The last value asked for, and the last one a queue was made to wait for.
    asked: std::sync::atomic::AtomicU64,
    waited: std::sync::atomic::AtomicU64,
}

// SAFETY: D3D12 devices and fences are free-threaded.
#[cfg(windows)]
unsafe impl Send for Residing {}
// SAFETY: as above.
#[cfg(windows)]
unsafe impl Sync for Residing {}

/// The device's [`Residing`], or `None` without `ID3D12Device3` (residency
/// then blocks, as with [`residency_waits`]).
#[cfg(windows)]
fn residing(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
) -> Option<&'static Residing> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    static R: std::sync::OnceLock<Option<Residing>> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        let device = device.cast::<ID3D12Device3>().ok()?;
        // SAFETY: plain object creation.
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        Some(Residing {
            device,
            fence,
            asked: 0.into(),
            waited: 0.into(),
        })
    })
    .as_ref()
}

#[cfg(windows)]
impl Residing {
    /// Asks for `objects` to be made resident; the fence value that says
    /// they are (`0` once they are, with [`residency_waits`]). With the [`RAISED`] lock held, so values are asked in
    /// order (shortcut: the runtime is taken to complete requests in the
    /// order asked, one paging queue per device; not verified).
    fn enqueue(
        &self,
        objects: &[Option<windows::Win32::Graphics::Direct3D12::ID3D12Pageable>],
    ) -> windows::core::Result<u64> {
        use std::sync::atomic::Ordering::Relaxed;
        let value = self.asked.load(Relaxed) + 1;
        // SAFETY: live objects; the fence is ours.
        unsafe {
            self.device.EnqueueMakeResident(
                windows::Win32::Graphics::Direct3D12::D3D12_RESIDENCY_FLAG_NONE,
                objects,
                &self.fence,
                value,
            )
        }?;
        self.asked.store(value, Relaxed);
        if residency_waits() {
            // SAFETY: no event: blocks until the fence reaches the value.
            let _ = unsafe {
                self.fence
                    .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
            };
            // Resident now: its heap slots are written at once.
            return Ok(0);
        }
        Ok(value)
    }

    /// Makes `queue` wait for every request asked so far before what it runs next.
    fn queue_waits(&self, queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue) {
        use std::sync::atomic::Ordering::Relaxed;
        let asked = self.asked.load(Relaxed);
        if asked <= self.waited.load(Relaxed) {
            return;
        }
        // SAFETY: the fence is ours.
        match unsafe { queue.Wait(&self.fence, asked) } {
            Ok(()) => self.waited.store(asked, Relaxed),
            Err(e) => crate::host::fail(format_args!(
                "the queue cannot wait for host texture residency ({e})"
            )),
        }
    }
}

/// Whether residency asked for up to `value` ([`make_resident_now`]) is
/// done.
#[cfg(windows)]
pub(crate) fn resident_by(value: u64) -> bool {
    let Some(r) = crate::host::host().and_then(|h| residing(&h.device)) else {
        return true;
    };
    // SAFETY: the fence is ours.
    (unsafe { r.fence.GetCompletedValue() }) >= value
}

/// Textures the texture makers made so far ([`made_or_later`]): a change
/// says some slot waiting for its texture may be written now.
#[cfg(windows)]
static MADE_BY_MAKERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`MADE_BY_MAKERS`].
#[cfg(windows)]
pub(crate) fn made_by_makers() -> u64 {
    MADE_BY_MAKERS.load(std::sync::atomic::Ordering::Acquire)
}

/// Whether `texture`'s host resource is made; if not, the texture makers
/// make it (threads of their own: making one is a driver call of about a
/// millisecond, which the texture queue's thread paid for each, up to tens
/// of milliseconds a frame), so its heap slot is written on a later frame.
/// With [`residency_waits`], made now.
#[cfg(windows)]
pub(crate) fn made_or_later(texture: &std::sync::Arc<HostTexture>) -> bool {
    use std::sync::mpsc;
    /// Threads making textures.
    const MAKERS: usize = 2;
    struct Makers {
        send: std::sync::Mutex<mpsc::Sender<std::sync::Arc<HostTexture>>>,
        /// Textures sent and not made yet, by address: sent once.
        asked: std::sync::Mutex<std::collections::HashSet<usize>>,
    }
    static M: std::sync::OnceLock<Option<Makers>> = std::sync::OnceLock::new();
    if texture.made().is_some() {
        return true;
    }
    if residency_waits() {
        texture.texture();
        return true;
    }
    let makers = M.get_or_init(|| {
        let (send, receive) = mpsc::channel::<std::sync::Arc<HostTexture>>();
        let receive = std::sync::Arc::new(std::sync::Mutex::new(receive));
        for i in 0..MAKERS {
            let receive = receive.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("victory texture maker {i}"))
                .spawn(move || {
                    loop {
                        let next = receive.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(t) = next else { return };
                        t.texture();
                        if let Some(Some(m)) = M.get() {
                            m.asked
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&(std::sync::Arc::as_ptr(&t) as usize));
                        }
                        MADE_BY_MAKERS.fetch_add(1, std::sync::atomic::Ordering::Release);
                    }
                });
            if spawned.is_err() {
                return None;
            }
        }
        Some(Makers {
            send: std::sync::Mutex::new(send),
            asked: Default::default(),
        })
    });
    let Some(m) = makers else {
        // No threads: made here.
        texture.texture();
        return true;
    };
    let key = std::sync::Arc::as_ptr(texture) as usize;
    if m.asked
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key)
    {
        let _ = m
            .send
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(texture.clone());
    }
    false
}

/// Makes `objects` resident: asked for on the GPU timeline where it can be
/// ([`Residing`]); the fence value saying they are, `0` when they already
/// are (blocking, without `ID3D12Device3`).
#[cfg(windows)]
fn ask_resident(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    objects: &[Option<windows::Win32::Graphics::Direct3D12::ID3D12Pageable>],
) -> windows::core::Result<u64> {
    match residing(device) {
        Some(r) => r.enqueue(objects),
        // SAFETY: live objects.
        None => unsafe { device.MakeResident(objects) }.map(|()| 0),
    }
}

/// Host textures some heap slot holds (`descriptor::host`, its kept views:
/// shader and unordered access alike), by resource address, with how many
/// slots; and those evicted ([`evict`]), which a slot taking one makes
/// resident again ([`revive`]). Heap-indexing shaders reach a held texture
/// with no list naming it, so a held one is never evicted (problem
/// gpu-long-dispatch: a clear wrote a texture only through heap UAVs).
#[cfg(windows)]
#[derive(Default)]
struct Held {
    slots: std::collections::HashMap<usize, u32>,
    evicted: std::collections::HashSet<usize>,
    revive: Vec<usize>,
}

#[cfg(windows)]
static HELD: std::sync::LazyLock<std::sync::Mutex<Held>> =
    std::sync::LazyLock::new(Default::default);

/// A heap slot let go of the resource at `old` and holds the one at `new`
/// (addresses of `ID3D12Resource`s; buffers count too, harmlessly). A
/// texture evicted is made resident again before the next submission runs
/// ([`revive`]).
// shortcut: a heap that goes away leaves its slots counted: their textures
// are then never evicted (it errs toward residency).
#[cfg(windows)]
pub(crate) fn heap_holds(old: Option<usize>, new: Option<usize>) {
    if old == new {
        return;
    }
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = old
        && let std::collections::hash_map::Entry::Occupied(mut o) = held.slots.entry(old)
    {
        *o.get_mut() -= 1;
        if *o.get() == 0 {
            o.remove();
        }
    }
    if let Some(new) = new {
        *held.slots.entry(new).or_insert(0) += 1;
        if held.evicted.remove(&new) {
            held.revive.push(new);
        }
    }
}

/// Evicted textures a heap slot took since ([`heap_holds`]): raised to
/// [`LOW`] in `raised`, so that [`apply`] makes them resident. With the
/// [`RAISED`] lock held.
#[cfg(windows)]
fn revive(raised: &mut Vec<(Pages, u8, u8)>) {
    use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
    let keys = std::mem::take(&mut HELD.lock().unwrap_or_else(|e| e.into_inner()).revive);
    if keys.is_empty() {
        return;
    }
    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    for l in live.iter().filter(|l| keys.contains(&l.key)) {
        if l.residency
            .compare_exchange(NOT_RESIDENT, LOW, AcqRel, Acquire)
            .is_ok()
        {
            raised.push((l.pages.clone(), NOT_RESIDENT, LOW));
            RESIDENT.fetch_add(l.size(), Relaxed);
            account(NOT_RESIDENT, LOW, l.size());
        }
    }
}

/// Makes `textures` resident now, those raised since the last submission
/// from not resident ([`HostTexture::raise`]): for a heap slot about to be
/// written with a view of one while the GPU may run a submission that reads
/// that slot (`descriptor::host`'s texture queue). The next submission
/// leaves them out of what it makes resident, and still sets their
/// priorities. Returns the fence value that says they are resident
/// ([`resident_by`]; `0`: they are now; `None`: not made resident, their
/// slots wait): the residency is asked for, not waited for, unless
/// [`residency_waits`].
#[cfg(windows)]
pub(crate) fn make_resident_now(textures: &[std::sync::Arc<HostTexture>]) -> Option<u64> {
    if textures.is_empty() {
        return Some(0);
    }
    let Some(host) = crate::host::host() else {
        return Some(0);
    };
    let keys: std::collections::HashSet<usize> =
        // One not made yet is not resident either, and nothing raised it.
        textures.iter().filter(|t| t.made().is_some()).map(|t| t.pages.key()).collect();
    let mut raised = RAISED.lock().unwrap_or_else(|e| e.into_inner());
    let wanted = |r: &(Pages, u8, u8)| r.1 == NOT_RESIDENT && keys.contains(&r.0.key());
    let make = objects(raised.iter().filter(|r| wanted(r)).map(|r| &r.0));
    if make.is_empty() {
        return Some(0);
    }
    let started = std::time::Instant::now();
    // `textures` holds the resources; the caller keeps them until resident.
    let value = match ask_resident(&host.device, &make) {
        // Asked for: the next submission only sets their priorities (and
        // waits for the request on the GPU).
        Ok(value) => {
            raised
                .iter_mut()
                .filter(|r| wanted(r))
                .for_each(|r| r.1 = LOW);
            Some(value)
        }
        // Left to the next submission, which tries again; their slots wait.
        Err(e) => {
            tracing::warn!(error = %e, count = make.len(), "host textures not made resident");
            None
        }
    };
    RESIDENT_US.fetch_add(
        started.elapsed().as_micros() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    value
}

/// Makes `raised` textures resident and sets their priorities, emptying it.
#[cfg(windows)]
fn apply(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    raised: &mut Vec<(Pages, u8, u8)>,
) {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    if raised.is_empty() {
        return;
    }
    let started = std::time::Instant::now();
    let (make, levels) = residency::plan(raised, Pages::key);
    raised.clear();
    if !make.is_empty() {
        let make = objects(&make);
        // Live resources (held by the list); the next lists wait for them
        // on the GPU (`make_resident`).
        if let Err(e) = crate::ledger::probe(|| ask_resident(device, &make)) {
            tracing::warn!(error = %e, count = make.len(), "host textures not made resident");
        }
    }
    if let Ok(device) = device.cast::<ID3D12Device1>() {
        let (objects, priorities): (Vec<_>, Vec<_>) = levels
            .into_iter()
            .flat_map(|(p, level)| {
                let priority = if residency::lowest(level) {
                    D3D12_RESIDENCY_PRIORITY_MINIMUM
                } else {
                    D3D12_RESIDENCY_PRIORITY_NORMAL
                };
                p.objects().into_iter().map(move |o| (o, priority))
            })
            .unzip();
        // SAFETY: as many priorities as live objects.
        let set = unsafe {
            device.SetResidencyPriority(objects.len() as u32, objects.as_ptr(), priorities.as_ptr())
        };
        if let Err(e) = set {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(
                || tracing::warn!(error = %e, "host texture residency priorities not set"),
            );
        }
    }
    RESIDENT_US.fetch_add(
        started.elapsed().as_micros() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Live host textures, for lowering idle ones ([`lower_idle`]).
#[cfg(windows)]
static LIVE: std::sync::Mutex<Vec<Live>> = std::sync::Mutex::new(Vec::new());

/// A live host texture as [`lower_idle`] sees it, keyed by the resource's address.
/// Holds a reference to the resource: [`HostTexture`]'s drop removes it.
#[cfg(windows)]
struct Live {
    key: usize,
    pages: Pages,
    bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
    residency: std::sync::Arc<std::sync::atomic::AtomicU8>,
    last_used: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// A reserved one's: what giving its tiles back to the pool takes
    /// ([`reclaim`]).
    reserved: Option<Reserved>,
}

#[cfg(windows)]
struct Reserved {
    texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    tiles: std::sync::Arc<crate::tiles::Tiles>,
    host_written: std::sync::Arc<crate::texture::HostWritten>,
    used: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(windows)]
impl Live {
    /// Bytes it takes now.
    fn size(&self) -> u64 {
        self.bytes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A host texture's memory as residency sees it, keyed by its resource's
/// address: the resource (committed), or the heaps backing its tiles
/// (reserved, `crate::tiles`: more as the title maps more levels).
#[cfg(windows)]
#[derive(Clone, Default)]
struct Pages(std::sync::Arc<PagesInner>);

#[cfg(windows)]
#[derive(Default)]
struct PagesInner {
    key: std::sync::OnceLock<usize>,
    list: std::sync::Mutex<Vec<windows::Win32::Graphics::Direct3D12::ID3D12Pageable>>,
}

#[cfg(windows)]
impl Pages {
    fn key(&self) -> usize {
        self.0.key.get().copied().unwrap_or(0)
    }

    fn push(&self, p: windows::Win32::Graphics::Direct3D12::ID3D12Pageable) {
        self.0
            .list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(p);
    }

    /// Its pageables, as residency calls take them.
    fn objects(&self) -> Vec<Option<windows::Win32::Graphics::Direct3D12::ID3D12Pageable>> {
        self.0
            .list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .map(Some)
            .collect()
    }
}

/// The pageables of `pages`, one list.
#[cfg(windows)]
fn objects<'a>(
    pages: impl IntoIterator<Item = &'a Pages>,
) -> Vec<Option<windows::Win32::Graphics::Direct3D12::ID3D12Pageable>> {
    pages.into_iter().flat_map(Pages::objects).collect()
}

/// Milliseconds since the first call.
#[cfg(windows)]
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// Lowers resident host textures no list reached for a while to the lowest
/// residency priority when video memory nears the adapter's budget
/// (`crate::vram`): once the process goes over its budget, the memory
/// manager moves them out of video memory first, and back in when the GPU
/// reaches them. Heap-indexing shaders reach any view of the heap without
/// a list naming its texture, and the GPU reaching an evicted one hangs it
/// (problem gpu-long-dispatch: a clear writing a texture only through the
/// heap), so only lowered textures no heap slot holds are evicted, once
/// idle for `crate::vram::EVICT_IDLE_MS` ([`evict`]): lowering alone frees
/// nothing below the budget. Called with the [`RAISED`] lock held, before
/// the next lists run.
#[cfg(windows)]
fn lower_idle(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(decision) = crate::vram::tick(
        RESIDENT.load(Relaxed),
        LOWEST.load(Relaxed),
        LOWERED_BYTES.load(Relaxed),
    ) else {
        return;
    };
    let pressure = crate::vram::pressure();
    if decision.free > 0 {
        let now = now_ms();
        let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        // Textures at the lowest priority already are not lowered again.
        let candidates: Vec<(usize, u64, u64)> = live
            .iter()
            .enumerate()
            .filter(|(_, l)| l.residency.load(std::sync::atomic::Ordering::Acquire) == NORMAL)
            .map(|(i, l)| (i, now.saturating_sub(l.last_used.load(Relaxed)), l.size()))
            .collect();
        let picked: Vec<&Live> = crate::vram::pick(decision, &candidates)
            .into_iter()
            .map(|i| &live[i])
            .collect();
        let lowered = lower(device, &picked);
        if lowered > 0 {
            // Often (each texture that goes idle again): the budget line names
            // what is being lowered.
            tracing::debug!(
                "lowered {} idle host textures ({:.0} MB) to the lowest residency priority",
                picked.len(),
                lowered as f64 / 1e6
            );
        }
        // Lowering frees nothing until the process goes over its budget: of
        // those lowered already, the ones no heap slot holds and no list
        // reached for long are evicted ([`evict`]).
        let idle_ms = decision.idle_ms.max(crate::vram::EVICT_IDLE_MS);
        let candidates: Vec<(usize, u64, u64)> = live
            .iter()
            .enumerate()
            .filter(|(_, l)| residency::lowest(l.residency.load(std::sync::atomic::Ordering::Acquire)))
            .map(|(i, l)| (i, now.saturating_sub(l.last_used.load(Relaxed)), l.size()))
            .collect();
        let decision = crate::vram::Decision {
            idle_ms,
            ..decision
        };
        let picked: Vec<&Live> = crate::vram::pick(decision, &candidates)
            .into_iter()
            .map(|i| &live[i])
            .collect();
        let evicted = evict(device, &picked, now);
        if evicted.0 > 0 {
            tracing::info!(
                "evicted {} idle host textures no heap slot holds ({:.0} MB)",
                evicted.0,
                evicted.1 as f64 / 1e6
            );
        }
        drop(live);
    }
    if pressure.discard_disk_lazy {
        let pages = crate::watch::discard_clean_filled(64);
        if pages > 0 {
            tracing::debug!(
                pages,
                mb = (pages * 64) / 1024,
                "discarded clean disk-backed title pages under RAM/GTT pressure"
            );
        }
    }
}

/// Frees at least `bytes` of the tile pool (`crate::tiles::pool`), if it
/// can: reserved textures all of whose tiles are the pool's, read least
/// lately, give them back, unmapped on `queue` before anything it runs
/// next. Not those a heap slot holds ([`heap_holds`]: heap reads stamp
/// nothing, so their levels would stay zeros), the host wrote (their
/// contents are not in title memory), reached in the last
/// `crate::vram::IDLE_MS`, or `except`. The next list reaching one grows
/// it again, filled whole from title memory ([`HostTexture::grow`]).
/// Bytes freed.
// shortcut: with VICTORY_ASYNC=1 a submission still running may read a
// texture given back (seconds idle make that unlikely, not impossible); it
// then reads zeros, or tiles another texture took.
#[cfg(windows)]
fn reclaim(queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue, bytes: u64, except: usize) -> u64 {
    use std::sync::atomic::Ordering::{Acquire, Relaxed};
    let now = now_ms();
    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let mut picked: Vec<(&Live, &Reserved, u64)> = live
        .iter()
        .filter(|l| l.key != except && !held.slots.contains_key(&l.key))
        .filter_map(|l| Some((l, l.reserved.as_ref()?, l.last_used.load(Relaxed))))
        .filter(|(_, r, last)| {
            now.saturating_sub(*last) >= crate::vram::IDLE_MS && !r.host_written.any() && r.tiles.pooled()
        })
        .collect();
    picked.sort_unstable_by_key(|&(_, _, last)| last);
    let (mut freed, mut given) = (0, 0);
    for (l, r, _) in picked {
        if freed >= bytes {
            break;
        }
        let b = r.tiles.give_back(queue, &r.texture);
        if b == 0 {
            continue;
        }
        // The counts its grows added, taken back.
        l.bytes.fetch_sub(b, Relaxed);
        TEXTURE_BYTES.fetch_sub(b, Relaxed);
        if r.used.load(Relaxed) {
            USED.fetch_sub(b, Relaxed);
        }
        let level = l.residency.load(Acquire);
        if level != NOT_RESIDENT {
            RESIDENT.fetch_sub(b, Relaxed);
        }
        account(level, NOT_RESIDENT, b);
        freed += b;
        given += 1;
    }
    RECLAIMED.fetch_add(given, Relaxed);
    RECLAIMED_BYTES.fetch_add(freed, Relaxed);
    freed
}

/// Reserved textures that gave their tiles back to the pool, and bytes.
#[cfg(windows)]
static RECLAIMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static RECLAIMED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Textures that gave their tiles back to the pool since the start, and
/// MB.
#[cfg(windows)]
pub(crate) fn reclaimed() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (RECLAIMED.load(Relaxed), RECLAIMED_BYTES.load(Relaxed) >> 20)
}

/// Evicts those of `textures` (at the lowest priority) no heap slot holds
/// ([`heap_holds`]) and none reached since `now` minus
/// `crate::vram::EVICT_IDLE_MS`: (how many, bytes). None is in flight: the host waits
/// for every submission, and this runs before the next one's lists, whose
/// textures were stamped just now (not idle). A list using one later raises
/// it ([`HostTexture::raise`]); a heap slot taking one, [`revive`].
// shortcut: a heap view written from a title write or a table's sync
// (`descriptor::host`, not the texture queue) of a texture evicted earlier
// is in the heap before the next submission makes the texture resident;
// work running then may reach it evicted, as it may a texture never made
// resident yet.
#[cfg(windows)]
fn evict(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    textures: &[&Live],
    now: u64,
) -> (usize, u64) {
    use std::sync::atomic::Ordering::{Relaxed, SeqCst};
    if textures.is_empty() {
        return (0, 0);
    }
    // Each with the level it was evicted from.
    let mut taken: Vec<(&Live, u8)> = Vec::new();
    {
        // Under the lock slots count under: a slot taking one after this
        // revives it.
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        for l in textures {
            if held.slots.contains_key(&l.key) {
                continue;
            }
            let level = l.residency.load(SeqCst);
            if !residency::lowest(level)
                || l.residency
                    .compare_exchange(level, NOT_RESIDENT, SeqCst, SeqCst)
                    .is_err()
            {
                continue;
            }
            // Reached since it was picked (a raise that saw it resident,
            // its fast path, before the exchange): it stays.
            if now.saturating_sub(l.last_used.load(SeqCst)) < crate::vram::EVICT_IDLE_MS {
                l.residency.store(level, SeqCst);
                continue;
            }
            held.evicted.insert(l.key);
            taken.push((l, level));
        }
    }
    if taken.is_empty() {
        return (0, 0);
    }
    let objects = objects(taken.iter().map(|(l, _)| &l.pages));
    // SAFETY: live resources, none in flight (above).
    if let Err(e) = unsafe { device.Evict(&objects) } {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(
            || tracing::warn!(error = %e, count = objects.len(), "idle host textures not evicted"),
        );
        // Still resident: back to its level.
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        for (l, level) in &taken {
            held.evicted.remove(&l.key);
            l.residency
                .store(*level, std::sync::atomic::Ordering::Release);
        }
        return (0, 0);
    }
    let mut bytes = 0;
    for (l, level) in &taken {
        account(*level, NOT_RESIDENT, l.size());
        bytes += l.size();
    }
    RESIDENT.fetch_sub(bytes, Relaxed);
    (taken.len(), bytes)
}

/// Sets `textures` (at [`NORMAL`]) to the lowest residency priority,
/// keeping them resident ([`LOWERED`]); a later use raises them again
/// ([`HostTexture::raise`]). The bytes lowered; 0 if the host has no
/// residency priorities.
#[cfg(windows)]
fn lower(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device, textures: &[&Live]) -> u64 {
    use windows::Win32::Graphics::Direct3D12::{D3D12_RESIDENCY_PRIORITY_MINIMUM, ID3D12Device1};
    use windows::core::Interface;
    if textures.is_empty() {
        return 0;
    }
    let Ok(device) = device.cast::<ID3D12Device1>() else {
        return 0;
    };
    let objects = objects(textures.iter().map(|l| &l.pages));
    let priorities = vec![D3D12_RESIDENCY_PRIORITY_MINIMUM; objects.len()];
    // SAFETY: as many priorities as live objects.
    if let Err(e) = unsafe {
        device.SetResidencyPriority(objects.len() as u32, objects.as_ptr(), priorities.as_ptr())
    } {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(
            || tracing::warn!(error = %e, count = objects.len(), "idle host textures not lowered"),
        );
        return 0;
    }
    // A use racing this store (a raise's fast path, which saw NORMAL) keeps
    // the texture resident, at the lowest priority until its next raise.
    let mut bytes = 0;
    for l in textures {
        l.residency
            .store(LOWERED, std::sync::atomic::Ordering::Release);
        account(NORMAL, LOWERED, l.size());
        bytes += l.size();
    }
    bytes
}

/// Bytes of live host textures resident at the lowest priority ([`LOW`],
/// [`LOWERED`]):
/// given back to the memory manager, so not counted against the budget
/// when the adapter's usage cannot be queried (`crate::vram::counted`).
#[cfg(windows)]
static LOWEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Of [`LOWEST`], the bytes at [`LOWERED`].
#[cfg(windows)]
static LOWERED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Which of ([`LOWEST`], [`LOWERED_BYTES`]) a texture's bytes join (+1) or
/// leave (-1) when its level goes from `before` to `after`.
#[cfg(windows)]
fn shares(before: u8, after: u8) -> (i8, i8) {
    let side = |was: bool, is: bool| i8::from(is) - i8::from(was);
    (
        side(residency::lowest(before), residency::lowest(after)),
        side(before == LOWERED, after == LOWERED),
    )
}

/// Keeps [`LOWEST`] and [`LOWERED_BYTES`] up to date as a texture of
/// `bytes` goes from level `before` to `after` ([`RESIDENT`] is the
/// caller's): every change of level goes through here.
#[cfg(windows)]
fn account(before: u8, after: u8, bytes: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let (lowest, lowered) = shares(before, after);
    for (counter, side) in [(&LOWEST, lowest), (&LOWERED_BYTES, lowered)] {
        match side {
            1 => counter.fetch_add(bytes, Relaxed),
            -1 => counter.fetch_sub(bytes, Relaxed),
            _ => 0,
        };
    }
}

/// Bytes of live host textures resident, and milliseconds spent making
/// them resident since the last call.
#[cfg(windows)]
pub(crate) fn resident_counts() -> (u64, f64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        RESIDENT.load(Relaxed),
        RESIDENT_US.swap(0, Relaxed) as f64 / 1e3,
    )
}

#[cfg(windows)]
impl HostTexture {
    /// A host texture made outside the title's resources (twins), resident.
    pub(crate) fn new(
        texture: windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        state: u32,
    ) -> Self {
        let bytes = crate::host::host().map_or(0, |h| {
            // SAFETY: plain queries on a live resource.
            unsafe { h.device.GetResourceAllocationInfo(0, &[texture.GetDesc()]) }.SizeInBytes
        });
        let t = Self::with(None, bytes, state);
        t.register(&texture, true, None);
        let _ = t.made.set((texture, Vec::new()));
        t
    }

    /// A title texture's host texture of `bytes`, made from `plan` when
    /// first reached ([`Self::texture`]), castable to `castable` where the
    /// host takes that.
    fn planned(plan: Plan, bytes: u64, castable: Vec<u32>) -> Self {
        let state = plan.initial;
        Self::with(Some((plan, castable)), bytes, state)
    }

    fn with(plan: Option<(Plan, Vec<u32>)>, bytes: u64, state: u32) -> Self {
        TEXTURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        PLANNED.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        HostTexture {
            made: std::sync::OnceLock::new(),
            tiles: std::sync::OnceLock::new(),
            pages: Pages::default(),
            plan,
            state: state.into(),
            host_written: std::sync::Arc::default(),
            staging: std::sync::Mutex::new(None),
            twin: std::sync::OnceLock::new(),
            bytes: std::sync::Arc::new(bytes.into()),
            used: std::sync::Arc::new(false.into()),
            residency: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(NOT_RESIDENT)),
            last_used: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now_ms())),
            #[cfg(feature = "diagnostics")]
            title: std::sync::OnceLock::new(),
        }
    }

    /// Counts `texture`, about to be its host resource, as made, puts it in
    /// [`LIVE`] for lowering, and at the normal level if `resident`. Its
    /// memory is `heaps` of `bytes` if reserved (`crate::tiles`), else the
    /// texture itself, of the bytes planned.
    fn register(
        &self,
        texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        resident: bool,
        heaps: Option<(Vec<windows::Win32::Graphics::Direct3D12::ID3D12Heap>, u64)>,
    ) {
        use windows::core::Interface;
        PLANNED.fetch_sub(self.size(), std::sync::atomic::Ordering::Relaxed);
        let _ = self.pages.0.key.set(texture.as_raw() as usize);
        match heaps {
            Some((heaps, bytes)) => {
                self.bytes
                    .store(bytes, std::sync::atomic::Ordering::Relaxed);
                heaps
                    .into_iter()
                    .for_each(|h| self.pages.push(h.cast().expect("a heap is pageable")));
            }
            None => self
                .pages
                .push(texture.cast().expect("a resource is pageable")),
        }
        TEXTURE_BYTES.fetch_add(self.size(), std::sync::atomic::Ordering::Relaxed);
        if resident {
            self.residency
                .store(NORMAL, std::sync::atomic::Ordering::Release);
            RESIDENT.fetch_add(self.size(), std::sync::atomic::Ordering::Relaxed);
        }
        LIVE.lock().unwrap_or_else(|e| e.into_inner()).push(Live {
            key: texture.as_raw() as usize,
            pages: self.pages.clone(),
            bytes: self.bytes.clone(),
            residency: self.residency.clone(),
            last_used: self.last_used.clone(),
            reserved: self.tiles.get().map(|tiles| Reserved {
                texture: texture.clone(),
                tiles: tiles.clone(),
                host_written: self.host_written.clone(),
                used: self.used.clone(),
            }),
        });
    }

    /// The host resource and its castable formats, made now if this is the
    /// first reach.
    fn made_now(
        &self,
    ) -> &(
        windows::Win32::Graphics::Direct3D12::ID3D12Resource,
        Vec<u32>,
    ) {
        // One thread makes it; others reaching it meanwhile wait.
        self.made.get_or_init(|| {
            let (plan, castable) = self
                .plan
                .as_ref()
                .expect("a host texture without a resource has a plan");
            let started = std::time::Instant::now();
            let (texture, castable, resident, tiles) = create_texture(plan, castable);
            // A reserved one backs the levels the title holds now, and the
            // packed ones, in heaps made not resident (as the texture would be).
            let heaps = tiles.map(|tiles| {
                let host = crate::host::host().expect("a host texture is made only with a host");
                let key = windows::core::Interface::as_raw(&texture) as usize;
                let grown = tiles.grow(&host.device, &host.queue, &texture, now_ms(), true, true, |b| {
                    reclaim(&host.queue, b, key);
                });
                crate::tiles::note_made(self.size(), grown.as_ref().map_or(0, |g| g.bytes));
                let _ = self.tiles.set(std::sync::Arc::new(tiles));
                grown.map_or((Vec::new(), 0), |g| (g.heap.into_iter().collect(), g.bytes))
            });
            MAKING_US.fetch_add(
                started.elapsed().as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            self.register(&texture, resident, heaps);
            (texture, castable)
        })
    }

    /// Its host resource, made on the first call.
    pub(crate) fn texture(&self) -> &windows::Win32::Graphics::Direct3D12::ID3D12Resource {
        &self.made_now().0
    }

    /// The formats views may take besides the texture's own family (the
    /// castable formats the host took); makes the texture.
    pub(crate) fn castable(&self) -> &[u32] {
        &self.made_now().1
    }

    /// Whether its host resource is made ([`made_or_later`] asks for it).
    pub(crate) fn is_made(&self) -> bool {
        self.made.get().is_some()
    }

    /// Its host resource if made already.
    fn made(&self) -> Option<&windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
        self.made.get().map(|m| &m.0)
    }

    /// The castable formats it has, or will ask for if not made yet.
    fn castable_planned(&self) -> &[u32] {
        match (self.made.get(), &self.plan) {
            (Some(m), _) => &m.1,
            (None, Some(p)) => &p.1,
            (None, None) => &[],
        }
    }

    /// Its resource flags and format, without making it.
    fn flags_and_format(&self) -> (u32, u32) {
        match (self.made(), &self.plan) {
            (Some(t), _) => {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                (d.Flags.0 as u32, d.Format.0 as u32)
            }
            (None, Some(p)) => (p.0.desc.flags, p.0.desc.format),
            (None, None) => unreachable!("a host texture has a resource or a plan"),
        }
    }

    /// Bytes it takes on the host GPU.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn bytes(&self) -> u64 {
        self.size()
    }

    /// Bytes it takes on the host GPU now.
    fn size(&self) -> u64 {
        self.bytes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether it is resident now ([`residency`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn resident(&self) -> bool {
        self.residency.load(std::sync::atomic::Ordering::Acquire) != NOT_RESIDENT
    }

    /// A submission holds it: stamped as used now and at the normal
    /// priority again if it was lowered since its list was recorded.
    pub(crate) fn touch(&self) {
        self.raise(NORMAL);
    }

    /// A list uses it: counted the first time (diagnostics of how much of
    /// the host textures' memory the GPU ever touches), resident at the
    /// normal priority from the list's submission on.
    pub(crate) fn note_used(&self) {
        if !self.used.swap(true, std::sync::atomic::Ordering::Relaxed) {
            USED.fetch_add(self.size(), std::sync::atomic::Ordering::Relaxed);
        }
        self.raise(NORMAL);
    }

    /// Its [`residency`] level becomes at least `level`, from the next
    /// submission on.
    fn raise(&self, level: u8) {
        use std::sync::atomic::Ordering::{Acquire, Release};
        // Before the level is read: lowering takes only textures idle for
        // longer than a thread stays between here and its submission, and
        // eviction checks the stamp after taking the level ([`evict`]): one
        // of the two sees the other (sequentially consistent both).
        self.last_used
            .store(now_ms(), std::sync::atomic::Ordering::SeqCst);
        self.grow();
        // A level seen here was queued under the lock, which the next
        // submission takes.
        if self.residency.load(std::sync::atomic::Ordering::SeqCst) >= level {
            return;
        }
        // Made on its first reach, outside the lock submissions take.
        self.texture();
        let mut raised = RAISED.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.residency.load(Acquire);
        if before >= level {
            return;
        }
        raised.push((self.pages.clone(), before, level));
        self.residency.store(level, Release);
        if before == NOT_RESIDENT {
            RESIDENT.fetch_add(self.size(), std::sync::atomic::Ordering::Relaxed);
        }
        account(before, level, self.size());
    }

    /// A reserved texture (`crate::tiles`) backs the levels the title holds
    /// now and did not when last looked, before anything handed it runs:
    /// the heap at its level (resident unless the texture is not), its bytes
    /// counted as the others', and its next upload whole (its staging made
    /// again: what reached those levels before was dropped).
    fn grow(&self) {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};
        use windows::core::Interface;
        let (Some(tiles), Some(texture), Some(host)) =
            (self.tiles.get(), self.made(), crate::host::host())
        else {
            return;
        };
        if !tiles.due(now_ms()) {
            return;
        }
        let grown = {
            let _raised = RAISED.lock().unwrap_or_else(|e| e.into_inner());
            let level = self.residency.load(Acquire);
            let key = texture.as_raw() as usize;
            let Some(g) = tiles.grow(
                &host.device,
                &host.queue,
                texture,
                now_ms(),
                false,
                level == NOT_RESIDENT,
                |b| {
                    reclaim(&host.queue, b, key);
                },
            ) else {
                return;
            };
            if let Some(heap) = &g.heap {
                self.pages.push(heap.cast().expect("a heap is pageable"));
            }
            self.bytes.fetch_add(g.bytes, Relaxed);
            TEXTURE_BYTES.fetch_add(g.bytes, Relaxed);
            if self.used.load(Relaxed) {
                USED.fetch_add(g.bytes, Relaxed);
            }
            if level != NOT_RESIDENT {
                RESIDENT.fetch_add(g.bytes, Relaxed);
            }
            account(NOT_RESIDENT, level, g.bytes);
            g.bytes
        };
        crate::tiles::note_grown(grown);
        let staging = self
            .staging
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // Its watch goes with it, and a reach that grew the texture may not
        // be the upload's (a view made, a list's; or the title's mapping
        // not yet announced to the watch): list the textures here, or their
        // heaps keep reading the levels just backed empty.
        if let Some(s) = &staging {
            s.relist();
        }
        drop(staging);
    }

    /// Its level, for tests.
    #[cfg(test)]
    fn residency(&self) -> u8 {
        self.residency.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Bytes of host textures some list used (while they live).
#[cfg(windows)]
static USED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Host textures alive and the bytes they take (the fps line's companion).
#[cfg(windows)]
static TEXTURES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(windows)]
static TEXTURE_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Bytes of live host textures not made yet (nothing reached them).
#[cfg(windows)]
static PLANNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Title textures that found their memory's host texture made already.
#[cfg(windows)]
static SHARED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Bytes the title textures that shared would have taken in host textures
/// of their own.
#[cfg(windows)]
static SAVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Title textures whose memory's host texture could not take them (more
/// uses, a format it cannot be viewed in): a new one replaced it.
#[cfg(windows)]
static REPLACED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Host textures alive, the bytes of those made and of those lists used,
/// title textures that shared one (and the bytes that saved), those that
/// replaced their memory's.
#[cfg(windows)]
pub(crate) fn texture_counts() -> (u64, u64, u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let shared = (
        SHARED.load(Relaxed),
        SAVED.load(Relaxed),
        REPLACED.load(Relaxed),
    );
    (
        TEXTURES.load(Relaxed),
        TEXTURE_BYTES.load(Relaxed),
        USED.load(Relaxed),
        shared.0,
        shared.1,
        shared.2,
    )
}

/// Bytes of live host textures not made yet: nothing reached them.
#[cfg(windows)]
pub(crate) fn planned_bytes() -> u64 {
    PLANNED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Milliseconds spent making host textures on their first reach since the
/// last call.
#[cfg(windows)]
pub(crate) fn making_ms() -> f64 {
    MAKING_US.swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / 1e3
}

#[cfg(windows)]
impl Drop for HostTexture {
    fn drop(&mut self) {
        TEXTURES.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        // Shared with its `LIVE` entry, so read, not taken by `get_mut`.
        if self.used.load(std::sync::atomic::Ordering::Relaxed) {
            USED.fetch_sub(self.size(), std::sync::atomic::Ordering::Relaxed);
        }
        // Never reached: nothing was made.
        let Some(texture) = self.made() else {
            PLANNED.fetch_sub(self.size(), std::sync::atomic::Ordering::Relaxed);
            return;
        };
        TEXTURE_BYTES.fetch_sub(self.size(), std::sync::atomic::Ordering::Relaxed);
        {
            // Under the lock lowering holds: none runs on it now.
            use windows::core::Interface;
            let key = texture.as_raw() as usize;
            let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = live.iter().position(|l| l.key == key) {
                live.swap_remove(i);
            }
            // Its address may be another texture's next.
            HELD.lock()
                .unwrap_or_else(|e| e.into_inner())
                .evicted
                .remove(&key);
        }
        let level = self.residency.load(std::sync::atomic::Ordering::Acquire);
        if level != NOT_RESIDENT {
            RESIDENT.fetch_sub(self.size(), std::sync::atomic::Ordering::Relaxed);
        }
        account(level, NOT_RESIDENT, self.size());
        #[cfg(feature = "diagnostics")]
        {
            use windows::core::Interface;
            life::note(
                texture.as_raw() as usize,
                life::LET_GO,
                0,
                life::holders(texture),
            );
        }
    }
}

/// Diagnostics: the last events in host textures' lives, for
/// device-removed reports that find a fault inside a freed one (host
/// textures are named with their address, `@0x...`).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) mod life {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// The title released the resource the texture copies.
    pub(crate) const RELEASED: u8 = 1;
    /// A view heap slot (the value) stopped viewing it.
    pub(crate) const SLOT: u8 = 2;
    /// The shared host copy (title resource and lists) let go of it.
    pub(crate) const LET_GO: u8 = 3;
    /// A submission started (value: its number; no texture).
    pub(crate) const SUBMITTED: u8 = 4;
    /// That submission's lists have run.
    pub(crate) const RAN: u8 = 5;

    /// (texture, time, kind, value, references left after the event).
    type Event = (usize, std::time::Instant, u8, u64, u32);
    static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());
    const KEPT: usize = 1 << 18;

    /// The references `texture` has besides the one about to go.
    pub(crate) fn holders(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> u32 {
        use windows::core::Interface;
        // SAFETY: a live COM object; one reference taken and given back.
        unsafe {
            let raw = texture.as_raw();
            let unknown = &*(raw as *const *const windows::core::IUnknown_Vtbl);
            ((**unknown).AddRef)(raw);
            ((**unknown).Release)(raw).saturating_sub(1)
        }
    }

    /// `left`: the texture's references once the event's own is gone.
    pub(crate) fn note(texture: usize, kind: u8, value: u64, left: u32) {
        let mut events = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
        if events.len() >= KEPT {
            events.pop_front();
        }
        events.push_back((texture, std::time::Instant::now(), kind, value, left));
    }

    /// What happened to the texture named `name` (`...@0x<address>`), with
    /// the submissions around it, times relative to now.
    pub(crate) fn of(name: &str) -> String {
        let Some(at) = name.rsplit_once("@0x").and_then(|(_, a)| {
            usize::from_str_radix(a.split(|c: char| !c.is_ascii_hexdigit()).next()?, 16).ok()
        }) else {
            return String::new();
        };
        let now = std::time::Instant::now();
        let events = EVENTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = Vec::new();
        let mut last_submission = None;
        for &(t, when, kind, value, left) in events.iter() {
            let ago = now.duration_since(when).as_secs_f64() * 1e3;
            match kind {
                SUBMITTED | RAN => last_submission = Some((kind, value, ago)),
                _ if t == at => {
                    if let Some((k, n, a)) = last_submission.take() {
                        let what = if k == SUBMITTED { "started" } else { "ran" };
                        text.push(format!("(submission {n} {what} {a:.1} ms ago)"));
                    }
                    let what = match kind {
                        RELEASED => "the title released its resource".to_owned(),
                        SLOT => format!("view heap slot {value} stopped viewing it"),
                        _ => "the shared host copy let go".to_owned(),
                    };
                    let freed = match (kind, left) {
                        (SLOT, 0) => ", its last holder (freed after the submission running then)",
                        (LET_GO, 0) => ", FREED",
                        _ => "",
                    };
                    text.push(format!("{ago:.1} ms ago {what}{freed}"));
                }
                _ => {}
            }
        }
        if let Some((k, n, a)) = last_submission {
            let what = if k == SUBMITTED { "started" } else { "ran" };
            text.push(format!("(last: submission {n} {what} {a:.1} ms ago)"));
        }
        format!(" [{name}: {}]", text.join("; "))
    }
}

/// Moves the host texture to `wanted` (a host texture state); the host
/// resource and the state it leaves, if that is a change.
#[cfg(windows)]
pub(crate) fn host_transition(this: This, wanted: u32) -> Option<(*mut c_void, u32)> {
    use windows::core::Interface;
    let host = resource(this).host.as_ref()?;
    let before = host
        .state
        .swap(wanted, std::sync::atomic::Ordering::Relaxed);
    (before != wanted).then(|| (host.texture().as_raw(), before))
}

/// The host GPU's copy of a title resource, if it has one.
#[cfg(windows)]
pub(crate) fn host_resource<'a>(
    this: This,
) -> Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    if this.is_null() {
        return None;
    }
    // Whoever asks may hand it to the GPU ([`residency`]).
    resource(this).host.as_deref().map(|h| {
        h.raise(LOW);
        h.texture()
    })
}

/// Bytes of a title resource's host texture, if it has one, and whether
/// it is at the normal priority (a list used it lately) (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn host_bytes(this: This) -> Option<(u64, bool)> {
    if this.is_null() {
        return None;
    }
    resource(this).host.as_deref().map(|h| {
        (
            h.size(),
            h.residency.load(std::sync::atomic::Ordering::Relaxed) == NORMAL,
        )
    })
}

/// Whether a title resource has a host texture (nothing raised).
#[cfg(windows)]
pub(crate) fn has_host_texture(this: This) -> bool {
    !this.is_null() && resource(this).host.is_some()
}

/// A title texture's host copy, shared, for a list to hold.
#[cfg(windows)]
pub(crate) fn host_copy(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    let host = resource(this).host.clone();
    if let Some(h) = &host {
        h.raise(LOW);
    }
    host
}

/// A title texture's host copy as it is: neither made nor raised, which
/// [`host_copy`] does on the caller's thread (making one is a driver call of
/// about a millisecond: [`made_or_later`] leaves it to the texture makers).
#[cfg(windows)]
pub(crate) fn host_copy_as_is(this: This) -> Option<std::sync::Arc<HostTexture>> {
    if this.is_null() {
        return None;
    }
    resource(this).host.clone()
}

/// Raises a copy taken by [`host_copy_as_is`], as [`host_copy`] does.
#[cfg(windows)]
pub(crate) fn raise_copy(texture: &std::sync::Arc<HostTexture>) {
    texture.raise(LOW);
}

/// Resource flags as the host has them.
#[cfg(windows)]
const TARGET: u32 = 1;

/// `flags` without the uses the host has no support for in `format`: the
/// console renders to and writes formats a PC GPU may only sample (seen on
/// NVIDIA: no unordered access to B5G5R5A1, no rendering to B4G4R4A4), and the host
/// refuses a texture that asks for one. Typeless formats are left alone:
/// their views name the format.
/// shortcut: what the title does through a use left out is lost; a copy in
/// a format the host has would keep it.
#[cfg(windows)]
fn supported_flags(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    format: u32,
    flags: u32,
) -> u32 {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    let typeless = family(format) == format && family(format + 1) == format;
    if flags & (TARGET | UNORDERED) == 0 || typeless {
        return flags;
    }
    let support = crate::caps::per_resource::format_support(device, DXGI_FORMAT(format as i32));
    let left = flags_the_format_takes(support, flags);
    if left != flags {
        tracing::warn!(
            format,
            flags,
            left,
            "texture without uses the host lacks in its format"
        );
    }
    left
}

/// `flags` without the uses `support` lacks. With no answer (`None`) they
/// all stay: creating the texture is then the test.
#[cfg(windows)]
fn flags_the_format_takes(
    support: Option<windows::Win32::Graphics::Direct3D12::D3D12_FORMAT_SUPPORT1>,
    flags: u32,
) -> u32 {
    use windows::Win32::Graphics::Direct3D12::*;
    let Some(support) = support else {
        return flags;
    };
    let lacks = |use_: D3D12_FORMAT_SUPPORT1| support.0 & use_.0 == 0;
    let mut left = flags;
    if lacks(D3D12_FORMAT_SUPPORT1_RENDER_TARGET) {
        left &= !TARGET;
    }
    if lacks(D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW) {
        left &= !UNORDERED;
    }
    left
}

/// Whether the host can render to a title texture's host copy.
#[cfg(windows)]
pub(crate) fn renderable(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> bool {
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 as u32 & TARGET != 0
}

/// The host description of a title texture: the same, without the
/// console's layout and flags, in a format the host takes for its use.
#[cfg(windows)]
fn host_desc(desc: &ResourceDesc) -> Option<ResourceDesc> {
    const PC_FLAGS: u32 = 0xf; // render target, depth, UAV, no shader access
    if desc.dimension == BUFFER {
        return None;
    }
    let mut d = *desc;
    d.layout = 0;
    d.alignment = 0;
    d.flags &= PC_FLAGS;
    // PC refuses depth targets that are also unordered-access (the console
    // allows both; the title's shadow maps and material depth ask
    // for it): unordered views of such a texture write its twin
    // (`crate::twin`).
    if d.flags & DEPTH != 0 {
        d.flags &= !UNORDERED;
    }
    d.format = pc_format(d.format);
    const DENY_SHADER_RESOURCE: u32 = 8;
    if d.flags & DENY_SHADER_RESOURCE == 0
        && let Some(&(_, typeless)) = DEPTH_FORMATS.iter().find(|&&(f, _)| f == d.format)
    {
        d.format = typeless;
    }
    // The host has no sRGB unordered access: such textures are typeless,
    // their unordered access views plain UNORM.
    if d.flags & UNORDERED != 0 && SRGB.iter().any(|&(srgb, _)| srgb == d.format) {
        d.format = family(d.format);
    }
    if d.flags & (TARGET | UNORDERED) != 0 {
        d.format = written_format(d.format);
    }
    // Without the uses the host lacks in this format.
    if let Some(host) = crate::host::host() {
        d.flags = supported_flags(&host.device, d.format, d.flags);
    }
    Some(d)
}

const DEPTH: u32 = 2;
#[cfg(windows)]
const UNORDERED: u32 = 4;
/// Render target, depth, unordered access: what a host texture allows.
#[cfg(windows)]
const USES: u32 = 0x7;

/// What a texture memory is, for the one host texture it gets: its address
/// and shape (the console's layout resolved, mips counted, and the bytes
/// and texels of an element), and whether it is a depth texture (which
/// cannot share with colour ones on the host).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct MemoryKey {
    address: u64,
    dimension: u32,
    width: u64,
    height: u32,
    depth_or_array: u16,
    mips: u32,
    samples: u32,
    swizzle: u32,
    element: (u64, u64),
    depth: bool,
}

/// The texture memory `desc` describes at `address`; `None` for buffers
/// and formats without a known element.
pub(crate) fn memory_key(address: u64, desc: &ResourceDesc) -> Option<MemoryKey> {
    if desc.dimension == BUFFER {
        return None;
    }
    Some(MemoryKey {
        address,
        dimension: desc.dimension,
        width: desc.width,
        height: desc.height,
        depth_or_array: desc.depth_or_array_size,
        mips: mip_count(desc),
        samples: desc.sample_count.max(1),
        swizzle: texture_layout(desc).map_or(desc.layout, |t| t.planes[0].layout.desc.swizzle.0),
        element: element(desc.format)?,
        depth: desc.flags & DEPTH != 0,
    })
}

/// The formats a host texture of `format` is made castable to: every
/// format of the same element (bytes and block texels), as the host's
/// format list casting allows (uncompressed among uncompressed, block
/// formats among block formats of the same block size), but depth ones
/// (refused in lists on the RX 6700 XT and WARP alike) and typeless ones
/// (no view takes them).
pub(crate) fn castable(format: u32) -> Vec<u32> {
    const DEPTH_FAMILIES: [u32; 10] = [19, 20, 21, 22, 40, 44, 45, 46, 47, 55];
    let Some(e) = element(format) else {
        return Vec::new();
    };
    (1..=115)
        .filter(|&f| f != format && element(f) == Some(e) && !DEPTH_FAMILIES.contains(&f))
        .filter(|&f| !(family(f) == f && family(f + 1) == f))
        .collect()
}

/// The castable formats the host took for textures of a format, where it
/// refused [`castable`]'s whole list ([`castable_learnt`]).
#[cfg(windows)]
static CASTABLE_TAKEN: std::sync::Mutex<Option<std::collections::HashMap<u32, Vec<u32>>>> =
    std::sync::Mutex::new(None);

/// The castable formats to ask for a texture of `format`: [`castable`]'s,
/// or those the host took once it refused them together.
#[cfg(windows)]
fn castable_known(format: u32) -> Vec<u32> {
    let taken = CASTABLE_TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    match taken.as_ref().and_then(|t| t.get(&format)) {
        Some(formats) => formats.clone(),
        None => castable(format),
    }
}

/// The host refused `wanted` together for a texture of `format`: the ones
/// it takes, each tried alone with `takes`, kept for later textures of
/// `format` ([`castable_known`]). vkd3d-proton refuses
/// R10G10B10_XR_BIAS_A2_UNORM, and with it every 4-byte colour format's
/// list: textures of one memory in another format then got a host texture
/// of their own, which the title's writes in the first never reach.
#[cfg(windows)]
fn castable_learnt(format: u32, wanted: &[u32], takes: impl FnMut(&[u32]) -> bool) -> Vec<u32> {
    let kept = castable_taken(wanted, takes);
    tracing::info!(
        format,
        refused = ?wanted.iter().filter(|f| !kept.contains(f)).collect::<Vec<_>>(),
        "the host refuses castable formats together: textures of it are made castable to those it takes alone"
    );
    let mut taken = CASTABLE_TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    taken.get_or_insert_with(Default::default).insert(format, kept.clone());
    kept
}

/// The formats of `wanted` that `takes` takes alone, if it takes them
/// together; else none.
fn castable_taken(wanted: &[u32], mut takes: impl FnMut(&[u32]) -> bool) -> Vec<u32> {
    let kept: Vec<u32> = wanted.iter().copied().filter(|&f| takes(&[f])).collect();
    if !kept.is_empty() && takes(&kept) {
        kept
    } else {
        Vec::new()
    }
}

/// Live host textures by texture memory: title textures (resource objects
/// and placed views) of one memory share one.
#[cfg(windows)]
static MEMORY: std::sync::Mutex<
    Option<std::collections::HashMap<MemoryKey, std::sync::Weak<HostTexture>>>,
> = std::sync::Mutex::new(None);

/// The host texture of the memory at `address` that `desc` describes: the
/// live one if it takes `desc` (its uses, a format it can be viewed in),
/// else a new one, which becomes the memory's.
#[cfg(windows)]
fn shared_texture(
    address: u64,
    desc: &ResourceDesc,
    state: u32,
    clear: *const c_void,
) -> Option<std::sync::Arc<HostTexture>> {
    let d = host_desc(desc)?;
    let key = memory_key(address, desc);
    let mut map = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(Default::default);
    let live = key.and_then(|k| map.get(&k)?.upgrade());
    if let Some(t) = &live
        && takes(t, &d)
    {
        SHARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(host) = crate::host::host() {
            // SAFETY: a plain query on a host description (same layout).
            let info = unsafe {
                host.device.GetResourceAllocationInfo(
                    0,
                    &[std::ptr::from_ref(&d)
                        .cast::<windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC>()
                        .read_unaligned()],
                )
            };
            SAVED.fetch_add(info.SizeInBytes, std::sync::atomic::Ordering::Relaxed);
        }
        return live;
    }
    // shortcut: title textures of a replaced host texture keep it (placed
    // views move to the new one, `texture_at`); copies (`alias_source`)
    // bridge the two where the shapes allow.
    // A texture of one plane may be reserved (`crate::tiles`).
    let title = texture_layout(desc)
        .filter(|t| t.planes.len() == 1)
        .map(|t| {
            (
                (address + t.planes[0].offset) as usize,
                t.planes[0].layout.clone(),
            )
        });
    let made = make_texture(&d, state, clear, title)?;
    let t = std::sync::Arc::new(made);
    #[cfg(feature = "diagnostics")]
    if let Some(tex) = texture_layout(desc) {
        let plane = &tex.planes[0];
        crate::levels::count(
            "made",
            (address + plane.offset) as *const u8,
            &plane.layout,
            t.size(),
        );
        let _ = t.title.set((address + plane.offset, plane.layout.clone()));
    }
    if let Some(k) = key {
        if live.is_some() {
            REPLACED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::debug!(
                ?k,
                "a texture memory's host texture replaced by one with more uses or another format"
            );
        }
        if map.len().is_power_of_two() {
            map.retain(|_, w| w.strong_count() > 0);
        }
        map.insert(k, std::sync::Arc::downgrade(&t));
    }
    Some(t)
}

/// Live host textures made for title memory (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn titled() -> Vec<std::sync::Arc<HostTexture>> {
    let map = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref().map_or_else(Vec::new, |m| {
        m.values().filter_map(std::sync::Weak::upgrade).collect()
    })
}

/// Whether host texture `t` takes a title texture of host description
/// `d` at its memory: its uses, and a view format of its family or
/// castable list.
#[cfg(windows)]
fn takes(t: &HostTexture, d: &ResourceDesc) -> bool {
    let (flags, own) = t.flags_and_format();
    d.flags & USES & !flags == 0
        && (family(d.format) == family(own)
            || written_format(d.format) == own
            || t.castable_planned()
                .iter()
                .any(|&c| family(c) == family(d.format)))
}

/// Whether `this`'s host texture is still its memory's (not replaced by one
/// with more uses).
#[cfg(windows)]
fn current(this: This) -> bool {
    let r = resource(this);
    let (Some(h), Some(k)) = (&r.host, memory_key(r.data() as u64, &r.desc)) else {
        return true;
    };
    let map = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref()
        .and_then(|m| m.get(&k)?.upgrade())
        .is_none_or(|live| std::sync::Arc::ptr_eq(&live, h))
}

/// A host texture of host description `d`, made in GPU memory when first
/// reached ([`HostTexture::texture`]): the driver commits a texture's size
/// in system memory when it makes one, resident or not, and the title
/// makes far more textures than anything reaches. Colour textures are
/// castable to [`castable`]'s formats (through the enhanced-barrier
/// creation; they start in the common state) where the host takes that.
#[cfg(windows)]
fn make_texture(
    d: &ResourceDesc,
    state: u32,
    clear: *const c_void,
    title: Option<(usize, victory_formats::texture::Layout)>,
) -> Option<HostTexture> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    let host = crate::host::host()?;
    // A clear value only belongs to textures drawn to.
    const DRAWN: u32 = TARGET | DEPTH;
    // The clear value names the format too: format, then color or depth
    // and stencil (5 words).
    let clear = (!clear.is_null() && d.flags & DRAWN != 0).then(|| {
        // SAFETY: the title passes a whole clear value.
        let mut value = unsafe { clear.cast::<[u32; 5]>().read_unaligned() };
        value[0] = pc_format(value[0]);
        // A texture made in a stand-in clears in it.
        if written_format(value[0]) == d.format {
            value[0] = d.format;
        }
        value
    });
    let castable_formats = if d.flags & DEPTH == 0 && host.device.cast::<ID3D12Device10>().is_ok() {
        castable_known(d.format)
    } else {
        Vec::new()
    };
    // The castable creation starts in the common state (its layout).
    let initial = if castable_formats.is_empty() {
        crate::host::legal_for(d.flags, crate::host::texture_state(state))
    } else {
        0
    };
    // SAFETY: a plain query on a host description (same layout).
    let info = unsafe {
        host.device.GetResourceAllocationInfo(
            0,
            &[std::ptr::from_ref(d)
                .cast::<D3D12_RESOURCE_DESC>()
                .read_unaligned()],
        )
    };
    if info.SizeInBytes == u64::MAX {
        tracing::warn!(desc = ?d, "no host texture: the host refuses its description");
        return None;
    }
    let title = title.filter(|t| reserves(d, &t.1, info.SizeInBytes));
    Some(HostTexture::planned(
        Plan {
            desc: *d,
            clear,
            initial,
            title,
        },
        info.SizeInBytes,
        castable_formats,
    ))
}

/// What a host texture is made from when first reached.
#[cfg(windows)]
pub(crate) struct Plan {
    /// Its host description.
    desc: ResourceDesc,
    /// Its clear value (host format first), for textures drawn to.
    clear: Option<[u32; 5]>,
    /// The state it starts in.
    initial: u32,
    /// The title memory and console layout of its one plane, for a texture
    /// that may be reserved ([`reserves`]).
    title: Option<(usize, victory_formats::texture::Layout)>,
}

/// A made texture, the castable formats it has, whether it is resident, and
/// a reserved one's tiles (`crate::tiles`).
#[cfg(windows)]
type Made = (
    windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    Vec<u32>,
    bool,
    Option<crate::tiles::Tiles>,
);

/// Host textures under this size are committed whole: 64 KiB tiles round
/// every level up, and the packed ones are backed always.
#[cfg(windows)]
const RESERVED_MIN: u64 = 1 << 20;

/// Whether a host texture of description `d` (`bytes` committed) for title
/// memory of console `layout` may be reserved (`crate::tiles`): the host
/// may, it is 2D with one sample, no use but sampling and copies, several
/// levels, the console's levels and slices the host's, and big enough.
#[cfg(windows)]
fn reserves(d: &ResourceDesc, layout: &victory_formats::texture::Layout, bytes: u64) -> bool {
    const TEXTURE2D: u32 = 3;
    d.dimension == TEXTURE2D
        && d.sample_count <= 1
        && d.flags == 0
        && d.layout == 0
        && d.mip_levels >= 2
        && layout.mips.len() == usize::from(d.mip_levels)
        && u32::from(d.depth_or_array_size) == layout.slices.max(1)
        && bytes >= RESERVED_MIN
        && crate::tiles::enabled()
}

/// The texture `plan` describes as a reserved one (`crate::tiles`), for the
/// title memory at `memory` of `layout`: `None` (committed instead) if the
/// title holds every level now (whole is as good, and simpler), or the
/// host refuses it or reports a tiling [`crate::tiles::Tiles`] does not
/// follow. Made without memory; [`HostTexture::made_now`] backs it.
#[cfg(windows)]
fn create_reserved(
    plan: &Plan,
    castable: &[u32],
    memory: usize,
    layout: &victory_formats::texture::Layout,
) -> Option<Made> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    use windows::core::Interface;
    if !crate::tiles::pool::on()
        && crate::tiles::held(memory as *const u8, layout)
            .iter()
            .all(|&h| h)
    {
        return None;
    }
    let host = crate::host::host()?;
    let d = &plan.desc;
    // SAFETY: the description has the host layout (checked size).
    let mut p = unsafe {
        std::ptr::from_ref(d)
            .cast::<D3D12_RESOURCE_DESC>()
            .read_unaligned()
    };
    p.Layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE;
    p.Alignment = 0;
    let mut texture: Option<ID3D12Resource> = None;
    let mut castable_formats = castable.to_vec();
    let mut made = Ok(());
    if !castable_formats.is_empty()
        && let Ok(device) = host.device.cast::<ID3D12Device10>()
    {
        let make = |castable: &[u32], texture: &mut Option<ID3D12Resource>| {
            let formats: Vec<DXGI_FORMAT> =
                castable.iter().map(|&f| DXGI_FORMAT(f as i32)).collect();
            // SAFETY: a host description and our out pointer; the list
            // lives through the call.
            crate::ledger::probe(|| unsafe {
                device.CreateReservedResource2(
                    &p,
                    D3D12_BARRIER_LAYOUT_COMMON,
                    None,
                    None::<&ID3D12ProtectedResourceSession>,
                    Some(&formats),
                    texture,
                )
            })
        };
        made = make(&castable_formats, &mut texture);
        if made.is_err() {
            texture = None;
            castable_formats =
                castable_learnt(d.format, &castable_formats, |some| make(some, &mut None).is_ok());
            if !castable_formats.is_empty() {
                made = make(&castable_formats, &mut texture);
            }
        }
    }
    if texture.is_none() {
        castable_formats.clear();
        // SAFETY: as above.
        made = crate::ledger::probe(|| unsafe {
            host.device.CreateReservedResource(
                &p,
                D3D12_RESOURCE_STATES(plan.initial as i32),
                None,
                &mut texture,
            )
        });
    }
    let Some(texture) = texture else {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(error = ?made.err(), desc = ?d, "the host refuses reserved textures: committed whole"));
        return None;
    };
    let tiles = crate::tiles::Tiles::new(
        &host.device,
        &texture,
        u32::from(p.MipLevels),
        u32::from(p.DepthOrArraySize),
        memory,
        layout.clone(),
    );
    let Some(tiles) = tiles else {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(desc = ?d, "a reserved texture's tiling not followed: committed whole"));
        return None;
    };
    crate::host::name(&texture, || {
        format!(
            "reserved texture {}x{} f{} @{:#x}",
            d.width,
            d.height,
            d.format,
            texture.as_raw() as usize
        )
    });
    // Not resident: its heaps are made so.
    Some((texture, castable_formats, false, Some(tiles)))
}

/// Makes the texture `plan` describes, castable to `castable` if that is
/// not empty: the texture, the castable formats it has, whether it is
/// resident, and none for tiles (a committed one), or a reserved one
/// ([`create_reserved`]) where the plan allows. The host refusing a
/// description it took the size of is out of video and system memory:
/// fatal.
#[cfg(windows)]
fn create_texture(plan: &Plan, castable: &[u32]) -> Made {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
    use windows::core::Interface;
    if let Some((memory, layout)) = &plan.title
        && let Some(made) = create_reserved(plan, castable, *memory, layout)
    {
        return made;
    }
    let host = crate::host::host().expect("a host texture is planned only with a host");
    let d = &plan.desc;
    let clear_value = plan
        .clear
        .as_ref()
        .map(|v| std::ptr::from_ref(v).cast::<D3D12_CLEAR_VALUE>());
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut texture: Option<ID3D12Resource> = None;
    let mut resident = false;
    let mut castable_formats = castable.to_vec();
    if !castable_formats.is_empty()
        && let Ok(device) = host.device.cast::<ID3D12Device10>()
    {
        // SAFETY: the description has the host layout (checked size).
        let p = unsafe {
            std::ptr::from_ref(d)
                .cast::<D3D12_RESOURCE_DESC>()
                .read_unaligned()
        };
        // The plain description plus the sampler feedback region (none).
        let desc1 = D3D12_RESOURCE_DESC1 {
            Dimension: p.Dimension,
            Alignment: p.Alignment,
            Width: p.Width,
            Height: p.Height,
            DepthOrArraySize: p.DepthOrArraySize,
            MipLevels: p.MipLevels,
            Format: p.Format,
            SampleDesc: p.SampleDesc,
            Layout: p.Layout,
            Flags: p.Flags,
            SamplerFeedbackMipRegion: Default::default(),
        };
        let make = |castable: &[u32], texture: &mut Option<ID3D12Resource>| {
            let formats: Vec<DXGI_FORMAT> =
                castable.iter().map(|&f| DXGI_FORMAT(f as i32)).collect();
            // SAFETY: a host description and our out pointer; the list and
            // the clear value live through the call.
            not_resident_first(|flags| unsafe {
                device.CreateCommittedResource3(
                    &heap,
                    flags,
                    &desc1,
                    D3D12_BARRIER_LAYOUT_COMMON,
                    clear_value,
                    None::<&ID3D12ProtectedResourceSession>,
                    Some(&formats),
                    texture,
                )
            })
        };
        let mut made;
        (made, resident) = make(&castable_formats, &mut texture);
        if made.is_err() {
            texture = None;
            castable_formats = castable_learnt(d.format, &castable_formats, |some| {
                make(some, &mut None).0.is_ok()
            });
            if !castable_formats.is_empty() {
                (made, resident) = make(&castable_formats, &mut texture);
            }
        }
        if let Err(e) = made {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(error = %e, desc = ?d, "the host refuses castable formats: textures of one memory in other formats get their own host texture");
            });
            texture = None;
        }
    }
    if texture.is_none() {
        castable_formats.clear();
        let made;
        // SAFETY: the description has the host layout (checked size, same
        // fields); the out pointer is ours.
        (made, resident) = not_resident_first(|flags| unsafe {
            host.device.CreateCommittedResource(
                &heap,
                flags,
                std::ptr::from_ref(d).cast(),
                D3D12_RESOURCE_STATES(plan.initial as i32),
                clear_value,
                &mut texture,
            )
        });
        if let Err(e) = made {
            crate::host::fail(format_args!("no host texture for {d:?} ({e})"));
        }
    }
    let texture = texture.expect("made");
    #[cfg(feature = "diagnostics")]
    {
        // SAFETY: a live resource; plain query of its own description.
        let desc = unsafe { texture.GetDesc() };
        // SAFETY: as above.
        let bytes = unsafe { host.device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes;
        crate::ledger::note_texture(!castable_formats.is_empty(), resident, bytes);
    }
    if resident {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(desc = ?d, "the host refuses textures made not resident: they are made resident"));
    }
    crate::host::name(&texture, || {
        // Its address, for the lifetime notes (`life`) of a freed one.
        format!(
            "texture {}x{} f{} flags {:#x} @{:#x}",
            d.width,
            d.height,
            d.format,
            d.flags,
            texture.as_raw() as usize
        )
    });
    (texture, castable_formats, resident, None)
}

/// Runs `create` (a texture's creation) with the heap flag that makes it
/// not resident ([`residency`]), again without if the host refuses: the
/// result and whether the texture is resident.
#[cfg(windows)]
#[cfg_attr(feature = "diagnostics", track_caller)]
fn not_resident_first(
    mut create: impl FnMut(
        windows::Win32::Graphics::Direct3D12::D3D12_HEAP_FLAGS,
    ) -> windows::core::Result<()>,
) -> (windows::core::Result<()>, bool) {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT, D3D12_HEAP_FLAG_NONE,
    };
    match crate::ledger::probe(|| create(D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT)) {
        Ok(()) => (Ok(()), false),
        Err(_) => (crate::ledger::probe(|| create(D3D12_HEAP_FLAG_NONE)), true),
    }
}

/// A texture's console memory and description; `None` for buffers.
pub(crate) fn texture_memory(this: This) -> Option<(*const u8, ResourceDesc)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    (r.desc.dimension != BUFFER).then(|| (r.data().cast_const(), r.desc))
}

/// A texture's format as the title gave it.
pub(crate) fn title_format(this: This) -> Option<u32> {
    (!this.is_null()).then(|| resource(this).desc.format)
}

/// A buffer's host memory and size; `None` for textures.
pub(crate) fn buffer_bytes(this: This) -> Option<(*mut u8, u64)> {
    if this.is_null() {
        return None;
    }
    let r = resource(this);
    (r.desc.dimension == BUFFER).then(|| (r.data(), r.desc.width))
}

impl Resource {
    fn data(&self) -> *mut u8 {
        match self.backing {
            Backing::Committed(ref memory) => memory.ptr.as_ptr(),
            // SAFETY: placement checked the range lies inside the heap.
            Backing::Placed { heap, offset } => unsafe {
                (*heap.cast::<Heap>())
                    .memory
                    .ptr
                    .as_ptr()
                    .add(offset as usize)
            },
            Backing::Address(at) => at,
        }
    }
}

fn resource<'a>(this: This) -> &'a Resource {
    // SAFETY: called from resource methods only.
    unsafe { &*this.cast::<Resource>() }
}

// The creation methods' own arguments, passed on.
#[allow(clippy::too_many_arguments)]
fn hand_out_resource(
    desc: ResourceDesc,
    heap: HeapProperties,
    heap_flags: u32,
    backing: Backing,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    #[cfg(not(windows))]
    let _ = (state, clear);
    #[allow(unused_mut)] // the host texture is set on Windows only
    let mut resource = Box::new(Resource {
        object: Object::new(&RESOURCE_FUNCTIONS),
        desc,
        heap,
        heap_flags,
        backing,
        #[cfg(windows)]
        host: None,
    });
    #[cfg(windows)]
    {
        resource.host = shared_texture(resource.data() as u64, &desc, state, clear);
    }
    #[cfg(windows)]
    if desc.dimension == BUFFER {
        let at = std::ptr::from_ref::<Resource>(&resource) as usize;
        crate::shadow::register(at, resource.data() as u64, desc.width);
    } else if resource.host.is_some() {
        let at = std::ptr::from_ref::<Resource>(&resource) as usize;
        let mut map = TEXTURES_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(resource.data() as u64).or_default().push(at);
    }
    // A target or written texture whose host copy lost that use stays as
    // those that keep it: not filled from title memory.
    // shortcut: what the CPU writes into such a texture is not uploaded
    // either way; nothing tells it from memory the GPU was to write.
    #[cfg(windows)]
    if let Some(host) = &resource.host
        && desc.flags & (TARGET | UNORDERED) != 0
        && host.flags_and_format().0 & (TARGET | DEPTH | UNORDERED) == 0
    {
        crate::texture::host_written(std::ptr::from_ref::<Resource>(&resource).cast());
    }
    object::hand_out(RESOURCE, resource, iid, &RESOURCE_IIDS, out)
}

/// Title textures with a host copy, by the console memory they start at.
/// Title textures of one memory share a host texture where the host can
/// view it in each one's format; where it cannot (block-compressed against
/// plain formats, a cast the host refused, a host texture replaced),
/// [`alias_source`] finds the one the GPU writes.
#[cfg(windows)]
static TEXTURES_AT: std::sync::Mutex<std::collections::BTreeMap<u64, Vec<usize>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// For a texture made for a placed view (`texture_at`): a title texture
/// the GPU writes (render target, depth or unordered access) at the same
/// memory, in the same layout and with the same bytes per row and rows
/// (elements of the same size, block-compressed ones counted in blocks),
/// that has another host texture: what the GPU wrote there lives in that
/// one, to be copied over (`texture::alias_copy`).
/// shortcut: same start only; overlapping ranges, other mips or slices of
/// one memory, and views of buffers are not matched.
#[cfg(windows)]
pub(crate) fn alias_source(placed: This) -> Option<This> {
    const WRITTEN: u32 = 0x7; // render target, depth, unordered access
    let b = resource(placed);
    let map = TEXTURES_AT.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = |d: &ResourceDesc| {
        let (size, block) = element(d.format)?;
        let swizzle = texture_layout(d).map_or(d.layout, |t| t.planes[0].layout.desc.swizzle.0);
        let rows = u64::from(d.height).div_ceil(block);
        Some((
            d.dimension,
            d.width.div_ceil(block) * size,
            rows,
            d.depth_or_array_size,
            d.sample_count,
            swizzle,
        ))
    };
    let want = bytes(&b.desc)?;
    map.get(&(b.data() as u64))?
        .iter()
        .map(|&r| r as This)
        .filter(|&r| r != placed)
        .find(|&r| {
            let a = resource(r);
            a.desc.flags & WRITTEN != 0
                && bytes(&a.desc) == Some(want)
                && matches!((&a.host, &b.host), (Some(x), Some(y)) if !std::sync::Arc::ptr_eq(x, y))
        })
}

#[cfg(windows)]
impl Drop for Resource {
    fn drop(&mut self) {
        #[cfg(feature = "diagnostics")]
        if self
            .host
            .as_ref()
            .is_some_and(|h| std::sync::Arc::strong_count(h) > 1)
        {
            // Counted, not a fault: another holder (a list, or a title
            // texture sharing the host copy) keeps it alive. Freed while a
            // list names it, it would be a GPU page fault.
            static OUTLIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = OUTLIVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!(
                    n,
                    desc = ?self.desc,
                    "a title texture was released while a list not yet reset names its host copy"
                );
            }
        }
        #[cfg(feature = "diagnostics")]
        if let Some(t) = self.host.as_ref().and_then(|h| h.made()) {
            use windows::core::Interface;
            life::note(t.as_raw() as usize, life::RELEASED, 0, life::holders(t));
        }
        crate::bindless::forget(std::ptr::from_ref::<Resource>(self) as usize);
        if self.desc.dimension != BUFFER {
            let mut map = TEXTURES_AT.lock().unwrap_or_else(|e| e.into_inner());
            let at = self.data() as u64;
            if let Some(list) = map.get_mut(&at) {
                list.retain(|&r| r != std::ptr::from_ref::<Resource>(self) as usize);
                if list.is_empty() {
                    map.remove(&at);
                }
            }
        }
        crate::descriptor::forget(std::ptr::from_ref::<Resource>(self) as usize);
        if self.desc.dimension == BUFFER {
            crate::shadow::unregister(
                std::ptr::from_ref::<Resource>(self) as usize,
                self.data() as u64,
            );
        }
    }
}

pub(crate) extern "system" fn create_committed(
    _: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes both descriptions (null is tolerated).
    let (Some(&heap), Some(&desc)) = (unsafe { (heap.as_ref(), desc.as_ref()) }) else {
        return E_INVALIDARG;
    };
    let Some(info) = footprint(&desc) else {
        tracing::warn!(?desc, "no size for this resource");
        return E_INVALIDARG;
    };
    tracing::debug!(
        dimension = desc.dimension,
        size = info.size,
        heap = heap.kind,
        "committed resource"
    );
    let memory = match Memory::for_resource(info, heap.kind) {
        Ok(memory) => memory,
        Err(hr) => return hr,
    };
    hand_out_resource(
        desc,
        heap,
        heap_flags,
        Backing::Committed(memory),
        state,
        clear,
        iid,
        out,
    )
}

/// Device method 0x3f8, inferred from the title's calls
/// (title+0x193e1b4: its back buffers, heap flag "allow display"): the
/// committed resource creation of the enhanced-barrier interfaces,
/// `(heap, heap flags, desc1, initial layout, clear value, protected
/// session, castable format count, castable formats, iid, out)`. The host
/// copy starts in the common state, as layouts are not tracked.
#[allow(clippy::too_many_arguments)] // the method's own arguments
pub(crate) extern "system" fn create_committed3(
    this: This,
    heap: *const HeapProperties,
    heap_flags: u32,
    desc: *const ResourceDesc,
    _layout: u32,
    clear: *const c_void,
    _protected: This,
    _castable_count: u32,
    _castable: *const u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    const COMMON: u32 = 0;
    create_committed(this, heap, heap_flags, desc, COMMON, clear, iid, out)
}

/// Registered page pools (64 KiB pages the title maps into tiled
/// resources by page index): first address and page count; a handle is an
/// index plus one, a removed pool leaves `None`.
static PAGE_POOLS: std::sync::Mutex<Vec<Option<(u64, u32)>>> = std::sync::Mutex::new(Vec::new());

fn page_pools() -> std::sync::MutexGuard<'static, Vec<Option<(u64, u32)>>> {
    PAGE_POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method 0x250: `(address, page count, handle out)`.
pub(crate) extern "system" fn register_page_pool(
    _: This,
    address: u64,
    pages: u32,
    out: *mut usize,
) -> HRESULT {
    if out.is_null() || pages == 0 || !address.is_multiple_of(KIB_64) {
        return E_INVALIDARG;
    }
    tracing::debug!(address = format_args!("{address:#x}"), pages, "page pool");
    let mut pools = page_pools();
    pools.push(Some((address, pages)));
    // SAFETY: checked non-null; the title passes room for a handle.
    unsafe { out.write(pools.len()) };
    S_OK
}

/// Device method 0x258.
pub(crate) extern "system" fn unregister_page_pool(_: This, handle: usize) -> HRESULT {
    match page_pools().get_mut(handle.wrapping_sub(1)) {
        Some(pool @ Some(_)) => {
            *pool = None;
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

/// Device method 0x428, one of the `ID3D12Device9` to `ID3D12Device11`
/// additions. From the title's call: a resource at a virtual
/// address the title mapped itself, `(address, desc1, initial barrier
/// layout, clear value, iid, out)`, as `CreatePlacedResourceX` with
/// enhanced barriers. GPU addresses are CPU addresses, so the resource is
/// a view of that memory. `D3D12_RESOURCE_DESC1` starts like the plain
/// description; its sampler feedback region is not needed.
pub(crate) extern "system" fn create_at_address(
    _: This,
    address: u64,
    desc: *const ResourceDesc,
    layout: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if address == 0 {
        return E_INVALIDARG;
    }
    tracing::debug!(
        address = format_args!("{address:#x}"),
        dimension = desc.dimension,
        width = desc.width,
        layout,
        "resource at an address"
    );
    const COMMON: u32 = 0;
    const DEFAULT: HeapProperties = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 1,
        visible_nodes: 1,
    };
    hand_out_resource(
        desc,
        DEFAULT,
        0,
        Backing::Address(address as *mut u8),
        COMMON,
        clear,
        iid,
        out,
    )
}

/// Textures the title placed in its own memory and views without a
/// resource object (device 0x230, the title's streamed and
/// interface textures), by address and description: a resource at that
/// address, made the first time a draw reads one.
/// shortcut: never released (one host texture per distinct address and
/// description viewed); release them when the title unmaps or reuses the
/// memory once streaming grows VRAM use.
#[cfg(windows)]
static PLACED_TEXTURES: std::sync::Mutex<std::collections::BTreeMap<(u64, [u32; 14]), usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Host bytes a texture placed at `address` with the resource description
/// `desc` (as words) would add if made now: 0 when it or a host texture of
/// its memory is live, `None` when the host cannot size it (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn placed_cost(address: u64, desc: &[u32; 14]) -> Option<u64> {
    let mut desc = *desc;
    (desc[1], desc[13]) = (0, 0);
    if let Some(&r) = PLACED_TEXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(address, desc))
        && current(r as This)
    {
        return Some(0);
    }
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    if d.dimension == BUFFER {
        return None;
    }
    if let Some(k) = memory_key(address, &d)
        && let Some(map) = MEMORY.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && map.get(&k).is_some_and(|w| w.strong_count() > 0)
    {
        return Some(0);
    }
    let h = host_desc(&d)?;
    let host = crate::host::host()?;
    // SAFETY: a plain query on a host description (same layout).
    let info = unsafe {
        host.device.GetResourceAllocationInfo(
            0,
            &[std::ptr::from_ref(&h)
                .cast::<windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC>()
                .read_unaligned()],
        )
    };
    Some(info.SizeInBytes)
}

/// The resource for a texture placed at `address` with the resource
/// description `desc` (as words), made on first use.
#[cfg(windows)]
pub(crate) fn texture_at(address: u64, desc: &[u32; 14]) -> Option<This> {
    let mut map = PLACED_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    // Words 1 and 13 are padding (stack bytes in the title's records).
    let mut desc = *desc;
    (desc[1], desc[13]) = (0, 0);
    let desc = &desc;
    // A resource whose memory's host texture was replaced since (one with
    // more uses) is made again, sharing the new one.
    // shortcut: the old one is kept (view heap slots made from it view its
    // host texture until the title rewrites them).
    if let Some(&r) = map.get(&(address, *desc))
        && current(r as This)
    {
        return Some(r as This);
    }
    // SAFETY: 56 bytes in the description's layout.
    let d = unsafe { desc.as_ptr().cast::<ResourceDesc>().read_unaligned() };
    if d.dimension == BUFFER {
        return None;
    }
    let mut out = std::ptr::null();
    let made = create_at_address(
        std::ptr::null(),
        address,
        &d,
        0,
        std::ptr::null(),
        &RESOURCE_IIDS[0],
        &mut out,
    );
    if made != S_OK {
        return None;
    }
    map.insert((address, *desc), out as usize);
    resource(out).host.is_some().then_some(out)
}

pub(crate) extern "system" fn create_placed(
    _: This,
    heap: This,
    offset: u64,
    desc: *const ResourceDesc,
    state: u32,
    clear: *const c_void,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if heap.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our heaps.
    let h = unsafe { &*heap.cast::<Heap>() };
    let fits = footprint(&desc).is_some_and(|info| {
        offset.is_multiple_of(info.alignment)
            && offset
                .checked_add(info.size)
                .is_some_and(|end| end <= h.desc.size)
    });
    if !fits {
        tracing::warn!(
            ?desc,
            offset,
            heap = h.desc.size,
            "placed resource does not fit"
        );
        return E_INVALIDARG;
    }
    object::add_ref(heap);
    let backing = Backing::Placed { heap, offset };
    hand_out_resource(
        desc,
        h.desc.properties,
        h.desc.flags,
        backing,
        state,
        clear,
        iid,
        out,
    )
}

extern "system" fn resource_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        RESOURCE,
        iid,
        object::is(iid, &RESOURCE_IIDS).then_some(this),
        out,
    )
}
extern "system" fn resource_release(this: This) -> u32 {
    object::release_boxed::<Resource>(this)
}
/// Memory is always mapped (subresources are not told apart yet); a null
/// `out` only asks for residency.
extern "system" fn map(this: This, _sub: u32, _read: *const c_void, out: *mut *mut u8) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(resource(this).data()) };
    }
    S_OK
}
extern "system" fn unmap(_: This, _sub: u32, _written: *const c_void) {}
extern "system" fn resource_desc(this: This, out: *mut ResourceDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(resource(this).desc) };
    }
}
/// Device method `GetCustomHeapProperties`, returning its struct through a
/// hidden first argument: what a standard heap type is as a custom heap.
/// Memory is unified and cache-coherent (as the architecture query says),
/// so every type is in pool L0, default heaps are not CPU-visible and the
/// others are write-back.
pub(crate) extern "system" fn custom_heap_properties(
    out: *mut HeapProperties,
    _: This,
    nodes: u32,
    kind: u32,
) -> *mut HeapProperties {
    const CUSTOM: u32 = 4;
    const NOT_AVAILABLE: u32 = 1;
    const WRITE_BACK: u32 = 3;
    const L0: u32 = 1;
    let nodes = nodes.max(1);
    let cpu_pages = match kind {
        1 => NOT_AVAILABLE,
        2 | 3 => WRITE_BACK,
        _ => 0,
    };
    let properties = HeapProperties {
        kind: CUSTOM,
        cpu_pages,
        pool: if cpu_pages == 0 { 0 } else { L0 },
        creation_nodes: nodes,
        visible_nodes: nodes,
    };
    // SAFETY: the title passes room for the result (null is tolerated).
    if let Some(out) = unsafe { out.as_mut() } {
        *out = properties;
    }
    out
}

extern "system" fn gpu_address(this: This) -> u64 {
    let r = resource(this);
    let at = r.data() as u64;
    // The console's GPU addresses fit in 40 bits; its ray-tracing builder
    // refuses others (diagnostics: which memory breaks that).
    #[cfg(feature = "diagnostics")]
    if at >> 40 != 0 {
        static ONCE: [std::sync::Once; 2] = [std::sync::Once::new(), std::sync::Once::new()];
        let backing = match r.backing {
            Backing::Committed(ref m) => format!("committed, attributes {:?}", m.attributes),
            Backing::Placed { offset, .. } => format!("placed in a heap at {offset:#x}"),
            Backing::Address(_) => "at a title address".into(),
        };
        ONCE[usize::from(r.desc.dimension == BUFFER)].call_once(|| {
            tracing::warn!(address = format_args!("{at:#x}"), backing, desc = ?r.desc, "a GPU address above 40 bits")
        });
    }
    at
}
extern "system" fn heap_properties(
    this: This,
    properties: *mut HeapProperties,
    flags: *mut u32,
) -> HRESULT {
    let r = resource(this);
    // SAFETY: either pointer may be null; otherwise the title passes room.
    unsafe {
        if let Some(p) = properties.as_mut() {
            *p = r.heap;
        }
        if let Some(f) = flags.as_mut() {
            *f = r.heap_flags;
        }
    }
    S_OK
}

/// IUnknown 3, object 4, device child 1, heap 1.
static HEAP_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<HEAP, 24>());
    f[0] = heap_query as *const ();
    f[2] = heap_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = heap_desc as *const (); // 0x40
    Table(f)
};

/// IUnknown 3, object 4, device child 1, resource 10 (7 as on PC, then 3
/// console ones).
static RESOURCE_FUNCTIONS: Table<32> = {
    let mut f = object::d3d12_object(object::missing_table::<RESOURCE, 32>());
    f[0] = resource_query as *const ();
    f[2] = resource_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = map as *const (); // 0x40
    f[9] = unmap as *const (); // 0x48
    f[10] = resource_desc as *const (); // 0x50
    f[11] = gpu_address as *const (); // 0x58
    f[14] = heap_properties as *const (); // 0x70
    Table(f)
};

#[cfg(test)]
pub(crate) fn test_buffer(width: u64) -> This {
    let heap = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };
    let desc = ResourceDesc {
        dimension: BUFFER,
        alignment: 0,
        width,
        height: 1,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: 0,
        sample_count: 1,
        sample_quality: 0,
        layout: 1,
        flags: 0,
    };
    let mut out = std::ptr::null();
    let hr = create_committed(
        std::ptr::null(),
        &heap,
        0,
        &desc,
        0,
        std::ptr::null(),
        &RESOURCE_IIDS[0],
        &mut out,
    );
    assert_eq!(hr, S_OK);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::object::slot;

    #[test]
    fn a8_unorm_is_not_in_the_r8_typeless_family() {
        // DXGI_FORMAT values: 60 R8_TYPELESS, 61 R8_UNORM, 62 R8_UINT,
        // 63 R8_SNORM, 64 R8_SINT, 65 A8_UNORM. The R8 typeless family is
        // 60..=64; A8_UNORM has no typeless family and cannot be cast to R8,
        // so it must stand alone rather than fold into R8_TYPELESS.
        assert_eq!(family(60), 60);
        for f in 61..=64 {
            assert_eq!(family(f), 60);
        }
        assert_eq!(family(65), 65);
        // Boundaries: 59 belongs to the preceding family, 66 is unmapped.
        assert_eq!(family(59), 53);
        assert_eq!(family(66), 66);
    }

    type Release = extern "system" fn(This) -> u32;
    type Map = extern "system" fn(This, u32, *const c_void, *mut *mut u8) -> HRESULT;
    type Address = extern "system" fn(This) -> u64;

    const PROPERTIES: HeapProperties = HeapProperties {
        kind: 1,
        cpu_pages: 0,
        pool: 0,
        creation_nodes: 0,
        visible_nodes: 0,
    };

    pub(crate) fn buffer(width: u64) -> ResourceDesc {
        ResourceDesc {
            dimension: BUFFER,
            alignment: 0,
            width,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: 0,
            sample_count: 1,
            sample_quality: 0,
            layout: 1,
            flags: 0,
        }
    }

    pub(crate) fn texture(width: u64, height: u32, format: u32, mips: u16) -> ResourceDesc {
        ResourceDesc {
            dimension: 3,
            width,
            height,
            format,
            mip_levels: mips,
            layout: 0,
            ..buffer(0)
        }
    }

    /// A 3D texture.
    #[cfg(windows)]
    pub(crate) fn volume(width: u64, height: u32, depth: u16, format: u32) -> ResourceDesc {
        ResourceDesc {
            dimension: TEXTURE_3D,
            depth_or_array_size: depth,
            ..texture(width, height, format, 1)
        }
    }

    /// `desc` with resource flags.
    #[cfg(windows)]
    pub(crate) fn flagged(desc: ResourceDesc, flags: u32) -> ResourceDesc {
        ResourceDesc { flags, ..desc }
    }

    /// A committed resource.
    #[cfg(windows)]
    /// The title memory of a committed resource of ours.
    pub(crate) fn committed_memory(this: This) -> &'static mut [u8] {
        let Backing::Committed(ref memory) = resource(this).backing else {
            panic!("not committed");
        };
        // SAFETY: the resource's own allocation, alive while the test holds
        // the resource.
        unsafe { std::slice::from_raw_parts_mut(memory.ptr.as_ptr(), memory.layout.size()) }
    }

    pub(crate) fn committed(desc: &ResourceDesc, state: u32) -> This {
        let null = std::ptr::null();
        let mut made = null;
        let iid = &RESOURCE_IIDS[0];
        let hr = create_committed(
            null,
            &PROPERTIES,
            0,
            desc,
            state,
            null.cast(),
            iid,
            &mut made,
        );
        assert_eq!(hr, S_OK);
        made
    }

    fn heap(size: u64) -> This {
        let desc = HeapDesc {
            size,
            properties: PROPERTIES,
            alignment: 0,
            flags: 0,
        };
        let mut heap = std::ptr::null();
        assert_eq!(
            create_heap(std::ptr::null(), &desc, &HEAP_IIDS[0], &mut heap),
            S_OK
        );
        heap
    }

    /// Title textures of one memory share a key in any format of the same
    /// element; another address, shape, element size or a depth texture is
    /// another memory. The library's own layout pick resolves as spelled.
    #[test]
    fn one_memory_one_key_in_any_format_of_its_element() {
        let a = ResourceDesc {
            flags: 4,
            ..texture(192, 108, 42, 1)
        };
        let b = ResourceDesc {
            format: 67,
            flags: 0,
            ..a
        };
        let key = memory_key(0x1_0000, &a);
        assert!(key.is_some());
        assert_eq!(key, memory_key(0x1_0000, &b));
        assert_eq!(
            key,
            memory_key(0x1_0000, &ResourceDesc { layout: 0x105, ..b })
        );
        assert_ne!(key, memory_key(0x2_0000, &a));
        assert_ne!(key, memory_key(0x1_0000, &ResourceDesc { width: 96, ..a }));
        assert_ne!(key, memory_key(0x1_0000, &ResourceDesc { format: 10, ..a }));
        assert_ne!(
            key,
            memory_key(0x1_0000, &ResourceDesc { layout: 0x102, ..a })
        );
        assert_ne!(
            key,
            memory_key(
                0x1_0000,
                &ResourceDesc {
                    flags: 2,
                    format: 40,
                    ..a
                }
            )
        );
        assert_eq!(memory_key(0x1_0000, &buffer(256)), None);
    }

    /// Castable formats: every format of the same element but typeless and
    /// depth ones; block formats among block formats of their block size.
    #[test]
    fn castable_formats_share_the_element() {
        let c = castable(42);
        for f in [67, 28, 29, 41, 24, 26, 87, 35] {
            assert!(c.contains(&f), "{f}");
        }
        for f in [42, 39, 40, 45, 27, 10, 56] {
            assert!(!c.contains(&f), "{f}");
        }
        let bc1 = castable(71);
        assert!(bc1.contains(&72) && bc1.contains(&80) && bc1.contains(&81));
        assert!(!bc1.contains(&70) && !bc1.contains(&98) && !bc1.contains(&17));
        assert!(castable(98).contains(&95) && castable(98).contains(&77));
        assert!(castable(53).contains(&56) && !castable(53).contains(&55));
    }

    /// A host that refuses one castable format refuses the whole list (as
    /// vkd3d-proton does R10G10B10_XR_BIAS_A2_UNORM): the others are kept,
    /// the sRGB twin a presented texture needs among them; a host that
    /// refuses them together but each alone takes none.
    #[test]
    fn castable_formats_a_host_takes_are_kept() {
        let wanted = castable(28);
        assert!(wanted.contains(&89) && wanted.contains(&29));
        let vkd3d = |list: &[u32]| !list.contains(&89);
        let kept = castable_taken(&wanted, vkd3d);
        assert!(!kept.contains(&89) && kept.contains(&29));
        assert_eq!(kept.len(), wanted.len() - 1);
        assert!(castable_taken(&wanted, |list| list.len() == 1).is_empty());
        assert!(castable_taken(&wanted, |_| false).is_empty());
    }

    #[test]
    fn heaps_are_zeroed_aligned_memory() {
        let heap = heap(1 << 20);
        // SAFETY: a heap we just made.
        let memory = unsafe { &(*heap.cast::<Heap>()).memory };
        assert_eq!(memory.ptr.as_ptr() as u64 % KIB_64, 0);
        let mut back = std::mem::MaybeUninit::<HeapDesc>::uninit();
        slot::<extern "system" fn(This, *mut HeapDesc)>(heap, 0x40)(heap, back.as_mut_ptr());
        // SAFETY: written above.
        assert_eq!(unsafe { back.assume_init() }.size, 1 << 20);
        assert_eq!(slot::<Release>(heap, 0x10)(heap), 0);

        let bad = HeapDesc {
            size: 1 << 20,
            properties: PROPERTIES,
            alignment: 3,
            flags: 0,
        };
        let mut out = std::ptr::null();
        assert_eq!(
            create_heap(std::ptr::null(), &bad, &HEAP_IIDS[0], &mut out),
            E_INVALIDARG
        );
    }

    #[test]
    fn device_setup_heap_properties_and_resources_at_addresses() {
        let device = crate::device::device();
        // GetCustomHeapProperties (0xd0): the struct comes back through the
        // hidden first argument, which is also returned.
        type Custom =
            extern "system" fn(*mut HeapProperties, This, u32, u32) -> *mut HeapProperties;
        let mut p = PROPERTIES;
        let back = slot::<Custom>(device, 0xd0)(&mut p, device, 1, 2);
        assert_eq!(back, &raw mut p);
        assert_eq!(
            (
                p.kind,
                p.cpu_pages,
                p.pool,
                p.creation_nodes,
                p.visible_nodes
            ),
            (4, 3, 1, 1, 1),
            "upload: custom, write-back, L0"
        );
        slot::<Custom>(device, 0xd0)(&mut p, device, 1, 1);
        assert_eq!(p.cpu_pages, 1, "default: not CPU-visible");

        // 0x428: a buffer over memory the title owns, as the title asks.
        type At = extern "system" fn(
            This,
            u64,
            *const ResourceDesc,
            u32,
            *const c_void,
            *const Iid,
            *mut This,
        ) -> HRESULT;
        let memory = vec![0u8; 0x1_0000];
        let address = memory.as_ptr() as u64;
        let mut r = std::ptr::null();
        let create = slot::<At>(device, 0x428);
        let desc = buffer(0x1_0000);
        let null = std::ptr::null();
        assert_eq!(
            create(
                device,
                address,
                &desc,
                u32::MAX,
                null,
                &RESOURCE_IIDS[0],
                &mut r
            ),
            0
        );
        assert_eq!(slot::<Address>(r, 0x58)(r), address);
        assert_eq!(slot::<Release>(r, 0x10)(r), 0);
        // The title's memory is still there after the release.
        assert_eq!(memory[0xffff], 0);
        assert_ne!(
            create(device, 0, &desc, u32::MAX, null, &RESOURCE_IIDS[0], &mut r),
            0
        );
    }

    #[test]
    fn sizes_cover_every_mip() {
        let size = |d: &ResourceDesc| footprint(d).map(|i| i.size);
        assert_eq!(size(&buffer(256)), Some(KIB_64));
        // Textures take their console layout and its alignment (4 KiB
        // standard swizzle when the description leaves it to the library):
        // 512x512 BC7 with 10 mips is 0x56000 bytes, 4 KiB aligned, as on
        // the console.
        let layout = |d: &ResourceDesc| texture_layout(d).unwrap().size;
        let rgba = texture(256, 256, 28, 0);
        assert_eq!(size(&rgba), Some(layout(&rgba).next_multiple_of(4096)));
        let bc7 = footprint(&texture(512, 512, 98, 10));
        let console = AllocationInfo {
            size: 0x56000,
            alignment: 0x1000,
        };
        assert_eq!(bc7, Some(console));
        assert!(layout(&rgba) >= 4 * (256 * 256 * 4) / 3, "every mip");
        // BC1 is 8 bytes per 4x4 block: 1024x1024, one mip = 512 KiB.
        assert_eq!(size(&texture(1024, 1024, 71, 1)), Some(512 << 10));
        assert_eq!(size(&texture(16, 16, 66, 1)), None, "1-bit format");
        // Linear layout (1) and an explicit mode (64 KiB display, 0x10a).
        let linear = ResourceDesc {
            layout: 1,
            ..texture(100, 60, 28, 1)
        };
        assert_eq!(
            texture_layout(&linear).unwrap().planes[0]
                .layout
                .desc
                .swizzle
                .0,
            0
        );
        let display = ResourceDesc {
            layout: 0x10a,
            ..texture(100, 60, 28, 1)
        };
        assert_eq!(
            texture_layout(&display).unwrap().planes[0]
                .layout
                .desc
                .swizzle
                .0,
            10
        );

        let mut info = AllocationInfo {
            size: 0,
            alignment: 0,
        };
        let descs = [buffer(100), texture(256, 256, 28, 0)];
        allocation_info(&mut info, std::ptr::null(), 0, 2, descs.as_ptr());
        assert_eq!(
            info,
            AllocationInfo {
                size: KIB_64 + size(&descs[1]).unwrap(),
                alignment: KIB_64
            }
        );
        allocation_info(&mut info, std::ptr::null(), 0, 1, &texture(1, 1, 999, 1));
        assert_eq!(info.size, u64::MAX);
    }

    #[test]
    fn upload_footprints_follow_the_pc_rules() {
        let null = std::ptr::null();
        let mut layouts = [NO_FOOTPRINT; 2];
        let (mut rows, mut sizes, mut total) = ([0; 2], [0; 2], 0);
        let mut footprints = |desc: &ResourceDesc, first, count| {
            let (l, r, s) = (layouts.as_mut_ptr(), rows.as_mut_ptr(), sizes.as_mut_ptr());
            copyable_footprints(null, desc, first, count, 0, l, r, s, &mut total);
            (layouts, rows, sizes, total)
        };
        // 100x60 RGBA8, 2 mips: 400-byte rows pitched to 512.
        let (l, r, s, t) = footprints(&texture(100, 60, 28, 2), 0, 2);
        assert_eq!((l[0].row_pitch, r[0], s[0]), (512, 60, 400));
        // Mip 1 (50x30, 200-byte rows) starts after 59 pitched rows and one
        // packed row, rounded up to 512.
        assert_eq!(l[1].offset, (512 * 59 + 400u64).next_multiple_of(512));
        assert_eq!((l[1].width, l[1].height, r[1]), (50, 30, 30));
        assert_eq!(t, l[1].offset + 256 * 29 + 200);
        // BC1: rows of 4x4 blocks, 8 bytes each.
        let (_, r, s, _) = footprints(&texture(64, 64, 71, 1), 0, 1);
        assert_eq!((r[0], s[0]), (16, 128));
        let (_, _, _, t) = footprints(&texture(64, 64, 71, 1), 1, 1);
        assert_eq!(t, u64::MAX, "no second subresource");
    }

    /// Bytes at the lowest priority, and of them those lowering took down,
    /// follow every change of level and come back to where they began.
    #[cfg(windows)]
    #[test]
    fn lowered_bytes_are_those_lowering_took_down_until_anything_asks() {
        use super::residency::{LOW, LOWERED, NORMAL, NOT_RESIDENT};
        // (lowest priority, lowered) each change of level joins or leaves.
        assert_eq!(super::shares(NORMAL, LOWERED), (1, 1), "lowering");
        assert_eq!(
            super::shares(LOWERED, LOW),
            (0, -1),
            "a view asks: counted again"
        );
        assert_eq!(super::shares(LOWERED, NORMAL), (-1, -1), "a list uses it");
        assert_eq!(
            super::shares(NOT_RESIDENT, LOW),
            (1, 0),
            "a view's texture made resident"
        );
        assert_eq!(super::shares(LOW, NORMAL), (-1, 0));
        assert_eq!(
            super::shares(LOWERED, NOT_RESIDENT),
            (-1, -1),
            "evicted or dropped"
        );
        assert_eq!(super::shares(LOW, NOT_RESIDENT), (-1, 0));
        assert_eq!(super::shares(NORMAL, NOT_RESIDENT), (0, 0));
        // Any path of levels back to where it began leaves both as they were.
        let path = [
            NOT_RESIDENT,
            LOW,
            NORMAL,
            LOWERED,
            LOW,
            NORMAL,
            LOWERED,
            NOT_RESIDENT,
        ];
        let sum = path
            .windows(2)
            .map(|w| super::shares(w[0], w[1]))
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        assert_eq!(sum, (0, 0));
    }

    /// Textures of formats the host cannot render to or write (B5G5R5A1
    /// with unordered access, B4G4R4A4 as a target: NVIDIA) still get a host
    /// copy, and clearing one the host cannot render to leaves the device
    /// alive.
    #[cfg(windows)]
    #[test]
    fn raised_textures_are_made_resident_once_at_their_last_level() {
        use super::residency::{LOW, NORMAL, NOT_RESIDENT, plan};
        // a: a view, then a list; b: a list first; c: resident already.
        let raised = [
            ('a', NOT_RESIDENT, LOW),
            ('b', NOT_RESIDENT, NORMAL),
            ('a', LOW, NORMAL),
            ('c', LOW, NORMAL),
        ];
        let (make, levels) = plan(&raised, |&c| c as usize);
        assert_eq!(make, ['a', 'b']);
        assert_eq!(levels, [('b', NORMAL), ('a', NORMAL), ('c', NORMAL)]);
        assert_eq!(
            plan(&[('a', NOT_RESIDENT, LOW)], |&c| c as usize),
            (vec!['a'], vec![('a', LOW)])
        );
    }

    #[test]
    fn title_textures_are_resident_once_the_gpu_may_reach_them() {
        let _tables = crate::memory::tests::tables();
        use super::residency::{LOW, NORMAL, NOT_RESIDENT};
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let mut desc = texture(64, 64, 28, 1);
        desc.flags = 1;
        let mut image = null;
        let clear = [28, 0, 0, 0, 0];
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                0x4,
                clear.as_ptr().cast(),
                &RESOURCE_IIDS[0],
                &mut image
            ),
            S_OK
        );
        let copy = resource(image).host.clone().expect("a host texture");
        assert_eq!(copy.residency(), NOT_RESIDENT);
        assert!(host_resource(image).is_some());
        assert_eq!(copy.residency(), LOW);
        // A list clears it: made resident before it runs.
        crate::list::tests::clear(image);
        assert_eq!(copy.residency(), NORMAL);
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        drop(copy);
        assert_eq!(resource_release(image), 0);
    }

    /// A lowered texture no heap slot holds, idle long, is evicted; one a
    /// slot holds, or one reached since it was picked, is not; a slot
    /// taking an evicted one makes it resident again before the next lists.
    #[test]
    fn idle_textures_no_heap_slot_holds_are_evicted_and_a_slot_revives_them() {
        let _tables = crate::memory::tests::tables();
        use super::residency::{LOW, LOWERED, NOT_RESIDENT};
        use windows::core::Interface;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let mut desc = texture(64, 64, 28, 1);
        desc.flags = 1;
        let mut image = null;
        let clear = [28, 0, 0, 0, 0];
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                0x4,
                clear.as_ptr().cast(),
                &RESOURCE_IIDS[0],
                &mut image
            ),
            S_OK
        );
        let copy = resource(image).host.clone().expect("a host texture");
        crate::list::tests::clear(image);
        let list = host.new_list().unwrap();
        list.close();
        host.execute(&[&list]);
        let key = copy.texture().as_raw() as usize;
        {
            let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
            let entry = live.iter().find(|l| l.key == key).expect("a live entry");
            lower(&host.device, &[entry]);
            let later = now_ms() + crate::vram::EVICT_IDLE_MS;
            assert_eq!(
                evict(&host.device, &[entry], now_ms()),
                (0, 0),
                "reached just now"
            );
            assert_eq!(copy.residency(), LOWERED);
            heap_holds(None, Some(key));
            assert_eq!(
                evict(&host.device, &[entry], later),
                (0, 0),
                "a heap slot holds it"
            );
            assert_eq!(copy.residency(), LOWERED);
            heap_holds(Some(key), None);
            assert_eq!(
                evict(&host.device, &[entry], later),
                (1, entry.size()),
                "no slot holds it"
            );
            assert_eq!(copy.residency(), NOT_RESIDENT);
        }
        // A slot takes it: made resident before the next lists run.
        heap_holds(None, Some(key));
        {
            let mut raised = RAISED.lock().unwrap_or_else(|e| e.into_inner());
            revive(&mut raised);
            assert_eq!(copy.residency(), LOW, "revived");
            apply(&host.device, &mut raised);
        }
        heap_holds(Some(key), None);
        assert!(!HELD.lock().unwrap().evicted.contains(&key));
        assert_eq!(resource_release(image), 0);
    }

    /// A title texture nothing reaches is never made (the driver commits a
    /// texture's size when it makes one); its first reach makes it, with the
    /// state and formats it was planned with.
    #[test]
    fn title_textures_are_made_when_first_reached() {
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let desc = texture(64, 64, 28, 1);
        let mut image = null;
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                0x4,
                std::ptr::null(),
                &RESOURCE_IIDS[0],
                &mut image
            ),
            S_OK
        );
        let copy = resource(image).host.clone().expect("a host texture");
        assert!(copy.made().is_none());
        let (flags, format) = copy.flags_and_format();
        let state = copy.state.load(std::sync::atomic::Ordering::Relaxed);
        let planned = copy.castable_planned().to_vec();
        let texture = host_resource(image).expect("made on its first reach");
        assert!(copy.made().is_some());
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        assert_eq!((d.Flags.0 as u32, d.Format.0 as u32), (flags, format));
        assert_eq!(copy.state.load(std::sync::atomic::Ordering::Relaxed), state);
        assert_eq!(copy.castable(), planned);
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        drop(copy);
        assert_eq!(resource_release(image), 0);
    }

    /// A texture whose largest level the title has not mapped is made
    /// reserved where the host may (`crate::tiles`), backing the rest; once
    /// the title maps that level too, its next reach backs it, and both
    /// heaps are made resident and uploaded to without removing the device.
    /// Below tiled tier 2 it is committed whole. A reach other than the
    /// upload's that backs a level leaves the texture on the ready list,
    /// for a heap's next look to upload it: its watch went with its upload
    /// state.
    #[test]
    fn textures_back_only_the_levels_the_title_maps() {
        let _tables = crate::memory::tests::tables();
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        };
        let Some(host) = crate::host::host() else {
            println!("skipped: no host GPU");
            return;
        };
        const WINDOW: usize = 4 << 20;
        // 1024x1024 RGBA8, 11 levels, the 64 KiB standard swizzle.
        let mut desc = texture(1024, 1024, 28, 11);
        desc.layout = 0x100 | 9;
        let layout = texture_layout(&desc).unwrap().planes[0].layout.clone();
        let spans = crate::tiles::spans(&layout);
        let size = layout.size as usize;
        // Memory of its own around it (`crate::shadow` guards 4 MiB
        // windows), leaked: copies outlive the test. All but level 0 mapped,
        // write-watched as the title's pools, so its upload is tracked.
        // SAFETY: a fresh reservation.
        let reserved = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                3 * WINDOW + size,
                MEM_RESERVE | crate::watch::tests::MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert!(reserved != 0);
        let base = reserved.next_multiple_of(WINDOW);
        let level0 = (spans[0].0 as usize, spans[0].1 as usize);
        let commit = |from: usize, to: usize| {
            if from < to {
                // SAFETY: inside the reservation.
                let c = unsafe {
                    VirtualAlloc(
                        (base + from) as *const _,
                        to - from,
                        MEM_COMMIT,
                        PAGE_READWRITE,
                    )
                };
                assert!(!c.is_null());
            }
        };
        commit(0, level0.0);
        commit(level0.1, size);
        let null = std::ptr::null();
        let mut image = null;
        assert_eq!(
            create_at_address(
                null,
                base as u64,
                &desc,
                0,
                std::ptr::null(),
                &RESOURCE_IIDS[0],
                &mut image
            ),
            S_OK
        );
        let copy = resource(image).host.clone().expect("a host texture");
        let whole = copy.size();
        let texture = host_resource(image).expect("made on its first reach");
        if !crate::caps::reserved_textures(&host.caps) {
            assert!(copy.tiles.get().is_none(), "committed below tier 2");
            return;
        }
        let tiles = copy.tiles.get().expect("reserved: a level is not mapped");
        assert!(
            copy.size() < whole,
            "level 0 not backed: {} of {whole}",
            copy.size()
        );
        if crate::tiles::pool::on() {
            assert!(tiles.pooled(), "pooled reserved texture takes tiles from shared heaps");
        } else {
            assert_eq!(copy.pages.objects().len(), 1);
        }
        assert!(tiles.due(u64::MAX), "level 0 still to back");
        // Uploaded as it is.
        let list = host.new_list().unwrap();
        crate::texture::upload_changed(&list, None, image, texture);
        list.close();
        host.execute(&[&list]);
        assert!(copy.staging.lock().unwrap().is_some());
        // The title maps level 0: the next reach backs it.
        commit(level0.0, level0.1);
        // SAFETY: committed above.
        unsafe { std::ptr::write_bytes(base as *mut u8, 0x5a, size) };
        crate::tiles::remapped(base + level0.0, level0.1 - level0.0);
        let before = copy.size();
        crate::texture::MARKED.take();
        assert!(host_resource(image).is_some());
        assert!(copy.size() > before, "level 0 backed");
        assert!(
            crate::texture::MARKED.take().contains(&(image as usize)),
            "listed for its next upload"
        );
        if crate::tiles::pool::on() {
            assert!(tiles.pooled());
        } else {
            assert_eq!(copy.pages.objects().len(), 2);
        }
        assert!(!tiles.due(u64::MAX), "every level backed");
        // Made resident and uploaded to.
        let list = host.new_list().unwrap();
        crate::texture::upload_changed(&list, None, image, texture);
        list.close();
        host.execute(&[&list]);
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        drop(copy);
        assert_eq!(resource_release(image), 0);
    }

    /// Idle textures are lowered, never evicted: one a list used stays
    /// resident at the lowest priority, and the GPU still reaches it with no
    /// raise in between (as heap-indexing shaders do: no list names it); its
    /// next use raises it again.
    #[test]
    fn idle_textures_are_lowered_not_evicted() {
        let _tables = crate::memory::tests::tables();
        use super::residency::{LOWERED, NORMAL};
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::Interface;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let mut desc = texture(64, 64, 28, 1);
        desc.flags = 1;
        let mut image = null;
        let clear = [28, 0, 0, 0, 0];
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &desc,
                0x4,
                clear.as_ptr().cast(),
                &RESOURCE_IIDS[0],
                &mut image
            ),
            S_OK
        );
        let copy = resource(image).host.clone().expect("a host texture");
        // A list uses it; a submission makes it resident.
        crate::list::tests::clear(image);
        assert_eq!(copy.residency(), NORMAL);
        let submit = |record: &dyn Fn(&crate::host::HostList)| {
            let list = host.new_list().unwrap();
            record(&list);
            list.close();
            host.execute(&[&list]);
        };
        submit(&|_| {});
        {
            let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
            let key = copy.texture().as_raw() as usize;
            let entry = live.iter().find(|l| l.key == key).expect("a live entry");
            assert_eq!(
                copy.residency(),
                NORMAL,
                "not lowered by another submission"
            );
            assert_eq!(lower(&host.device, &[entry]), entry.size());
        }
        assert_eq!(
            copy.residency(),
            LOWERED,
            "still resident, at the lowest priority"
        );
        // The GPU reads it with nothing raising it first.
        // SAFETY: a plain query of a live texture.
        let d = unsafe { copy.texture().GetDesc() };
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0;
        // SAFETY: an out structure for one subresource.
        unsafe {
            host.device.GetCopyableFootprints(
                &d,
                0,
                1,
                0,
                Some(&mut footprint),
                None,
                None,
                Some(&mut total),
            )
        };
        let (out, _) = host.shared_buffer(total).unwrap();
        let state =
            D3D12_RESOURCE_STATES(copy.state.load(std::sync::atomic::Ordering::Relaxed) as i32);
        submit(&|list| {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the copy does not release.
                pResource: unsafe { std::mem::transmute_copy(copy.texture()) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&out) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: footprint,
                },
            };
            let source = D3D12_RESOURCE_STATE_COPY_SOURCE;
            // SAFETY: an open list; live resources, the texture in `state`.
            unsafe {
                if state != source {
                    list.list.ResourceBarrier(&[crate::host::transition(
                        copy.texture(),
                        state,
                        source,
                    )]);
                }
                list.gpu_op();
                list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                if state != source {
                    list.list.ResourceBarrier(&[crate::host::transition(
                        copy.texture(),
                        source,
                        state,
                    )]);
                }
            }
            list.keep(&out);
        });
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        crate::list::tests::clear(image);
        assert_eq!(copy.residency(), NORMAL, "raised again by its next use");
        drop(copy);
        assert_eq!(resource_release(image), 0);
    }

    #[test]
    #[cfg(windows)]
    fn a_format_keeps_only_the_uses_it_has_or_all_without_an_answer() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_FORMAT_SUPPORT1, D3D12_FORMAT_SUPPORT1_RENDER_TARGET,
            D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW,
        };
        let both = TARGET | UNORDERED;
        let left = |support| flags_the_format_takes(support, both);
        assert_eq!(left(None), both);
        assert_eq!(left(Some(D3D12_FORMAT_SUPPORT1(0))), 0);
        assert_eq!(left(Some(D3D12_FORMAT_SUPPORT1_RENDER_TARGET)), TARGET);
        assert_eq!(
            left(Some(D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW)),
            UNORDERED
        );
    }

    #[test]
    fn a_stand_in_serves_only_where_the_format_lacks_a_use_it_has() {
        let pairs = [(67, 26), (86, 28)];
        // 67 neither, 86 rendering only; both stand-ins have both.
        let takes = |f: u32| match f {
            67 => 0,
            86 => 1,
            _ => 5,
        };
        assert_eq!(stand_ins_needed(&pairs, takes), pairs);
        assert_eq!(stand_ins_needed(&pairs, |_| 5), Vec::<(u32, u32)>::new());
        // A stand-in lacking a use is no help.
        assert_eq!(
            stand_ins_needed(&pairs, |f| if f == 26 { 4 } else { takes(f) }),
            [(86, 28)]
        );
    }

    /// The table itself, not a copy of it: a host that renders to B5G5R5A1
    /// but has no unordered access to it must get a stand-in for it, since
    /// compute passes write that format and later draws read it (without
    /// one the writes are dropped and every read is zero), and a host with
    /// both uses must get none.
    #[test]
    fn a_stand_in_keeps_the_precision_of_its_format() {
        // Bits that tell neighbouring values apart in a format's coarsest
        // channel (floats: the mantissa; normalised: all of them).
        let bits = |format: u32| match format {
            10 => 10,
            26 => 5,
            28 => 8,
            67 => 9,
            86 => 5,
            other => panic!("format {other} has no precision listed"),
        };
        for (format, stand_in) in STAND_INS {
            assert!(
                bits(stand_in) >= bits(format),
                "stand-in {stand_in} of {format} is coarser"
            );
        }
    }

    /// The table itself, not a copy of it: a host that renders to B5G5R5A1
    /// but has no unordered access to it must get a stand-in for it, since
    /// compute passes write that format and later draws read it (without
    /// one the writes are dropped and every read is zero), and a host with
    /// both uses must get none.
    #[test]
    fn the_stand_in_table_covers_a_format_without_unordered_access() {
        const RENDER_ONLY: u32 = 1;
        let lacks_writes = |f: u32| if f == 86 { RENDER_ONLY } else { 5 };
        assert!(stand_ins_needed(&STAND_INS, lacks_writes).contains(&(86, 28)));
        assert!(stand_ins_needed(&STAND_INS, |_| 5).is_empty());
    }

    #[test]
    fn a_written_texture_in_a_format_the_host_cannot_write_takes_its_stand_in() {
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        for own in STAND_INS.map(|(format, _)| format) {
            let stand_in = written_format(own);
            if stand_in == own {
                eprintln!("format {own}: the host has every use, nothing tested");
                continue;
            }
            let make = |flags| {
                let mut desc = texture(64, 64, own, 1);
                desc.flags = flags;
                let mut image = null;
                let clear = [own, 0, 0, 0, 0];
                assert_eq!(
                    create_committed(
                        null,
                        &PROPERTIES,
                        0,
                        &desc,
                        0x4,
                        clear.as_ptr().cast(),
                        &RESOURCE_IIDS[0],
                        &mut image
                    ),
                    S_OK
                );
                image
            };
            // Rendered to and written: the stand-in, with both uses; its
            // views need no format of their own.
            let written = make(5);
            let t = host_resource(written).unwrap();
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            assert_eq!((d.Format.0 as u32, d.Flags.0 as u32), (stand_in, 5));
            assert_eq!(view_format(written), None);
            assert!(
                mixes_stand_in(own, stand_in)
                    && mixes_stand_in(stand_in, own)
                    && !mixes_stand_in(own, own)
            );
            // The title's unordered view of its own format is made: a null
            // one would drop every write.
            let heap = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                ..Default::default()
            };
            // SAFETY: a plain creation.
            let heap: ID3D12DescriptorHeap =
                unsafe { host.device.CreateDescriptorHeap(&heap) }.unwrap();
            // SAFETY: a live heap.
            let at = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
            let view = crate::descriptor::View::Unordered(
                written as usize,
                0,
                Some([own, 4, 0, 0, 0, 0, 0, 0, 0, 0]),
            );
            // shortcut: a stand-in castable to the format keeps the view in
            // that format, which the host does not write; checked for the
            // formats it is not castable to.
            if !castable(stand_in).contains(&own) {
                assert!(
                    crate::descriptor::host::make_view(&view, at).is_some(),
                    "format {own}: no unordered view"
                );
            }
            // SAFETY: a plain query.
            assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
            // Only sampled: its own format, whose bytes it keeps.
            let sampled = make(0);
            let s = host_resource(sampled).unwrap();
            // SAFETY: a live resource.
            assert_eq!(unsafe { s.GetDesc() }.Format.0 as u32, own);
            assert_eq!(resource_release(sampled), 0);
            assert_eq!(resource_release(written), 0);
        }
    }

    #[test]
    fn textures_lose_the_uses_the_host_lacks() {
        let _tables = crate::memory::tests::tables();
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        for (format, flags) in [(86, 5), (115, 1), (115, 5), (28, 5)] {
            let mut desc = texture(64, 64, format, 1);
            desc.flags = flags;
            let mut image = null;
            let clear = [format, 0, 0, 0, 0];
            assert_eq!(
                create_committed(
                    null,
                    &PROPERTIES,
                    0,
                    &desc,
                    0x4,
                    clear.as_ptr().cast(),
                    &RESOURCE_IIDS[0],
                    &mut image
                ),
                S_OK
            );
            let t = host_resource(image).unwrap_or_else(|| panic!("format {format} flags {flags}"));
            // SAFETY: a live resource.
            let left = unsafe { t.GetDesc() }.Flags.0 as u32;
            assert_eq!(left, supported_flags(&host.device, written_format(format), flags));
            assert_eq!(renderable(t), left & TARGET != 0);
            if format == 28 {
                assert_eq!(left, flags);
            }
            if format != 28 && left == flags && written_format(format) == format {
                eprintln!("format {format} flags {flags}: the host has every use, nothing tested");
            }
            crate::list::tests::clear(image);
            // SAFETY: a plain query.
            assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
            assert_eq!(resource_release(image), 0);
        }
    }

    #[test]
    fn depth_stencil_footprints_follow_the_pc_plane_order() {
        // Native D3D12 reports the same layout for both depth/stencil families
        // and their view formats. Mips vary fastest, then array slices, then planes.
        let expected = [
            (512, 39, 16, 8),
            (4_608, 39, 8, 4),
            (6_656, 39, 16, 8),
            (10_752, 39, 8, 4),
            (12_800, 60, 16, 8),
            (16_896, 60, 8, 4),
            (18_944, 60, 16, 8),
            (23_040, 60, 8, 4),
        ];
        for format in (19..=22).chain(44..=47) {
            let desc = ResourceDesc {
                depth_or_array_size: 2,
                ..texture(16, 8, format, 2)
            };
            let mut layouts = [NO_FOOTPRINT; 8];
            let (mut rows, mut sizes, mut total) = ([0; 8], [0; 8], 0);
            copyable_footprints(
                std::ptr::null(),
                &desc,
                0,
                8,
                512,
                layouts.as_mut_ptr(),
                rows.as_mut_ptr(),
                sizes.as_mut_ptr(),
                &mut total,
            );

            assert_eq!(
                layouts.map(|l| (l.offset, l.format, l.width, l.height)),
                expected,
                "format {format}"
            );
            assert!(
                layouts.iter().all(|l| l.depth == 1 && l.row_pitch == 512),
                "format {format}"
            );
            assert_eq!(rows, [8, 4, 8, 4, 8, 4, 8, 4], "format {format}");
            assert_eq!(sizes, [64, 32, 64, 32, 16, 8, 16, 8], "format {format}");
            assert_eq!(total, 24_072, "format {format}");
            assert!(subresource(&desc, 8).is_none(), "format {format}");
        }
    }

    /// A 4x4 texture filled from a title buffer through our list and queue,
    /// then read back from the host GPU.
    #[cfg(windows)]
    #[test]
    fn buffer_data_reaches_the_host_texture() {
        let _tables = crate::memory::tests::tables();
        use windows::Win32::Graphics::Direct3D12::*;
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let null = std::ptr::null();
        let iid = &RESOURCE_IIDS[0];
        const COPY_DEST: u32 = 0x400;
        let (mut image, mut source) = (null, null);
        let rgba = texture(4, 4, 28, 1);
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &rgba,
                COPY_DEST,
                null.cast(),
                iid,
                &mut image
            ),
            S_OK
        );
        assert_eq!(
            create_committed(
                null,
                &PROPERTIES,
                0,
                &buffer(1024),
                0,
                null.cast(),
                iid,
                &mut source
            ),
            S_OK
        );
        let (data, _) = buffer_bytes(source).unwrap();
        // SAFETY: the buffer holds 1024 bytes.
        let bytes = unsafe { std::slice::from_raw_parts_mut(data, 1024) };
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }

        let queue_iid = guid(
            0x0ec870a6,
            0x5d7e,
            0x4c22,
            [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
        );
        let allocator_iid = guid(
            0x6102dee4,
            0xaf59,
            0x4b09,
            [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
        );
        let list_iid = guid(
            0x5b160d0f,
            0xac1b,
            0x4185,
            [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
        );
        let (mut queue, mut allocator, mut list) = (null, null, null);
        let queue_desc = [0u32; 4];
        assert_eq!(
            crate::queue::create(null, queue_desc.as_ptr().cast(), &queue_iid, &mut queue),
            S_OK
        );
        assert_eq!(
            crate::list::create_allocator(null, 0, &allocator_iid, &mut allocator),
            S_OK
        );
        assert_eq!(
            crate::list::create_list(null, 0, 0, allocator, null, &list_iid, &mut list),
            S_OK
        );

        #[repr(C)]
        struct Location {
            resource: This,
            kind: u32,
            footprint: PlacedFootprint,
        }
        let rows = PlacedFootprint {
            offset: 0,
            format: 28,
            width: 4,
            height: 4,
            depth: 1,
            row_pitch: 256,
        };
        let to = Location {
            resource: image,
            kind: 0,
            footprint: PlacedFootprint { offset: 0, ..rows },
        };
        let from = Location {
            resource: source,
            kind: 1,
            footprint: rows,
        };
        type Copy =
            extern "system" fn(This, *const Location, u32, u32, u32, *const Location, *const u8);
        slot::<Copy>(list, 0x80)(list, &to, 0, 0, 0, &from, null.cast());
        slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list);
        slot::<extern "system" fn(This, u32, *const This)>(queue, 0x50)(queue, 1, &list);

        // Read the host texture back into a readback buffer.
        let readback_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let readback_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 1024,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut readback: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a readback buffer.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &readback_heap,
                    D3D12_HEAP_FLAG_NONE,
                    &readback_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
        }
        let readback = readback.unwrap();
        let host_image = host_resource(image).unwrap();
        let back = host.new_list().unwrap();
        let (_, before) = host_transition(image, 0x800).unwrap();
        // The upload list holds the texture until it is reset.
        assert!(std::sync::Arc::strong_count(&host_copy(image).unwrap()) > 2);
        use windows::core::Interface;
        let out_to = Location {
            resource: readback.as_raw().cast_const().cast(),
            kind: 1,
            footprint: rows,
        };
        let out_from = Location {
            resource: host_image.as_raw().cast_const().cast(),
            kind: 0,
            footprint: to.footprint,
        };
        // SAFETY: an open list, live resources, locations in the host layout.
        unsafe {
            back.list.ResourceBarrier(&[crate::host::transition(
                host_image,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            back.gpu_op();
            back.list.CopyTextureRegion(
                (&raw const out_to).cast(),
                0,
                0,
                0,
                (&raw const out_from).cast(),
                None,
            );
        }
        back.close();
        host.execute(&[&back]);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the copy finished (execute waits); the buffer is 1024 bytes.
        let read = unsafe {
            readback
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: 0,
                        End: 1024,
                    }),
                    Some(&mut mapped),
                )
                .unwrap();
            std::slice::from_raw_parts(mapped.cast::<u8>(), 1024)
        };
        for row in 0..4 {
            let at = row * 256;
            assert_eq!(read[at..at + 16], bytes[at..at + 16], "row {row}");
        }
    }

    #[test]
    fn committed_and_placed_resources_map_at_their_gpu_address() {
        let null = std::ptr::null();
        let mut committed = null;
        let hr = create_committed(
            null,
            &PROPERTIES,
            0,
            &buffer(256),
            0,
            null.cast(),
            &RESOURCE_IIDS[0],
            &mut committed,
        );
        assert_eq!(hr, S_OK);
        let mut data = std::ptr::null_mut();
        assert_eq!(
            slot::<Map>(committed, 0x40)(committed, 0, null.cast(), &mut data),
            S_OK
        );
        assert_eq!(slot::<Address>(committed, 0x58)(committed), data as u64);
        // SAFETY: the buffer is at least 256 zeroed bytes.
        assert_eq!(unsafe { *data.add(255) }, 0);
        assert_eq!(slot::<Release>(committed, 0x10)(committed), 0);

        let heap = heap(4 * KIB_64);
        let place = |offset, desc: &ResourceDesc, out: &mut This| {
            create_placed(
                null,
                heap,
                offset,
                desc,
                0,
                null.cast(),
                &RESOURCE_IIDS[0],
                out,
            )
        };
        let mut placed = null;
        assert_eq!(place(KIB_64, &buffer(KIB_64), &mut placed), S_OK);
        // SAFETY: a heap we made.
        let base = unsafe { (*heap.cast::<Heap>()).memory.ptr.as_ptr() } as u64;
        assert_eq!(slot::<Address>(placed, 0x58)(placed), base + KIB_64);
        let mut other = null;
        assert_eq!(
            place(4 * KIB_64, &buffer(1), &mut other),
            E_INVALIDARG,
            "past the end"
        );
        assert_eq!(
            place(100, &buffer(1), &mut other),
            E_INVALIDARG,
            "misaligned"
        );
        // The resource keeps the heap alive.
        assert_eq!(slot::<Release>(heap, 0x10)(heap), 1);
        assert_eq!(slot::<Release>(placed, 0x10)(placed), 0);
    }
}

