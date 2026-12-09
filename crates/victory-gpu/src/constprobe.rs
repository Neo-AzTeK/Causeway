//! Probe, run by hand: what reading constants costs this host's GPU by
//! the three ways a translated program can (`cargo test -p victory-gpu
//! --lib constprobe -- --ignored --nocapture`). Translated programs read
//! constant buffers the title reaches through its heap as raw views
//! (`victory_shader::emit` module notes, "Constant buffers in the heap"),
//! where the console reads them through its scalar unit once a wave; a GPU
//! without a uniform datapath then loads them per lane. This times one
//! compute pass over a 1280x720 grid reading the same uniform dwords
//! through a root raw view, a raw view in a descriptor table (as
//! translated programs do) and a constant buffer view, each loop starting
//! with a dependent load as a descriptor fetch would.

#[cfg(test)]
mod tests {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{D3D_SHADER_MACRO, ID3DBlob};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::{Interface, PCSTR, s};

    const SOURCE: &str = r#"
#define RS "SRV(t0), CBV(b0), UAV(u0), DescriptorTable(SRV(t1))"
ByteAddressBuffer root_raw : register(t0);
ByteAddressBuffer table_raw : register(t1);
cbuffer Constants : register(b0) { uint4 rows[64]; };
RWByteAddressBuffer result : register(u0);

uint read(uint i) {
#if MODE == 0
    return root_raw.Load(i * 4);
#elif MODE == 1
    return table_raw.Load(i * 4);
#else
    return rows[i >> 2][i & 3];
#endif
}

[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint acc = id.x;
    [loop] for (uint r = 0; r < 8; r++) {
        // A dependent load first (a descriptor's), then the data it names.
        uint base = (read(r) + r * 8) & 127;
        [unroll] for (uint i = 0; i < 32; i++) {
            acc = acc * 1664525u + read(base + i);
        }
    }
    result.Store(id.x * 4, acc);
}
"#;

    /// Threads: one per pixel of a 1280x720 target.
    const THREADS: u32 = 1280 * 720;

    fn compile(mode: &str) -> Vec<u8> {
        let mode = std::ffi::CString::new(mode).unwrap();
        let defines = [
            D3D_SHADER_MACRO { Name: s!("MODE"), Definition: PCSTR(mode.as_ptr().cast()) },
            D3D_SHADER_MACRO::default(),
        ];
        let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
        // SAFETY: the source, names and defines outlive the call.
        let made = unsafe {
            D3DCompile(
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                s!("constprobe"),
                Some(defines.as_ptr()),
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if made.is_err() {
            // SAFETY: the blob's own bytes.
            let text = errors.map(|e| unsafe {
                String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer().cast::<u8>(), e.GetBufferSize())).into_owned()
            });
            panic!("compile: {text:?}");
        }
        let code = code.unwrap();
        // SAFETY: the blob's own bytes.
        unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) }.to_vec()
    }

    fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, size: u64, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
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
        // SAFETY: plain object creation.
        unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out) }.unwrap();
        out.unwrap()
    }

    #[test]
    #[ignore = "probe run by hand: times this host's GPU"]
    fn constants_by_raw_view_and_by_constant_buffer() {
        let Some(host) = crate::host::host() else {
            println!("skipped: no host GPU");
            return;
        };
        let device = &host.device;
        // SAFETY: D3D12 calls on objects made here; every list is waited
        // for before its objects are read or dropped.
        unsafe {
            let constants = buffer(device, D3D12_HEAP_TYPE_UPLOAD, 1024, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
            let mut data = std::ptr::null_mut();
            constants.Map(0, None, Some(&mut data)).unwrap();
            let words = std::slice::from_raw_parts_mut(data.cast::<u32>(), 256);
            for (i, w) in words.iter_mut().enumerate() {
                *w = (i as u32).wrapping_mul(2_654_435_761) >> 7;
            }
            constants.Unmap(0, None);
            let output = buffer(device, D3D12_HEAP_TYPE_DEFAULT, u64::from(THREADS) * 4, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            device.CreateShaderResourceView(
                &constants,
                Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: 256, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
                    },
                }),
                heap.GetCPUDescriptorHandleForHeapStart(),
            );
            let stamps: ID3D12QueryHeap = {
                let mut q: Option<ID3D12QueryHeap> = None;
                device
                    .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut q)
                    .unwrap();
                q.unwrap()
            };
            let back = buffer(device, D3D12_HEAP_TYPE_READBACK, 16, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let frequency = host.queue.GetTimestampFrequency().unwrap();
            let mut signalled = 0;
            let mut results = Vec::new();
            for (mode, name) in [("0", "root raw view"), ("1", "raw view in a table"), ("2", "constant buffer view")] {
                let bytes = compile(mode);
                let root: ID3D12RootSignature = device.CreateRootSignature(0, &bytes).unwrap();
                let pso: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                        ..Default::default()
                    })
                    .unwrap();
                let mut best = f64::MAX;
                for _ in 0..7 {
                    allocator.Reset().unwrap();
                    let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, &pso).unwrap();
                    list.SetDescriptorHeaps(&[Some(heap.clone())]);
                    list.SetComputeRootSignature(&root);
                    list.SetComputeRootShaderResourceView(0, constants.GetGPUVirtualAddress());
                    list.SetComputeRootConstantBufferView(1, constants.GetGPUVirtualAddress());
                    list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
                    list.SetComputeRootDescriptorTable(3, heap.GetGPUDescriptorHandleForHeapStart());
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    list.Dispatch(THREADS / 64, 1, 1);
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                    list.Close().unwrap();
                    host.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    signalled += 1;
                    host.queue.Signal(&fence, signalled).unwrap();
                    while fence.GetCompletedValue() < signalled {
                        std::thread::yield_now();
                    }
                    let mut read = std::ptr::null_mut();
                    back.Map(0, None, Some(&mut read)).unwrap();
                    let t = std::slice::from_raw_parts(read.cast::<u64>(), 2);
                    best = best.min(t[1].saturating_sub(t[0]) as f64 * 1e3 / frequency as f64);
                    back.Unmap(0, None);
                }
                println!("constants by {name}: {best:.3} ms (best of 7)");
                results.push(best);
            }
            println!(
                "raw view in a table / constant buffer view: {:.2}x; root raw view / constant buffer view: {:.2}x",
                results[1] / results[2],
                results[0] / results[2]
            );
        }
    }

    const SMALL: &str = r#"
#define RS "UAV(u0), UAV(u1), SRV(t0), RootConstants(num32BitConstants=3, b0)"
cbuffer Offsets : register(b0) { uint3 offsets; };
RWByteAddressBuffer vertices : register(u0);
RWByteAddressBuffer triangles : register(u1);
ByteAddressBuffer first : register(t0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint base = first.Load(0);
    // A chain of dependent loads, as a mesh program's long latency.
    [loop] for (uint k = 0; k < CHAIN; k++) {
        base = first.Load((base & 63) * 4) + k;
    }
    vertices.Store(offsets.x + (id.x & 4095) * 4, base + id.x * MUL);
    triangles.Store(offsets.y + (id.x & 4095) * 4, id.x + MUL + offsets.z);
}
"#;

    /// Probe, run by hand: what one emulated mesh call's compute pass costs
    /// on this host's GPU by how it is issued. Each case runs `CALLS` passes
    /// of 11 groups of 64 (about one mesh call's threads) alternating two
    /// pipelines, as a batch of different mesh programs does: direct
    /// dispatches with root views set before each, one-record
    /// `ExecuteIndirect` with a signature that sets the three root views and
    /// dispatches (as `mesh::run_batch` does), the same with a signature
    /// that only dispatches, and one `ExecuteIndirect` of `CALLS` records
    /// for one pipeline.
    #[test]
    #[ignore = "probe run by hand: times this host's GPU"]
    fn one_record_indirect_dispatches() {
        const CALLS: u32 = 1000;
        let Some(host) = crate::host::host() else {
            println!("skipped: no host GPU");
            return;
        };
        let device = &host.device;
        // `VICTORY_PROBE_CHAIN`: dependent loads each thread makes (0: none).
        let chain = std::ffi::CString::new(std::env::var("VICTORY_PROBE_CHAIN").unwrap_or_else(|_| "0".into())).unwrap();
        let compile_small = |mul: &str| {
            let mul = std::ffi::CString::new(mul).unwrap();
            let defines = [
                D3D_SHADER_MACRO { Name: s!("MUL"), Definition: PCSTR(mul.as_ptr().cast()) },
                D3D_SHADER_MACRO { Name: s!("CHAIN"), Definition: PCSTR(chain.as_ptr().cast()) },
                D3D_SHADER_MACRO::default(),
            ];
            let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
            // SAFETY: the source, names and defines outlive the call.
            let made = unsafe {
                D3DCompile(SMALL.as_ptr().cast(), SMALL.len(), s!("small"), Some(defines.as_ptr()), None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors))
            };
            assert!(made.is_ok(), "compile");
            let code = code.unwrap();
            // SAFETY: the blob's own bytes.
            unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) }.to_vec()
        };
        // SAFETY: D3D12 calls on objects made here; every list is waited
        // for before its objects are read or dropped.
        unsafe {
            let (a, b) = (compile_small("3"), compile_small("5"));
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &a).unwrap();
            let pso = |bytes: &[u8]| -> ID3D12PipelineState {
                device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                        ..Default::default()
                    })
                    .unwrap()
            };
            let pipelines = [pso(&a), pso(&b)];
            let target = buffer(device, D3D12_HEAP_TYPE_DEFAULT, 1 << 20, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
            let constants = buffer(device, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
            let (va_t, va_c) = (target.GetGPUVirtualAddress(), constants.GetGPUVirtualAddress());
            // Records: three root views then the group counts (36 bytes, as
            // `mesh::DISPATCH_RECORD`), and dispatch-only records (12).
            let full: Vec<u8> = (0..CALLS)
                .flat_map(|_| {
                    let mut r = Vec::with_capacity(36);
                    for va in [va_t, va_t + 65536, va_c] {
                        r.extend_from_slice(&va.to_le_bytes());
                    }
                    for v in [11u32, 1, 1] {
                        r.extend_from_slice(&v.to_le_bytes());
                    }
                    r
                })
                .collect();
            let constant: Vec<u8> = (0..CALLS)
                .flat_map(|i| [(i & 15) * 256, (i & 15) * 256, 0u32, 11, 1, 1].into_iter().flat_map(u32::to_le_bytes))
                .collect();
            let bare: Vec<u8> = (0..CALLS).flat_map(|_| [11u32, 1, 1].into_iter().flat_map(u32::to_le_bytes)).collect();
            let upload = |bytes: &[u8]| {
                let b = buffer(device, D3D12_HEAP_TYPE_UPLOAD, bytes.len() as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
                let mut p = std::ptr::null_mut();
                b.Map(0, None, Some(&mut p)).unwrap();
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len());
                b.Unmap(0, None);
                b
            };
            let (full_args, bare_args, constant_args) = (upload(&full), upload(&bare), upload(&constant));
            let signature = |args: &[D3D12_INDIRECT_ARGUMENT_DESC], stride: u32, with_root: bool| -> ID3D12CommandSignature {
                let mut out: Option<ID3D12CommandSignature> = None;
                device
                    .CreateCommandSignature(
                        &D3D12_COMMAND_SIGNATURE_DESC { ByteStride: stride, NumArgumentDescs: args.len() as u32, pArgumentDescs: args.as_ptr(), NodeMask: 0 },
                        if with_root { Some(&root) } else { None },
                        &mut out,
                    )
                    .unwrap();
                out.unwrap()
            };
            let view = |kind: D3D12_INDIRECT_ARGUMENT_TYPE, index: u32| {
                let mut d = D3D12_INDIRECT_ARGUMENT_DESC { Type: kind, ..Default::default() };
                d.Anonymous.UnorderedAccessView.RootParameterIndex = index;
                d
            };
            let dispatch = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() };
            let full_sig = signature(
                &[
                    view(D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW, 0),
                    view(D3D12_INDIRECT_ARGUMENT_TYPE_UNORDERED_ACCESS_VIEW, 1),
                    view(D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW, 2),
                    dispatch,
                ],
                36,
                true,
            );
            let bare_sig = signature(&[dispatch], 12, false);
            let mut constants3 = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT, ..Default::default() };
            constants3.Anonymous.Constant = D3D12_INDIRECT_ARGUMENT_DESC_0_1 { RootParameterIndex: 3, DestOffsetIn32BitValues: 0, Num32BitValuesToSet: 3 };
            let constant_sig = signature(&[constants3, dispatch], 24, true);
            let stamps: ID3D12QueryHeap = {
                let mut q: Option<ID3D12QueryHeap> = None;
                device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut q).unwrap();
                q.unwrap()
            };
            let back = buffer(device, D3D12_HEAP_TYPE_READBACK, 16, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let frequency = host.queue.GetTimestampFrequency().unwrap();
            let mut signalled = 0;
            let cases: [(&str, u32); 6] = [
                ("one dispatch of all the calls' groups", 5),
                ("one-record ExecuteIndirect setting three root constants", 4),
                ("direct dispatches, root views set before each", 0),
                ("one-record ExecuteIndirect setting root views", 1),
                ("one-record ExecuteIndirect, dispatch only", 2),
                ("one ExecuteIndirect of all records, one pipeline", 3),
            ];
            for (name, case) in cases {
                let mut best = f64::MAX;
                for _ in 0..7 {
                    allocator.Reset().unwrap();
                    let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                    list.SetComputeRootSignature(&root);
                    list.SetComputeRootUnorderedAccessView(0, va_t);
                    list.SetComputeRootUnorderedAccessView(1, va_t + 65536);
                    list.SetComputeRootShaderResourceView(2, va_c);
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    if case == 5 {
                        list.SetPipelineState(&pipelines[0]);
                        list.Dispatch(11 * CALLS, 1, 1);
                    } else if case == 3 {
                        list.SetPipelineState(&pipelines[0]);
                        list.ExecuteIndirect(&full_sig, CALLS, &full_args, 0, None, 0);
                    } else {
                        for i in 0..CALLS {
                            list.SetPipelineState(&pipelines[(i & 1) as usize]);
                            match case {
                                0 => {
                                    list.SetComputeRootUnorderedAccessView(0, va_t);
                                    list.SetComputeRootUnorderedAccessView(1, va_t + 65536);
                                    list.SetComputeRootShaderResourceView(2, va_c);
                                    list.Dispatch(11, 1, 1);
                                }
                                1 => list.ExecuteIndirect(&full_sig, 1, &full_args, u64::from(i) * 36, None, 0),
                                4 => list.ExecuteIndirect(&constant_sig, 1, &constant_args, u64::from(i) * 24, None, 0),
                                _ => list.ExecuteIndirect(&bare_sig, 1, &bare_args, u64::from(i) * 12, None, 0),
                            }
                        }
                    }
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                    list.Close().unwrap();
                    host.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    signalled += 1;
                    host.queue.Signal(&fence, signalled).unwrap();
                    while fence.GetCompletedValue() < signalled {
                        std::thread::yield_now();
                    }
                    let mut read = std::ptr::null_mut();
                    back.Map(0, None, Some(&mut read)).unwrap();
                    let t = std::slice::from_raw_parts(read.cast::<u64>(), 2);
                    best = best.min(t[1].saturating_sub(t[0]) as f64 * 1e3 / frequency as f64);
                    back.Unmap(0, None);
                }
                println!("{name}: {best:.3} ms for {CALLS} ({:.1} us each, best of 7)", best * 1e3 / f64::from(CALLS));
            }
        }
    }
}
