//! The title's immediate samplers as descriptors in a reserved part of
//! every host sampler heap, not as static samplers.
//!
//! A DXIL pipeline loaded from an `ID3D12PipelineLibrary` was seen to sample
//! with other static samplers than its root signature declares when the
//! process had seen distinct static samplers in another order than the one
//! that stored it, and a pipeline then made on the device from the same
//! description came back with the same wrong code while the loaded one was
//! alive (`docs/TODO/scene-blocker.md`). The order is not ours to fix: others
//! in the process (overlays, our own passes) create static samplers too.
//!
//! So host pipelines declare none. Each distinct sampler description has one
//! slot in [`FIRST`]..[`FIRST`] + [`RESERVED`] of every host sampler heap,
//! the same in all of them, picked by a hash of its fields (the next free
//! one on a collision) and written once into every heap. A stage's samplers
//! are one descriptor table, one range per sampler register at that slot's
//! offset from [`FIRST`]; the shader code is unchanged (same registers and
//! space). The offsets are in the root signature, which names a pipeline in
//! the library and which the library checks on a load: a slot that differs
//! from the stored one can only miss, never load code made for another.
//! The heap's last slot stays null: translated shaders clamp sampler heap
//! indices to it (`victory_shader::emit::HEAP_SAMPLERS`).
//!
//! A sampler that gets no slot (all taken, or a border colour a descriptor
//! cannot hold) leaves its pipeline on static samplers, which never goes
//! through the library (`super::host`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use victory_shader::emit::{HEAP_SAMPLERS, SAMPLER_SPACE, StaticSampler};
use windows::Win32::Graphics::Direct3D12::*;

use crate::host::host;

/// Slots reserved for immediate samplers (the title's cache held 21
/// distinct ones).
pub(crate) const RESERVED: u32 = 256;
/// The first reserved slot: the part ends just below the heap's last slot,
/// which stays null.
pub(crate) const FIRST: u32 = HEAP_SAMPLERS - 1 - RESERVED;
const _: () = assert!(FIRST + RESERVED < HEAP_SAMPLERS, "the heap's last slot stays null");

/// A description's fields as words: what tells two samplers apart.
type Key = [u32; 13];

fn key(d: &D3D12_SAMPLER_DESC) -> Key {
    let b = d.BorderColor.map(f32::to_bits);
    [
        d.Filter.0 as u32,
        d.AddressU.0 as u32,
        d.AddressV.0 as u32,
        d.AddressW.0 as u32,
        d.MipLODBias.to_bits(),
        d.MaxAnisotropy,
        d.ComparisonFunc.0 as u32,
        b[0],
        b[1],
        b[2],
        b[3],
        d.MinLOD.to_bits(),
        d.MaxLOD.to_bits(),
    ]
}

/// The preferred slot of `key` in the reserved part: a hash that is the
/// same in every process (FNV-1a).
fn home(key: &Key) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in key.iter().flat_map(|w| w.to_le_bytes()) {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    h % RESERVED
}

struct Registry {
    /// Description → reserved slot (0-based within the part).
    slots: HashMap<Key, u32>,
    /// Per reserved slot, the description written there.
    taken: Vec<Option<D3D12_SAMPLER_DESC>>,
    /// Every sampler heap the reserved part is written into: the heap
    /// (held, so its slots stay valid) and its first CPU handle.
    heaps: Vec<(ID3D12DescriptorHeap, usize)>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Registry) -> T) -> T {
    let mut r = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    f(r.get_or_insert_with(|| Registry {
        slots: HashMap::new(),
        taken: vec![None; RESERVED as usize],
        heaps: Vec::new(),
    }))
}

/// Bytes per sampler descriptor.
fn step() -> Option<usize> {
    static STEP: OnceLock<Option<usize>> = OnceLock::new();
    *STEP.get_or_init(|| {
        // SAFETY: a plain query.
        host().map(|h| unsafe { h.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) } as usize)
    })
}

/// Writes `desc` at reserved slot `slot` of the heap starting at `cpu`.
fn write(cpu: usize, slot: u32, desc: &D3D12_SAMPLER_DESC) {
    let (Some(host), Some(step)) = (host(), step()) else { return };
    let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + (FIRST + slot) as usize * step };
    // SAFETY: a slot inside a live sampler heap of ours that no GPU work
    // reads yet (a slot is written once, before any pipeline names it).
    unsafe { host.device.CreateSampler(desc, at) };
}

/// The heap index of the reserved slot holding `desc`, given one now (and
/// written into every registered heap) if it has none; `None` when the
/// reserved part is full.
pub(crate) fn slot(desc: &D3D12_SAMPLER_DESC) -> Option<u32> {
    let k = key(desc);
    with(|r| {
        if let Some(&s) = r.slots.get(&k) {
            return Some(FIRST + s);
        }
        let start = home(&k);
        let s = (0..RESERVED).map(|i| (start + i) % RESERVED).find(|&s| r.taken[s as usize].is_none())?;
        for (_, cpu) in &r.heaps {
            write(*cpu, s, desc);
        }
        r.taken[s as usize] = Some(*desc);
        r.slots.insert(k, s);
        Some(FIRST + s)
    })
}

/// Writes every reserved sampler into `heap` (of `total` slots, of which
/// the title's are the first `title`), and every later one as it comes.
/// False (nothing written) where the title's slots reach the reserved
/// part or the heap ends before it.
pub(crate) fn register(heap: &ID3D12DescriptorHeap, title: u32, total: u32) -> bool {
    if title > FIRST || total < HEAP_SAMPLERS {
        tracing::warn!(title, total, first = FIRST, "a sampler heap without the reserved samplers");
        return false;
    }
    // SAFETY: a live heap.
    let cpu = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
    with(|r| {
        for (s, d) in r.taken.iter().enumerate() {
            if let Some(d) = d {
                write(cpu, s as u32, d);
            }
        }
        r.heaps.push((heap.clone(), cpu));
    });
    true
}

/// Where the title binds no sampler heap: one of ours with the reserved
/// part (and null slots else), made on first use.
pub(crate) fn own_heap() -> Option<&'static ID3D12DescriptorHeap> {
    static OWN: OnceLock<Option<ID3D12DescriptorHeap>> = OnceLock::new();
    OWN.get_or_init(|| {
        let host = host()?;
        let step = step()?;
        // SAFETY: plain heap creation; every slot written before it is used.
        let heap: ID3D12DescriptorHeap = unsafe {
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: HEAP_SAMPLERS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .inspect_err(|e| tracing::warn!(error = %e, "no sampler heap of ours"))
        .ok()?;
        crate::host::name(&heap, || "reserved samplers".into());
        let null = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            ..Default::default()
        };
        // SAFETY: a live heap, filled before anything binds it.
        unsafe {
            let cpu = heap.GetCPUDescriptorHandleForHeapStart().ptr;
            for i in 0..HEAP_SAMPLERS as usize {
                host.device.CreateSampler(&null, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu + i * step });
            }
        }
        register(&heap, 0, HEAP_SAMPLERS).then_some(heap)
    })
    .as_ref()
}

/// The GPU handle of `heap`'s reserved part: a stage's sampler table.
pub(crate) fn table(heap: &ID3D12DescriptorHeap) -> Option<D3D12_GPU_DESCRIPTOR_HANDLE> {
    // SAFETY: a live shader-visible heap.
    let start = unsafe { heap.GetGPUDescriptorHandleForHeapStart() }.ptr;
    Some(D3D12_GPU_DESCRIPTOR_HANDLE { ptr: start + (FIRST as usize * step()?) as u64 })
}

/// The descriptor an immediate sampler is; `None` for a border colour a
/// descriptor has no form for (the static ones are three fixed colours).
pub(crate) fn desc(s: &StaticSampler, aniso_point_mip: bool) -> Option<D3D12_SAMPLER_DESC> {
    let border = match s.border {
        0 => [0.0; 4],
        1 => [0.0, 0.0, 0.0, 1.0],
        2 => [1.0; 4],
        _ => return None,
    };
    Some(D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER(s.filter_for_host(aniso_point_mip) as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
        MipLODBias: s.mip_lod_bias,
        MaxAnisotropy: s.max_anisotropy,
        ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
        BorderColor: border,
        MinLOD: s.min_lod,
        MaxLOD: s.max_lod,
    })
}

/// A stage's sampler table: one range per sampler register (`s0..` in
/// [`SAMPLER_SPACE`]) at its slot's offset; `None` if a sampler gets no
/// slot.
pub(crate) fn ranges(samplers: &[StaticSampler], aniso_point_mip: bool) -> Option<Vec<D3D12_DESCRIPTOR_RANGE1>> {
    samplers
        .iter()
        .enumerate()
        .map(|(n, s)| {
            let at = slot(&desc(s, aniso_point_mip)?)?;
            Some(D3D12_DESCRIPTOR_RANGE1 {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
                NumDescriptors: 1,
                BaseShaderRegister: n as u32,
                RegisterSpace: SAMPLER_SPACE,
                Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
                OffsetInDescriptorsFromTableStart: at - FIRST,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
