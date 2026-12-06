//! `--writers`, `--readers` (static and measured), the state experiments
//! (`--pso`, `--root`, `--sampler`, `--compare --diff-targets`) and one command alone (`--extract`, `sim`) on a small
//! program recorded once: a dispatch that writes a buffer that draws read, a
//! copy into another, a buffer nothing writes, overlapping quads under a depth
//! test, and textured quads sampled through a heap sampler and a static one.
//! One recorder a process, so this is one test.
#![cfg(all(windows, feature = "diagnostics"))]

use std::mem::ManuallyDrop;

use victory_gpu::replay::play::query::{self, Query, Target};
use victory_gpu::replay::play::sim::{self, Check, Extract};
use victory_gpu::replay::play::{self, Options, Player};
use victory_gpu::replay::record::{self, At, Settings};
use victory_gpu::replay::tweak::Tweaks;
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILER_STRIP_ROOT_SIGNATURE, D3DCompile, D3DGetBlobPart, D3DStripShader,
    D3D_BLOB_ROOT_SIGNATURE,
};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCSTR, s, w};

const SIZE: u32 = 64;

const COMMON: &str = r#"
cbuffer Quad : register(b0) { float4 rect; float4 color; };
struct V { float4 at : SV_Position; float2 uv : UV; };
V vertex(uint i) {
    float2 c = float2(i & 1, (i >> 1) & 1);
    if (i == 3) c = float2(1, 0);
    if (i == 4) c = float2(0, 1);
    if (i == 5) c = float2(1, 1);
    V v;
    v.uv = c;
    v.at = float4(rect.xy + c * rect.zw, color.w, 1);
    return v;
}
"#;

/// Quads of a colour that a buffer scales, and of a texture through the heap's
/// sampler.
const HEAP: &str = r#"
#define RS "RootConstants(num32BitConstants=8, b0), DescriptorTable(SRV(t0, numDescriptors=2)), DescriptorTable(Sampler(s0))"
ByteAddressBuffer masks : register(t0);
Texture2D tex : register(t1);
SamplerState samp : register(s0);
[RootSignature(RS)]
V vs(uint i : SV_VertexID) { return vertex(i); }
[RootSignature(RS)]
float4 ps_color(V v) : SV_Target { return float4(color.rgb * (float)min(masks.Load(0), 1u), 1); }
[RootSignature(RS)]
float4 ps_tex(V v) : SV_Target { return tex.Sample(samp, v.uv); }
"#;

/// Quads of a texture through a static sampler.
const STATIC: &str = r#"
#define RS "RootConstants(num32BitConstants=8, b0), DescriptorTable(SRV(t1)), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2D tex : register(t1);
SamplerState samp : register(s0);
[RootSignature(RS)]
V vs(uint i : SV_VertexID) { return vertex(i); }
[RootSignature(RS)]
float4 ps_tex(V v) : SV_Target { return tex.Sample(samp, v.uv); }
"#;

const WRITER: &str = r#"
#define RS "DescriptorTable(UAV(u0, numDescriptors=1)), RootConstants(num32BitConstants=1, b0)"
RWByteAddressBuffer m : register(u0);
cbuffer C : register(b0) { uint seed; };
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) { m.Store(id.x * 4, id.x + 1 + seed); }
"#;

fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Vec<u8> {
    let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
    // SAFETY: the source and names live through the call; the blobs' own bytes.
    unsafe {
        let r = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            entry,
            target,
            1 << 20,
            0,
            &mut code,
            Some(&mut errors),
        );
        if r.is_err() {
            panic!("{}", text(&errors.unwrap()));
        }
        bytes(&code.unwrap())
    }
}

fn bytes(b: &ID3DBlob) -> Vec<u8> {
    // SAFETY: a blob's own bytes.
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec() }
}

fn text(b: &ID3DBlob) -> String {
    String::from_utf8_lossy(&bytes(b)).into_owned()
}

/// The root signature a shader has embedded, alone; and the shader without it
/// (a pipeline with a root signature of its own cannot be made from code that
/// carries another).
fn split(shader: &[u8]) -> (Vec<u8>, Vec<u8>) {
    // SAFETY: the shader's bytes live through the calls.
    unsafe {
        let root = D3DGetBlobPart(shader.as_ptr().cast(), shader.len(), D3D_BLOB_ROOT_SIGNATURE, 0).unwrap();
        let stripped = D3DStripShader(shader.as_ptr().cast(), shader.len(), D3DCOMPILER_STRIP_ROOT_SIGNATURE.0 as u32).unwrap();
        (bytes(&root), bytes(&stripped))
    }
}

fn code(bytes: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE {
        pShaderBytecode: bytes.as_ptr().cast(),
        BytecodeLength: bytes.len(),
    }
}

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

fn texture_desc(size: u32, format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size),
        Height: size,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

fn committed(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    name: &str,
) -> (ID3D12Resource, *mut u8) {
    let props = D3D12_HEAP_PROPERTIES {
        Type: heap,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: plain creation and mapping.
    unsafe {
        device
            .CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made)
            .unwrap();
        let made = made.unwrap();
        if heap == D3D12_HEAP_TYPE_UPLOAD {
            made.Map(0, None, Some(&mut data)).unwrap();
        }
        record::name(&made, name);
        (made, data.cast())
    }
}

fn moved(
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer never released.
                pResource: unsafe { std::mem::transmute_copy(res) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
        ..Default::default()
    }
}

const UAV: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
const READ: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
const TO: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COPY_DEST;
const FROM: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COPY_SOURCE;
const TARGET: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_RENDER_TARGET;

/// A swap chain of a window that is never shown.
fn swap_chain(queue: &ID3D12CommandQueue) -> (IDXGISwapChain3, HWND) {
    // SAFETY: plain creation.
    unsafe {
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            w!("replay state test"),
            WS_POPUP,
            0,
            0,
            64,
            64,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 64,
            Height: 64,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let chain = factory
            .CreateSwapChainForHwnd(queue, hwnd, &desc, None, None)
            .unwrap()
            .cast()
            .unwrap();
        (chain, hwnd)
    }
}

struct Pipe {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

struct Scene {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    event: HANDLE,
    value: u64,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    writer: Pipe,
    color: Pipe,
    heap_tex: Pipe,
    static_tex: Pipe,
    views: ID3D12DescriptorHeap,
    samplers: ID3D12DescriptorHeap,
    rtv: ID3D12DescriptorHeap,
    dsv: ID3D12DescriptorHeap,
    masks: ID3D12Resource,
    _never: ID3D12Resource,
    copied: ID3D12Resource,
    source: (ID3D12Resource, *mut u8),
    texels: (ID3D12Resource, *mut u8),
    tex: ID3D12Resource,
    target: ID3D12Resource,
    _depth: ID3D12Resource,
    swap: (IDXGISwapChain3, HWND),
}

fn pipe_of(device: &ID3D12Device, source: &str, pixel: PCSTR, name: &str) -> Pipe {
    let full = format!("{COMMON}{source}");
    let (vs, ps) = (compile(&full, s!("vs"), s!("vs_5_1")), compile(&full, pixel, s!("ps_5_1")));
    let (rs, vs) = split(&vs);
    let (_, ps) = split(&ps);
    // SAFETY: plain creation; the descriptions live through the calls.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &rs).unwrap();
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 15;
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            VS: code(&vs),
            PS: code(&ps),
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            DSVFormat: DXGI_FORMAT_D32_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        let pso: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc).unwrap();
        record::name(&pso, name);
        Pipe { root, pso }
    }
}

impl Scene {
    fn new(device: &ID3D12Device) -> Scene {
        // SAFETY: plain creation throughout.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            list.Close().unwrap();
            // The dispatch's pipeline.
            let cs = compile(WRITER, s!("main"), s!("cs_5_1"));
            let (rs, cs) = split(&cs);
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &rs).unwrap();
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: code(&cs),
                    ..Default::default()
                })
                .unwrap();
            record::name(&pso, "mask writer");
            let writer = Pipe { root, pso };
            let color = pipe_of(device, HEAP, s!("ps_color"), "color quads");
            let heap_tex = pipe_of(device, HEAP, s!("ps_tex"), "texture quads (heap sampler)");
            let static_tex = pipe_of(device, STATIC, s!("ps_tex"), "texture quads (static sampler)");
            let card = D3D12_HEAP_TYPE_DEFAULT;
            let upload = D3D12_HEAP_TYPE_UPLOAD;
            let unordered = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
            let masks = committed(device, card, &buffer_desc(256, unordered), UAV, "masks").0;
            let never = committed(device, card, &buffer_desc(256, unordered), UAV, "never").0;
            let copied = committed(device, card, &buffer_desc(256, D3D12_RESOURCE_FLAG_NONE), TO, "copied").0;
            let source = committed(device, upload, &buffer_desc(256, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_GENERIC_READ, "source");
            let texels = committed(device, upload, &buffer_desc(512, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_GENERIC_READ, "texels");
            let tex = committed(device, card, &texture_desc(2, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE), TO, "tex").0;
            let target = committed(
                device,
                card,
                &texture_desc(SIZE, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
                FROM,
                "target",
            )
            .0;
            let depth = committed(
                device,
                card,
                &texture_desc(SIZE, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL),
                D3D12_RESOURCE_STATE_DEPTH_WRITE,
                "depth",
            )
            .0;
            let heap = |kind, n, flags| -> ID3D12DescriptorHeap {
                device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: n,
                        Flags: flags,
                        NodeMask: 0,
                    })
                    .unwrap()
            };
            let visible = D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE;
            let views = heap(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 8, visible);
            let samplers = heap(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 2, visible);
            let rtv = heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE);
            let dsv = heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1, D3D12_DESCRIPTOR_HEAP_FLAG_NONE);
            let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: views.GetCPUDescriptorHandleForHeapStart().ptr + i * step,
            };
            let uav = |r: &ID3D12Resource, i: usize| {
                let d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: 64,
                            StructureByteStride: 0,
                            CounterOffsetInBytes: 0,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        },
                    },
                };
                device.CreateUnorderedAccessView(r, None::<&ID3D12Resource>, Some(&d), at(i));
            };
            uav(&masks, 0);
            uav(&never, 1);
            let d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: 0,
                        NumElements: 64,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            device.CreateShaderResourceView(&masks, Some(&d), at(2));
            device.CreateShaderResourceView(&tex, None, at(3));
            device.CreateSampler(
                &D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                    MaxAnisotropy: 1,
                    ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
                    MaxLOD: 1000.0,
                    ..Default::default()
                },
                samplers.GetCPUDescriptorHandleForHeapStart(),
            );
            device.CreateRenderTargetView(&target, None, rtv.GetCPUDescriptorHandleForHeapStart());
            device.CreateDepthStencilView(&depth, None, dsv.GetCPUDescriptorHandleForHeapStart());
            let swap = swap_chain(&queue);
            Scene {
                device: device.clone(),
                queue,
                fence,
                event: CreateEventW(None, false, false, None).unwrap(),
                value: 0,
                allocator,
                list,
                writer,
                color,
                heap_tex,
                static_tex,
                views,
                samplers,
                rtv,
                dsv,
                masks,
                _never: never,
                copied,
                source,
                texels,
                tex,
                target,
                _depth: depth,
                swap,
            }
        }
    }

    fn wait(&mut self) {
        self.value += 1;
        // SAFETY: our queue, fence and event.
        unsafe {
            self.queue.Signal(&self.fence, self.value).unwrap();
            self.fence.SetEventOnCompletion(self.value, self.event).unwrap();
            WaitForSingleObject(self.event, INFINITE);
            self.device.GetDeviceRemovedReason().unwrap();
        }
    }

    fn open(&self) -> ID3D12GraphicsCommandList {
        // SAFETY: the last run was waited for.
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
        }
        self.list.clone()
    }

    fn send(&self, l: &ID3D12GraphicsCommandList) {
        // SAFETY: a closed list.
        unsafe { self.queue.ExecuteCommandLists(&[Some(l.cast().unwrap())]) };
    }

    /// A quad: where, its depth and colour.
    fn quad(&self, l: &ID3D12GraphicsCommandList, rect: [f32; 4], color: [f32; 3], z: f32) {
        let words = [rect[0], rect[1], rect[2], rect[3], color[0], color[1], color[2], z];
        // SAFETY: an open list; eight words.
        unsafe {
            l.SetGraphicsRoot32BitConstants(0, 8, words.as_ptr().cast(), 0);
            l.DrawInstanced(6, 1, 0, 0);
        }
    }

    fn frame(&mut self, n: u32) {
        // SAFETY: an open list of ours, live objects; memory is written while
        // the card does not use it.
        unsafe {
            self.wait();
            let step = self
                .device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as u64;
            let base = self.views.GetGPUDescriptorHandleForHeapStart().ptr;
            let slot = |i: u64| D3D12_GPU_DESCRIPTOR_HANDLE { ptr: base + i * step };
            if n == 0 {
                // The texture: red, green / blue, white.
                let rows = [[[255u8, 0, 0, 255], [0, 255, 0, 255]], [[0, 0, 255, 255], [255, 255, 255, 255]]];
                for (y, row) in rows.iter().enumerate() {
                    for (x, t) in row.iter().enumerate() {
                        self.texels.1.add(y * 256 + x * 4).cast::<[u8; 4]>().write(*t);
                    }
                }
                let l = self.open();
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&self.tex),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&self.texels.0),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                Width: 2,
                                Height: 2,
                                Depth: 1,
                                RowPitch: 256,
                            },
                        },
                    },
                };
                l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                l.ResourceBarrier(&[moved(&self.tex, TO, READ)]);
                l.Close().unwrap();
                self.send(&l);
                self.wait();
            }
            // What the copy brings changes each frame.
            for i in 0..256 {
                self.source.1.add(i).write(n as u8 + 1);
            }
            let l = self.open();
            l.SetDescriptorHeaps(&[Some(self.views.clone()), Some(self.samplers.clone())]);
            // The dispatch.
            l.SetComputeRootSignature(&self.writer.root);
            l.SetPipelineState(&self.writer.pso);
            l.SetComputeRootDescriptorTable(0, slot(0));
            l.SetComputeRoot32BitConstant(1, n + 1, 0);
            l.Dispatch(1, 1, 1);
            l.ResourceBarrier(&[moved(&self.masks, UAV, READ)]);
            // The copy.
            l.CopyBufferRegion(&self.copied, 0, &self.source.0, 0, 256);
            // The picture.
            l.ResourceBarrier(&[moved(&self.target, FROM, TARGET)]);
            let (rtv, dsv) = (
                self.rtv.GetCPUDescriptorHandleForHeapStart(),
                self.dsv.GetCPUDescriptorHandleForHeapStart(),
            );
            l.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], None);
            l.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
            l.OMSetRenderTargets(1, Some(&rtv), false, Some(&dsv));
            let size = SIZE as f32;
            l.RSSetViewports(&[D3D12_VIEWPORT { Width: size, Height: size, MaxDepth: 1.0, ..Default::default() }]);
            l.RSSetScissorRects(&[windows::Win32::Foundation::RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
            l.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            l.SetGraphicsRootSignature(&self.color.root);
            l.SetGraphicsRootDescriptorTable(1, slot(2));
            l.SetGraphicsRootDescriptorTable(2, self.samplers.GetGPUDescriptorHandleForHeapStart());
            // A red quad in front of a blue one that the depth test hides.
            l.SetPipelineState(&self.color.pso);
            self.quad(&l, [-0.9, -0.9, 1.2, 1.2], [1.0, 0.0, 0.0], 0.3);
            self.quad(&l, [-0.6, -0.6, 0.9, 0.9], [0.0, 0.0, 1.0], 0.7);
            l.SetPipelineState(&self.heap_tex.pso);
            self.quad(&l, [0.4, -0.9, 0.5, 0.5], [0.0; 3], 0.5);
            l.SetGraphicsRootSignature(&self.static_tex.root);
            l.SetGraphicsRootDescriptorTable(1, slot(3));
            l.SetPipelineState(&self.static_tex.pso);
            self.quad(&l, [0.4, 0.3, 0.5, 0.5], [0.0; 3], 0.5);
            l.ResourceBarrier(&[moved(&self.masks, READ, UAV), moved(&self.target, TARGET, FROM)]);
            l.Close().unwrap();
            self.send(&l);
            self.wait();
            self.swap.0.Present(0, DXGI_PRESENT(0)).unwrap();
            record::present(&self.target, FROM);
        }
    }
}

/// Lines a query says.
fn lines_of(folder: &std::path::Path, q: &Query) -> Vec<String> {
    let mut out = Vec::new();
    query::ask(folder, q, &mut |l| out.push(l.to_owned())).unwrap();
    for l in &out {
        println!("{l}");
    }
    out
}

fn ask(folder: &std::path::Path, writes: bool, what: &str) -> Vec<String> {
    let q = Query {
        targets: vec![Target::parse(what).unwrap()],
        writes,
        ..Default::default()
    };
    lines_of(folder, &q)
}

fn count(lines: &[String], text: &str) -> usize {
    lines.iter().filter(|l| l.contains(text)).count()
}

fn experiment(pso: &[&str], root: &[&str], sampler: &[&str]) -> Tweaks {
    let own = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    Tweaks::parse(&own(pso), &own(root), &own(sampler)).unwrap()
}

#[test]
fn queries_and_state_experiments() {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: plain creation.
    unsafe {
        let _ = D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device);
    }
    let Some(device) = device else {
        eprintln!("no adapter: skipped");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings {
        folder: dir.path().to_owned(),
        at: At::Frame(1),
        frames: 1,
        always: false,
        when: Vec::new(),
    };
    let folder = record::start(settings, &device).unwrap();
    let mut scene = Scene::new(&device);
    (0..4).for_each(|n| scene.frame(n));
    assert_eq!(record::finished(), Some(folder.clone()), "see {}", folder.display());
    drop(scene);
    record::unhook(&device);

    // --- Queries, from the capture alone.
    let masks = ask(&folder, true, "masks");
    assert_eq!(count(&masks, "Dispatch 1x1x1"), 1, "{masks:#?}");
    assert!(count(&masks, "1 commands writes it") == 1, "{masks:#?}");
    assert!(masks.iter().any(|l| l.contains("mask writer") && l.contains("table 0 slot 0") && l.contains("bytes 0x0..0x100") && l.contains("[view's range only]")), "{masks:#?}");
    assert_eq!(count(&masks, "Draw"), 0, "no draw writes it");

    let readers = ask(&folder, false, "masks");
    // The two colour quads and the heap-sampler quad have the table that holds
    // its shader resource view; the static-sampler quad's table does not.
    assert_eq!(count(&readers, "table 1 slot 2"), 3, "{readers:#?}");
    assert!(count(&readers, "color quads") >= 2);
    assert!(readers.iter().any(|l| l.contains("Dispatch") && l.contains("may be read as well")), "{readers:#?}");

    let copied = ask(&folder, true, "copied");
    assert!(copied.iter().any(|l| l.contains("CopyBuffer 256 bytes") && l.contains("bytes 0x0..0x100") && !l.contains("view's range")), "{copied:#?}");
    let part = ask(&folder, true, "copied:0x80..0x90");
    assert_eq!(count(&part, "CopyBuffer"), 1, "{part:#?}");
    let outside = ask(&folder, true, "copied:0x100..0x200");
    assert!(outside.iter().any(|l| l.contains("nothing in the frame writes it") && l.contains("overlaps that range")), "{outside:#?}");

    let never = ask(&folder, true, "never");
    assert!(never.iter().any(|l| l.contains("nothing in the frame writes it")), "{never:#?}");
    assert!(never.iter().any(|l| l.contains("1 uav from slot 1")), "{never:#?}");
    assert!(ask(&folder, false, "no such buffer").iter().any(|l| l.contains("no such resource")));

    let target = ask(&folder, true, "target");
    assert_eq!(count(&target, "render target 0"), 4, "{target:#?}");
    assert_eq!(count(&target, "ClearRenderTarget"), 1, "{target:#?}");
    let depth = ask(&folder, true, "depth");
    assert_eq!(count(&depth, "depth target (depth written"), 4, "{depth:#?}");

    // The last writer of the masks before the first quad is the dispatch.
    let first = readers.iter().find(|l| l.contains("Draw 6 vertices")).unwrap();
    let place = first.trim_start().split(' ').next().unwrap();
    let (list, command) = place.split_once(':').unwrap();
    let q = Query {
        targets: vec![Target::parse("masks").unwrap()],
        before: Some((list.parse().unwrap(), command.parse().unwrap())),
        ..Default::default()
    };
    let last = lines_of(&folder, &q);
    assert!(last.iter().any(|l| l.contains("Dispatch 1x1x1")), "{last:#?}");
    let q = Query { before: Some((list.parse().unwrap(), 0)), ..q };
    assert!(lines_of(&folder, &q).iter().any(|l| l.contains("nothing does")));

    // --- Measured: what each command really changed.
    let options = Options::default();
    let mut player = Player::load(&folder, &options).unwrap();
    let mut said = Vec::new();
    let q = Query {
        targets: vec![Target::parse("masks").unwrap()],
        ..Default::default()
    };
    player.measure(&options, &q, &q.targets[0], &mut |l| said.push(l)).unwrap();
    println!("{}", said.join("\n"));
    assert!(said.iter().any(|l| l.contains("Dispatch 1x1x1") && l.contains("changed 64 bytes") && l.contains("0x0..=0xfc")), "{said:#?}");
    assert!(said.iter().any(|l| l.contains("the last command that changed it")));
    let mut said = Vec::new();
    let q = Query {
        targets: vec![Target::parse("copied").unwrap()],
        ..Default::default()
    };
    player.measure(&options, &q, &q.targets[0], &mut |l| said.push(l)).unwrap();
    assert!(said.iter().any(|l| l.contains("CopyBuffer") && l.contains("changed 256 bytes")), "{said:#?}");
    // Nothing writes `never`: nothing to measure.
    let mut said = Vec::new();
    let q = Query {
        targets: vec![Target::parse("never").unwrap()],
        ..Default::default()
    };
    player.measure(&options, &q, &q.targets[0], &mut |l| said.push(l)).unwrap();
    assert!(said.iter().any(|l| l.contains("nothing to measure")), "{said:#?}");
    drop(player);

    // --- State experiments.
    let run = |tweaks: Tweaks| {
        let options = Options {
            loops: 1,
            tweaks,
            ..Default::default()
        };
        let mut reports = play::replay(&folder, &options).unwrap();
        let (_, report) = reports.remove(0);
        println!("{}", report.text("run"));
        report
    };
    let same = |r: &play::Report| r.picture.is_some_and(|(_, same)| same);
    assert!(same(&run(Tweaks::default())), "the unchanged replay is the presented picture");
    // The depth test: the hidden quad shows when everything passes.
    let depth = run(experiment(&["color quads:depth.func=always"], &[], &[]));
    assert!(!same(&depth), "a quad that the depth test hid is drawn");
    assert!(depth.notes.iter().any(|n| n.contains("--pso") && n.contains("1 pipelines edited") && n.contains("depth.func")), "{:?}", depth.notes);
    // Without depth writes the red quad does not hide the blue one behind it.
    assert!(!same(&run(experiment(&["*:depth.write=zero"], &[], &[]))));
    // Colours that are not written.
    assert!(!same(&run(experiment(&["color quads:blend.write_mask=0"], &[], &[]))));
    // Samplers: the heap's, then the root signature's static one.
    let linear = run(experiment(&[], &[], &["*:filter=linear"]));
    assert!(!same(&linear), "the quad of the heap sampler is smoothed");
    let fixed = run(experiment(&[], &["texture quads (static sampler):sampler[0].filter=linear"], &[]));
    assert!(!same(&fixed), "the quad of the static sampler is smoothed");
    assert!(fixed.notes.iter().any(|n| n.contains("--root") && n.contains("1 root signatures changed")), "{:?}", fixed.notes);
    // A flag that changes nothing the shaders need.
    assert!(same(&run(experiment(&[], &["*:flags+=allow_stream_output"], &[]))));
    // What names nothing is said, not run.
    let missing = Options {
        loops: 1,
        tweaks: experiment(&["no such pipeline:depth.func=always"], &[], &[]),
        ..Default::default()
    };
    let e = format!("{:#}", play::replay(&folder, &missing).unwrap_err());
    assert!(e.contains("no pipeline"), "{e}");

    // --- A comparison: the unchanged run and the one with the experiment,
    // as a difference per target.
    let options = Options {
        loops: 1,
        compare: true,
        diff_targets: true,
        tweaks: experiment(&["color quads:depth.func=always"], &[], &["*:filter=linear"]),
        ..Default::default()
    };
    let reports = play::replay(&folder, &options).unwrap();
    assert_eq!(reports.len(), 2);
    assert!(same(&reports[0].1), "the first run is as recorded");
    assert!(!same(&reports[1].1), "the second differs");
    let notes = &reports[1].1.notes;
    println!("{}", reports[1].1.text("with"));
    assert!(notes.iter().any(|n| n.contains("targets compared") && n.contains("differ")), "{notes:?}");
    assert!(notes.iter().any(|n| n.contains("'target'") && n.contains("texels differ")), "{notes:?}");
    // The buffers nothing in the experiment touches are the same.
    assert!(!notes.iter().any(|n| n.contains("'masks'") && n.contains("differ")), "{notes:?}");

    one_command_alone(&folder, dir.path());
}

/// The place (`<list>:<command>`) a listing line starts with.
fn place_of(lines: &[String], text: &str) -> (u32, usize) {
    let line = lines.iter().find(|l| l.contains(text)).unwrap_or_else(|| panic!("no line with {text}: {lines:#?}"));
    let (list, command) = line.trim_start().split(' ').next().unwrap().split_once(':').unwrap();
    (list.parse().unwrap(), command.parse().unwrap())
}

/// The file names of the shaders of the pipelines named, by the number of
/// their stage (1 vertex, 2 pixel, 6 compute).
fn shader_files(folder: &std::path::Path, pipeline: &str) -> std::collections::BTreeMap<u32, String> {
    play::dump(folder, pipeline)
        .unwrap()
        .iter()
        .flat_map(|l| l.split_whitespace().filter(|w| w.ends_with(".dxil")).map(str::to_owned).collect::<Vec<_>>())
        .filter_map(|w| {
            let (kind, name) = w.split_once('=')?;
            Some((kind.parse().ok()?, name.to_owned()))
        })
        .collect()
}

/// One dispatch and one draw taken out of the capture and run alone: the
/// outputs are the recorded ones; another shader gives other ones, and says
/// where.
fn one_command_alone(folder: &std::path::Path, scratch: &std::path::Path) {
    let dispatch = place_of(&ask(folder, true, "masks"), "Dispatch 1x1x1");
    let draw = place_of(&ask(folder, false, "masks"), "Draw 6 vertices");
    let options = Options::default();
    let out = scratch.join("extracts");
    let mut player = Player::load(folder, &options).unwrap();
    let mut said = Vec::new();
    for (name, at) in [("dispatch", dispatch), ("draw", draw)] {
        let x = Extract { at, folder: out.join(name), reach: 16, most: 1 << 30, whole: false, also: Vec::new(), locals: true, picked: None };
        player.extract(&options, &x, &mut |l| said.push(l)).unwrap();
    }
    println!("{}", said.join("\n"));
    assert!(said.iter().any(|l| l.contains("Dispatch") && l.contains("mask writer")), "{said:#?}");
    // A command that is not a draw or dispatch, and a place that is not there.
    let copy = Extract { at: (dispatch.0, 0), folder: out.join("none"), reach: 16, most: 1 << 30, whole: false, also: Vec::new(), locals: true, picked: None };
    assert!(player.extract(&options, &copy, &mut |_| {}).is_err());
    let none = Extract { at: (9999, 0), ..copy };
    assert!(player.extract(&options, &none, &mut |_| {}).unwrap_err().to_string().contains("no list"));
    drop(player);

    let check = Check::default();
    for name in ["dispatch", "draw"] {
        let done = sim::simulate(&out.join(name), &Options::default(), &check).unwrap();
        println!("{}", done.text());
        assert!(!done.outputs.is_empty(), "{name} has outputs");
        assert!(done.same(), "{name}: {}", done.text());
        // On the software adapter too (the same here: whole numbers, one colour a pixel).
        let warp = Options { warp: true, ..Options::default() };
        let done = sim::simulate(&out.join(name), &warp, &Check { tolerance: 1e-3, ..Check::default() }).unwrap();
        assert!(done.same(), "{name} on WARP: {}", done.text());
        let size = std::fs::metadata(out.join(name).join("contents.bin")).unwrap().len();
        assert!(size < 1 << 20, "{name}: contents.bin is small, {size}");
    }
    // The dispatch writes the masks; the draw its target and depth.
    // A baseline made by the recorded program on this machine: the same program matches it, the changed one not.
    let make = Check { make_baseline: true, ..Check::default() };
    let base = Check { baseline: true, ..Check::default() };
    assert!(sim::simulate(&out.join("dispatch"), &Options::default(), &make).unwrap().same());
    assert!(out.join("dispatch").join("baseline.bin").exists());
    assert!(sim::simulate(&out.join("dispatch"), &Options::default(), &base).unwrap().same());
    let done = sim::simulate(&out.join("dispatch"), &Options::default(), &check).unwrap();
    assert!(done.outputs.iter().any(|o| o.what.contains("'masks'") && o.total == 256), "{}", done.text());
    let done = sim::simulate(&out.join("draw"), &Options::default(), &check).unwrap();
    assert!(done.outputs.iter().any(|o| o.what.contains("'target'") && o.unit == "texels"), "{}", done.text());
    assert!(done.outputs.iter().any(|o| o.what.contains("'depth'")), "{}", done.text());

    // Another shader in place of the recorded one: the difference is found and placed.
    let shaders = scratch.join("changed");
    std::fs::create_dir_all(&shaders).unwrap();
    let writer = shader_files(folder, "mask writer");
    let changed = WRITER.replace("id.x + 1 + seed", "id.x + 2 + seed");
    let code = split(&compile(&changed, s!("main"), s!("cs_5_1"))).1;
    std::fs::write(shaders.join(&writer[&6]), code).unwrap();
    let options = Options { shaders: Some(shaders.clone()), ..Options::default() };
    let done = sim::simulate(&out.join("dispatch"), &options, &check).unwrap();
    println!("{}", done.text());
    assert!(!done.same(), "{}", done.text());
    assert!(!sim::simulate(&out.join("dispatch"), &options, &base).unwrap().same(), "against the baseline too");
    let masks = done.outputs.iter().find(|o| o.what.contains("'masks'")).unwrap();
    assert_eq!(masks.differ, 64, "one byte of each of 64 words: {}", done.text());
    assert!(masks.first[0].contains("byte 0x0:"), "{:?}", masks.first);
    // The draw is the same with the compute shader changed, and different with its own.
    let done = sim::simulate(&out.join("draw"), &options, &check).unwrap();
    assert!(done.same(), "{}", done.text());
    let colors = shader_files(folder, "color quads");
    let changed = HEAP.replace("color.rgb * (float)", "color.rgb * 0.5 * (float)");
    let full = format!("{COMMON}{changed}");
    std::fs::write(shaders.join(&colors[&2]), split(&compile(&full, s!("ps_color"), s!("ps_5_1"))).1).unwrap();
    let done = sim::simulate(&out.join("draw"), &options, &check).unwrap();
    println!("{}", done.text());
    let target = done.outputs.iter().find(|o| o.what.contains("'target'")).unwrap();
    assert!(target.differ > 100 && target.psnr.is_some_and(|p| p.is_finite()), "{}", done.text());
    assert!(!target.first.is_empty());
}
