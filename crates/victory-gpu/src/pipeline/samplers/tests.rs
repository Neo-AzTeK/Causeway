//! Immediate samplers in reserved heap slots against the driver fault they
//! avoid, with no title involved (the probe of `docs/TODO/scene-blocker.md`,
//! cut down to the case that broke).
//!
//! A trial is two child processes of this test binary, because what the
//! device has seen is per process. Both first make root signatures with 21
//! distinct static samplers (and a pipeline on each), `A` in one order, `B`
//! in another. `A` then makes the probe pipeline (DXIL from the Windows
//! SDK's `dxc`, seven samplers of known kinds), runs it and stores it in a
//! library file. `B` loads it from that file, keeps the library and what it
//! loaded alive (as a run keeps its library), runs it, then makes the same
//! pipeline on the device and runs that. Each run's results are checked
//! against a CPU model of the declared samplers. The shader holds a nonce
//! that changes its code and no result, new for every trial, so the
//! driver's own disk cache cannot answer for an earlier trial.
//!
//! With the samplers as static samplers (the control, ignored: it fails
//! where the driver has the fault), `B`'s loaded pipeline and the one made
//! after it read other samplers than declared. With the reserved slots of
//! `super` they read the declared ones; and where `B` gives a sampler
//! another slot than `A` did, the load misses instead of loading.

use super::*;
use std::mem::ManuallyDrop;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{HSTRING, Interface};

/// The probe texture: four texels in a row.
const TEXELS: [f32; 4] = [0.25, 0.5, 0.75, 1.0];
/// Results the shader writes (one `f32` each), then the nonce.
const OUTPUTS: usize = 9;
/// Distinct samplers in play; the first `PROBE` are the probe's own.
const UNIVERSE: usize = 21;
const PROBE: usize = 7;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Address {
    Clamp,
    Wrap,
    Border,
}

#[derive(Clone, Copy)]
struct Kind {
    linear: bool,
    address: Address,
    compare: bool,
}

impl Kind {
    /// The value this sampler returns at `u` (comparing against `reference`).
    fn sample(self, u: f32, reference: f32) -> f32 {
        let fetch = |i: i32| -> f32 {
            let n = TEXELS.len() as i32;
            let texel = match self.address {
                Address::Clamp => TEXELS[i.clamp(0, n - 1) as usize],
                Address::Wrap => TEXELS[i.rem_euclid(n) as usize],
                Address::Border if (0..n).contains(&i) => TEXELS[i as usize],
                Address::Border => 0.0,
            };
            if self.compare { f32::from(u8::from(reference <= texel)) } else { texel }
        };
        if self.linear {
            let p = u * TEXELS.len() as f32 - 0.5;
            let i = p.floor();
            let f = p - i;
            fetch(i as i32) * (1.0 - f) + fetch(i as i32 + 1) * f
        } else {
            fetch((u * TEXELS.len() as f32).floor() as i32)
        }
    }
}

/// The probe's declared samplers, by register.
const DECLARED: [Kind; PROBE] = [
    Kind { linear: false, address: Address::Clamp, compare: false },
    Kind { linear: true, address: Address::Clamp, compare: false },
    Kind { linear: true, address: Address::Wrap, compare: false },
    Kind { linear: false, address: Address::Border, compare: false },
    Kind { linear: true, address: Address::Clamp, compare: true },
    Kind { linear: false, address: Address::Clamp, compare: true },
    Kind { linear: false, address: Address::Wrap, compare: false },
];

/// The shader's samples: (declared sampler, coordinate, reference).
const SAMPLES: [(usize, f32, f32); OUTPUTS] = [
    (0, 0.45, 0.0),
    (1, 0.45, 0.0),
    (2, -0.02, 0.0),
    (3, -0.02, 0.0),
    (4, 0.45, 0.4),
    (4, 0.45, 0.9),
    (4, 0.45, 0.6),
    (5, 0.55, 0.6),
    (6, -0.02, 0.0),
];

fn shader(nonce: u32) -> String {
    let mut s = String::from("Texture2D<float> tex : register(t0);\nRWByteAddressBuffer o : register(u0);\n");
    for (i, k) in DECLARED.iter().enumerate() {
        let ty = if k.compare { "SamplerComparisonState" } else { "SamplerState" };
        s += &format!("{ty} s{i} : register(s{i}, space{SAMPLER_SPACE});\n");
    }
    s += "[numthreads(1, 1, 1)] void main() {\n";
    for (n, &(i, u, r)) in SAMPLES.iter().enumerate() {
        let call = if DECLARED[i].compare {
            format!("tex.SampleCmpLevelZero(s{i}, float2({u:?}, 0.5), {r:?})")
        } else {
            format!("tex.SampleLevel(s{i}, float2({u:?}, 0.5), 0)")
        };
        s += &format!("  o.Store({}, asuint({call}));\n", n * 4);
    }
    s += &format!("  o.Store({}, {nonce}u);\n}}\n", OUTPUTS * 4);
    s
}

/// The newest Windows SDK's `dxc.exe` (or `VICTORY_PC_DXC`), if any.
fn dxc() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("VICTORY_PC_DXC") {
        return Some(p.into());
    }
    let kits = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut found: Vec<_> = std::fs::read_dir(kits)
        .ok()?
        .filter_map(|e| Some(e.ok()?.path().join(r"x64\dxc.exe")))
        .filter(|p| p.exists())
        .collect();
    found.sort();
    found.pop()
}

/// Shader model 6.6 DXIL (DXBC was never wrong in the probe).
fn compile(source: &str) -> Vec<u8> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dxc = env("SS_DXC");
    let stem = std::env::temp_dir().join(format!("sampler-slots-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let (input, output) = (stem.with_extension("hlsl"), stem.with_extension("bin"));
    std::fs::write(&input, source).unwrap();
    let result = Command::new(dxc).args(["-T", "cs_6_6", "-E", "main", "-Fo"]).arg(&output).arg(&input).output().unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let bytes = std::fs::read(&output).unwrap();
    let _ = std::fs::remove_file(input);
    let _ = std::fs::remove_file(output);
    bytes
}

/// The `i`th of the universe's distinct samplers, as a translation holds
/// its immediate samplers (D3D12 values).
fn universe(i: usize) -> StaticSampler {
    let (filter, address, comparison) = if i < PROBE {
        let k = DECLARED[i];
        let filter = (u32::from(k.linear) * 0x15) | (u32::from(k.compare) << 7);
        let address = match k.address {
            Address::Clamp => 3,
            Address::Wrap => 1,
            Address::Border => 4,
        };
        (filter, address, if k.compare { 4 } else { 1 })
    } else {
        let k = i - PROBE;
        ([0x00, 0x15, 0x55, 0x95, 0x04][k % 5], [3, 1, 2, 4][k % 4], 5)
    };
    StaticSampler {
        filter,
        address: [address; 3],
        // The others differ by bias, so every one is distinct whatever the
        // driver ignores.
        mip_lod_bias: if i < PROBE { 0.0 } else { 0.125 * (i - PROBE + 1) as f32 },
        max_anisotropy: if i < PROBE { 1 } else { 1 + (i as u32 % 16) },
        comparison,
        border: 0,
        min_lod: 0.0,
        max_lod: f32::MAX,
    }
}

fn static_sampler(s: &StaticSampler, register: u32) -> D3D12_STATIC_SAMPLER_DESC {
    let d = desc(s, true).unwrap();
    D3D12_STATIC_SAMPLER_DESC {
        Filter: d.Filter,
        AddressU: d.AddressU,
        AddressV: d.AddressV,
        AddressW: d.AddressW,
        MipLODBias: d.MipLODBias,
        MaxAnisotropy: d.MaxAnisotropy,
        ComparisonFunc: d.ComparisonFunc,
        BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
        MinLOD: d.MinLOD,
        MaxLOD: d.MaxLOD,
        ShaderRegister: register,
        RegisterSpace: SAMPLER_SPACE,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }
}

fn root_signature(device: &ID3D12Device, params: &[D3D12_ROOT_PARAMETER1], samplers: &[D3D12_STATIC_SAMPLER_DESC]) -> ID3D12RootSignature {
    crate::pipeline::host::root_signature(device, params, samplers, true).expect("a root signature").0
}

/// Root signatures of 1 to 9 static samplers each, and a trivial pipeline
/// on each, taking the universe in the order of `seed` (1: reversed, else
/// shuffled), as the probe did.
fn dummies(device: &ID3D12Device, seed: u64) {
    let code = compile("[numthreads(1, 1, 1)] void main() {}");
    let mut perm: Vec<usize> = (0..UNIVERSE).collect();
    if seed == 1 {
        perm.reverse();
    } else {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for i in (1..UNIVERSE).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            perm.swap(i, (x % (i as u64 + 1)) as usize);
        }
    }
    let constants = D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 1 },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    for k in 0..24 {
        let samplers: Vec<_> = (0..k % 9 + 1).map(|j| static_sampler(&universe(perm[(k * 3 + j) % UNIVERSE]), j as u32)).collect();
        let root = root_signature(device, &[constants], &samplers);
        // SAFETY: the description points at live data.
        let _: ID3D12PipelineState = unsafe { device.CreateComputePipelineState(&pipeline_desc(&root, &code)) }.expect("a dummy pipeline");
    }
}

fn pipeline_desc(root: &ID3D12RootSignature, code: &[u8]) -> D3D12_COMPUTE_PIPELINE_STATE_DESC {
    D3D12_COMPUTE_PIPELINE_STATE_DESC {
        // SAFETY: a borrowed pointer the description never releases.
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
        ..Default::default()
    }
}

/// The probe's root signature: the output as a root UAV, the texture in a
/// table, then its samplers: a table of reserved slots (`tables`, the
/// production `ranges`) or static samplers.
fn probe_root(device: &ID3D12Device, tables: bool) -> ID3D12RootSignature {
    let statics: Vec<StaticSampler> = (0..PROBE).map(universe).collect();
    let texture = D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_NONE,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let table = |ranges: &[D3D12_DESCRIPTOR_RANGE1]| D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 { NumDescriptorRanges: ranges.len() as u32, pDescriptorRanges: ranges.as_ptr() },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let mut params = vec![
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 { ShaderRegister: 0, RegisterSpace: 0, Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        table(std::slice::from_ref(&texture)),
    ];
    if tables {
        let ranges = ranges(&statics, true).expect("reserved slots");
        params.push(table(&ranges));
        root_signature(device, &params, &[])
    } else {
        let samplers: Vec<_> = statics.iter().enumerate().map(|(i, s)| static_sampler(s, i as u32)).collect();
        root_signature(device, &params, &samplers)
    }
}

fn transition(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer the barrier never releases.
                pResource: unsafe { std::mem::transmute_copy(r) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, size: u64, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe {
        device.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
    }
    .expect("a buffer");
    out.unwrap()
}

/// Runs `pso` (on `root`) once, with our sampler heap bound and, for
/// `tables`, its reserved part as the sampler table; reads the results
/// and the nonce.
fn run(device: &ID3D12Device, root: &ID3D12RootSignature, pso: &ID3D12PipelineState, tables: bool) -> ([f32; OUTPUTS], u32) {
    // SAFETY: plain object creation and use, each resource alive until the
    // queue has finished with it (the function waits).
    unsafe {
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let texture_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: TEXELS.len() as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &texture_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut texture,
            )
            .unwrap();
        let texture = texture.unwrap();
        let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut at = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut at)).unwrap();
        std::ptr::copy_nonoverlapping(TEXELS.as_ptr(), at.cast::<f32>(), TEXELS.len());
        upload.Unmap(0, None);
        let out_size = (OUTPUTS as u64 + 1) * 4;
        let output = buffer(device, D3D12_HEAP_TYPE_DEFAULT, out_size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        let readback = buffer(device, D3D12_HEAP_TYPE_READBACK, out_size, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        let view_heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 4,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        device.CreateShaderResourceView(
            &texture,
            Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_FLOAT,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: 0x1688, // the identity mapping
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
            }),
            view_heap.GetCPUDescriptorHandleForHeapStart(),
        );
        let samplers = own_heap().expect("our sampler heap");
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&upload),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R32_FLOAT,
                        Width: TEXELS.len() as u32,
                        Height: 1,
                        Depth: 1,
                        RowPitch: 256,
                    },
                },
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.ResourceBarrier(&[transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
        list.SetDescriptorHeaps(&[Some(view_heap.clone()), Some(samplers.clone())]);
        list.SetPipelineState(pso);
        list.SetComputeRootSignature(root);
        list.SetComputeRootUnorderedAccessView(0, output.GetGPUVirtualAddress());
        list.SetComputeRootDescriptorTable(1, view_heap.GetGPUDescriptorHandleForHeapStart());
        if tables {
            list.SetComputeRootDescriptorTable(2, table(samplers).unwrap());
        }
        list.Dispatch(1, 1, 1);
        list.ResourceBarrier(&[transition(&output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyResource(&readback, &output);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        queue.Signal(&fence, 1).unwrap();
        let begun = Instant::now();
        while fence.GetCompletedValue() < 1 {
            assert!(begun.elapsed().as_secs() < 30, "the probe did not finish");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut at = std::ptr::null_mut();
        readback.Map(0, None, Some(&mut at)).unwrap();
        let mut words = [0u32; OUTPUTS + 1];
        std::ptr::copy_nonoverlapping(at.cast::<u32>(), words.as_mut_ptr(), OUTPUTS + 1);
        readback.Unmap(0, None);
        (std::array::from_fn(|i| f32::from_bits(words[i])), words[OUTPUTS])
    }
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// One line per run: `SS role label` then `missed`, or `right`/`wrong`
/// with the outputs.
fn report(device: &ID3D12Device, label: &str, root: &ID3D12RootSignature, made: windows::core::Result<ID3D12PipelineState>, tables: bool, nonce: u32) {
    let Ok(pso) = made else {
        println!("SS {label} missed");
        return;
    };
    let (out, seen) = run(device, root, &pso, tables);
    let right = seen == nonce && SAMPLES.iter().zip(out).all(|(&(s, u, r), v)| (v - DECLARED[s].sample(u, r)).abs() < 0.01);
    let outs: Vec<String> = out.iter().map(|v| format!("{v:.4}")).collect();
    println!("SS {label} {} out={}", if right { "right" } else { "wrong" }, outs.join(","));
}

/// A sampler description whose preferred slot is that of the probe's
/// first sampler, and which is no probe sampler.
fn collider() -> D3D12_SAMPLER_DESC {
    let first = desc(&universe(0), true).unwrap();
    (1..100_000)
        .map(|k| D3D12_SAMPLER_DESC { MipLODBias: k as f32 / 1024.0, ..first })
        .find(|d| home(&key(d)) == home(&key(&first)))
        .expect("a description with the same preferred slot")
}

/// The child: `SS_ROLE` `A` or `B`, the rest from the environment.
fn child(role: &str) {
    let Some(host) = crate::host::host() else {
        println!("SS skipped");
        return;
    };
    let device = &host.device;
    let tables = env("SS_TABLES") == "1";
    let nonce: u32 = env("SS_NONCE").parse().unwrap();
    let lib = env("SS_LIB");
    let device1: ID3D12Device1 = device.cast().unwrap();
    // In `B` another sampler first takes the probe's first sampler's slot.
    if role == "B" && env("SS_COLLIDE") == "1" {
        slot(&collider()).unwrap();
    }
    dummies(device, if role == "B" { 1 } else { 11 });
    let code = compile(&shader(nonce));
    let root = probe_root(device, tables);
    let desc = pipeline_desc(&root, &code);
    // SAFETY: the description points at live data.
    let make = || unsafe { device.CreateComputePipelineState(&desc) };
    let name = HSTRING::from("probe");
    if role == "A" {
        let made = make();
        let library = super::super::library::empty(&device1).expect("an empty library");
        // SAFETY: a pipeline of this device.
        unsafe { library.StorePipeline(&name, made.as_ref().expect("a pipeline")) }.expect("stored");
        // SAFETY: a buffer of the size asked for.
        let mut bytes = vec![0u8; unsafe { library.GetSerializedSize() }];
        // SAFETY: the buffer is the size the library reported.
        unsafe { library.Serialize(&mut bytes) }.expect("serialized");
        std::fs::write(&lib, bytes).unwrap();
        report(device, "A made", &root, made, tables, nonce);
    } else {
        // The library's bytes outlive it, and it and what it loaded live
        // to the end, as in a run.
        let bytes = std::fs::read(&lib).expect("the library file");
        // SAFETY: a serialized library of an earlier process, its bytes kept.
        let library: ID3D12PipelineLibrary = unsafe { device1.CreatePipelineLibrary(&bytes) }.expect("a library");
        // SAFETY: the description points at live data.
        let loaded = unsafe { library.LoadComputePipeline(&name, &desc) };
        report(device, "B loaded", &root, loaded.clone(), tables, nonce);
        report(device, "B made", &root, make(), tables, nonce);
        drop((loaded, library, bytes));
    }
}

/// Runs a child of this binary and returns its `SS` lines; `None` when it
/// found no host GPU.
fn spawn(role: &str, vars: &[(&str, String)]) -> Option<Vec<String>> {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "pipeline::samplers::tests::child_process", "--ignored", "--nocapture", "--test-threads=1"])
        .env("SS_ROLE", role)
        .envs(vars.iter().map(|(k, v)| (*k, v)))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let tail = |s: &str| s.lines().rev().take(6).collect::<Vec<_>>().join(" | ");
    assert!(out.status.success(), "child {role} failed: {} {}", tail(&text), tail(&String::from_utf8_lossy(&out.stderr)));
    if text.contains("SS skipped") {
        return None;
    }
    Some(text.lines().filter_map(|l| l.find("SS ").map(|at| l[at + 3..].to_owned())).collect())
}

/// One trial: `A` then `B`; their lines, or `None` without a host GPU or
/// `dxc`.
fn trial(tables: bool, collide: bool) -> Option<Vec<String>> {
    let Some(dxc) = dxc() else {
        println!("skipped: no dxc.exe");
        return None;
    };
    let nonce = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u32) | 1;
    let dir = std::env::temp_dir().join(format!("sampler-slots-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let vars = vec![
        ("SS_DXC", dxc.display().to_string()),
        ("SS_TABLES", u8::from(tables).to_string()),
        ("SS_COLLIDE", u8::from(collide).to_string()),
        ("SS_NONCE", nonce.to_string()),
        ("SS_LIB", dir.join("probe.lib").display().to_string()),
    ];
    let lines = spawn("A", &vars).and_then(|mut a| {
        a.extend(spawn("B", &vars)?);
        Some(a)
    });
    let _ = std::fs::remove_dir_all(&dir);
    if lines.is_none() {
        println!("skipped: no host GPU");
    }
    lines
}

fn verdict(lines: &[String], label: &str) -> String {
    lines.iter().find(|l| l.starts_with(label)).map(|l| l[label.len()..].trim().to_owned()).unwrap_or_default()
}

#[test]
fn model_gives_the_hand_computed_values() {
    let want = [0.5, 0.575, 0.685, 0.0, 1.0, 0.0, 0.3, 1.0, 1.0];
    for (i, &(s, u, r)) in SAMPLES.iter().enumerate() {
        let got = DECLARED[s].sample(u, r);
        assert!((got - want[i]).abs() < 1e-4, "output {i}: {got} != {}", want[i]);
    }
}

#[test]
fn slots_are_stable_and_distinct() {
    let a = desc(&universe(3), true).unwrap();
    let b = desc(&universe(9), true).unwrap();
    let (sa, sb) = (slot(&a).unwrap(), slot(&b).unwrap());
    assert_eq!(slot(&a), Some(sa), "the same description, the same slot");
    assert_ne!(sa, sb);
    for s in [sa, sb] {
        assert!((FIRST..FIRST + RESERVED).contains(&s));
    }
    // The preferred slot is the same in every process.
    assert_eq!(home(&key(&a)), home(&key(&a)));
}

/// With the samplers in reserved slots, a pipeline loaded from a library
/// stored by a process that saw static samplers in another order, and one
/// made while it is alive, read the declared samplers.
#[test]
fn reserved_slots_load_right_after_another_sampler_order() {
    let Some(lines) = trial(true, false) else { return };
    assert_eq!(verdict(&lines, "A made").split(' ').next(), Some("right"), "{lines:?}");
    assert_eq!(verdict(&lines, "B loaded").split(' ').next(), Some("right"), "loaded: {lines:?}");
    assert_eq!(verdict(&lines, "B made").split(' ').next(), Some("right"), "made: {lines:?}");
}

/// A sampler that gets another slot than when the pipeline was stored
/// makes the load miss; nothing reads the wrong sampler.
#[test]
fn another_slot_misses_the_library() {
    let Some(lines) = trial(true, true) else { return };
    assert_eq!(verdict(&lines, "A made").split(' ').next(), Some("right"), "{lines:?}");
    assert_eq!(verdict(&lines, "B loaded"), "missed", "{lines:?}");
    assert_eq!(verdict(&lines, "B made").split(' ').next(), Some("right"), "{lines:?}");
}

/// The control: the same with static samplers. Fails where the driver has
/// the fault the reserved slots avoid (seen on NVIDIA, `docs/TODO/scene-blocker.md`).
#[test]
#[ignore = "the driver fault itself: fails where the driver has it"]
fn static_samplers_load_right_after_another_sampler_order() {
    let Some(lines) = trial(false, false) else { return };
    println!("{lines:#?}");
    assert_eq!(verdict(&lines, "B loaded").split(' ').next(), Some("right"), "loaded: {lines:?}");
    assert_eq!(verdict(&lines, "B made").split(' ').next(), Some("right"), "made: {lines:?}");
}

/// The child process of the trials: does nothing unless one started it.
#[test]
#[ignore = "a child of the trials"]
fn child_process() {
    let role = env("SS_ROLE");
    if !role.is_empty() {
        child(&role);
    }
}
