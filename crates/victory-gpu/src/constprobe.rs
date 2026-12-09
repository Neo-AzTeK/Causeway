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
}
