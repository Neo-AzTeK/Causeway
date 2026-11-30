//! Presenting several planes at once. In Series S mode the title presents
//! its scene at 1920x1080 under its interface at 3840x2160, each over the
//! whole screen. A compute pass blends them, bottom first, each scaled over
//! the output by its alpha, into a texture of ours, which is then copied to
//! the back buffer (`Host::present`).
//!
//! shortcut: every plane covers the whole output; a plane's own placement
//! and scaling rectangles are not read.
//! shortcut: an sRGB plane is read decoded, so it shows darker than a copy
//! would show it.

/// Planes blended at most: the bottom one and the top ones above it.
pub(crate) const MOST: usize = 4;

/// Whether the planes above the bottom one hold colour already multiplied
/// by their alpha (`colour + below * (1 - alpha)`), rather than straight
/// (`below + (colour - below) * alpha`). [`Census`] tells them apart.
pub(crate) const PREMULTIPLIED: bool = false;

/// Which of `n` planes (bottom first) are blended: all of them up to
/// [`MOST`], else the bottom one and the topmost others.
pub(crate) fn kept(n: usize) -> Vec<usize> {
    if n <= MOST {
        return (0..n).collect();
    }
    std::iter::once(0).chain(n - (MOST - 1)..n).collect()
}

/// Alpha of an 8-bit RGBA plane, to tell straight from premultiplied
/// colour: in a premultiplied plane no channel exceeds its alpha.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Census {
    /// Fully transparent pixels, and those of them with some colour.
    pub(crate) clear: u64,
    pub(crate) clear_coloured: u64,
    /// Opaque pixels.
    pub(crate) opaque: u64,
    /// Partly transparent pixels, and those of them with a channel above
    /// their alpha (impossible when premultiplied).
    pub(crate) partial: u64,
    pub(crate) partial_brighter: u64,
}

// Read in diagnostics builds alone.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
impl Census {
    /// Counts `rows` of `width` RGBA (or BGRA) pixels, `pitch` bytes apart.
    pub(crate) fn of(rows: &[u8], width: usize, height: usize, pitch: usize) -> Census {
        let mut c = Census::default();
        for y in 0..height {
            let Some(row) = rows.get(y * pitch..y * pitch + width * 4) else {
                break;
            };
            for p in row.as_chunks::<4>().0 {
                let (colour, alpha) = (p[0].max(p[1]).max(p[2]), p[3]);
                match alpha {
                    0 => {
                        c.clear += 1;
                        c.clear_coloured += u64::from(colour > 0);
                    }
                    255 => c.opaque += 1,
                    _ => {
                        c.partial += 1;
                        c.partial_brighter += u64::from(colour > alpha);
                    }
                }
            }
        }
        c
    }
}

#[cfg(windows)]
pub(crate) use gpu::*;

#[cfg(windows)]
mod gpu {
    use super::MOST;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::s;

    /// Blends `count` planes (bottom first) over an output of `width` by
    /// `height`, each sampled over the whole of it.
    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0, numDescriptors=4), UAV(u0)), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP, addressW=TEXTURE_ADDRESS_CLAMP)"
cbuffer C : register(b0) { uint count; uint width; uint height; uint premultiplied; };
Texture2D<float4> planes[4] : register(t0);
RWTexture2D<float4> output : register(u0);
SamplerState smooth : register(s0);
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) return;
    float2 uv = (float2(id.xy) + 0.5) / float2(width, height);
    float3 c = planes[0].SampleLevel(smooth, uv, 0).rgb;
    [unroll] for (uint i = 1; i < 4; i++) {
        if (i < count) {
            float4 p = planes[i].SampleLevel(smooth, uv, 0);
            c = premultiplied != 0 ? p.rgb + c * (1 - p.a) : lerp(c, p.rgb, p.a);
        }
    }
    output[id.xy] = float4(c, 1);
}
"#;

    pub(crate) struct Pass {
        root: ID3D12RootSignature,
        pso: ID3D12PipelineState,
    }

    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Pass {}
    // SAFETY: as above.
    unsafe impl Sync for Pass {}

    /// The blending pass, made once; `None` if the host cannot make it.
    pub(crate) fn pass(device: &ID3D12Device) -> Option<&'static Pass> {
        static MADE: std::sync::OnceLock<Option<Pass>> = std::sync::OnceLock::new();
        MADE.get_or_init(|| match compile(device) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %e, "no plane blending: of several planes, only the top one is shown");
                None
            }
        })
        .as_ref()
    }

    fn compile(device: &ID3D12Device) -> windows::core::Result<Pass> {
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: the source and names live through the call; out pointers ours.
        let compiled = unsafe {
            D3DCompile(
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                s!("planes"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        if let Err(e) = compiled {
            if let Some(errors) = errors {
                // SAFETY: the blob's own bytes.
                let text = unsafe {
                    std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize())
                };
                tracing::warn!("plane blending: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let code = code.ok_or_else(windows::core::Error::empty)?;
        // SAFETY: the blob's own bytes; the root signature is inside the shader.
        unsafe {
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
            let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })?;
            Ok(Pass { root, pso })
        }
    }

    /// Whether planes of these descriptions can be blended into an output
    /// of `format`: single 2D textures shaders may read, and an output
    /// compute may write (typed stores of BGRA are optional, so not it).
    pub(crate) fn blendable(planes: &[D3D12_RESOURCE_DESC], format: DXGI_FORMAT) -> bool {
        format != DXGI_FORMAT_B8G8R8A8_UNORM
            && planes.iter().all(|d| {
                d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                    && d.SampleDesc.Count == 1
                    && d.DepthOrArraySize == 1
                    && d.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
                    && view_format(d.Format).is_some()
            })
    }

    /// The format a plane is read through: its own, or for a typeless one
    /// the format it is shown in.
    pub(crate) fn view_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
        Some(match format {
            DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_R10G10B10A2_TYPELESS => DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
            f if crate::host::swap_format(f).is_some() => f,
            _ => return None,
        })
    }

    /// Logs the [`super::Census`] of a top plane read back by
    /// `crate::capture::read_back` (8-bit colour only).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn log_census(frame: u64, buffer: &ID3D12Resource, footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT) {
        let f = footprint.Footprint;
        if !matches!(
            f.Format,
            DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_R8G8B8A8_TYPELESS
        ) {
            return;
        }
        let mut data = std::ptr::null_mut();
        // SAFETY: the copy finished (the host waits for each present); the
        // mapping spans the footprint's rows.
        unsafe {
            if buffer.Map(0, None, Some(&mut data)).is_err() {
                return;
            }
            let len = f.RowPitch as usize * f.Height as usize;
            let rows = std::slice::from_raw_parts(data.cast::<u8>(), len);
            let c = super::Census::of(rows, f.Width as usize, f.Height as usize, f.RowPitch as usize);
            buffer.Unmap(0, None);
            tracing::info!(
                frame,
                clear = c.clear,
                clear_coloured = c.clear_coloured,
                opaque = c.opaque,
                partial = c.partial,
                partial_brighter = c.partial_brighter,
                premultiplied_blend = super::PREMULTIPLIED,
                "top plane alpha (partly transparent pixels brighter than their alpha: straight colour)"
            );
        }
    }

    /// Our side of a blended present: the texture the planes are blended
    /// into (in the unordered-access state between presents) and its views.
    pub(crate) struct Blend {
        pub(crate) output: ID3D12Resource,
        heap: ID3D12DescriptorHeap,
        step: usize,
        pub(crate) width: u32,
        pub(crate) height: u32,
        pub(crate) format: DXGI_FORMAT,
    }

    impl Blend {
        pub(crate) fn new(
            device: &ID3D12Device,
            width: u32,
            height: u32,
            format: DXGI_FORMAT,
        ) -> windows::core::Result<Blend> {
            let heap_properties = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut output: Option<ID3D12Resource> = None;
            // SAFETY: plain creation; our out pointer.
            unsafe {
                device.CreateCommittedResource(
                    &heap_properties,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    None,
                    &mut output,
                )?;
            }
            let output = output.ok_or_else(windows::core::Error::empty)?;
            // SAFETY: plain creation.
            let heap: ID3D12DescriptorHeap = unsafe {
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: MOST as u32 + 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })?
            };
            // SAFETY: a plain query.
            let step = unsafe { device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
            Ok(Blend { output, heap, step, width, height, format })
        }

        /// Records the blend of `planes` (bottom first, at most [`MOST`],
        /// each readable by compute shaders) into `output`, which it leaves
        /// in the copy-source state.
        ///
        /// # Safety
        ///
        /// `list` is open, and no work reading this blend's views is still
        /// running (the host waits for each present).
        pub(crate) unsafe fn record(
            &self,
            device: &ID3D12Device,
            list: &ID3D12GraphicsCommandList,
            pass: &Pass,
            planes: &[&ID3D12Resource],
            premultiplied: bool,
        ) {
            // SAFETY: our heap, live resources, an open list (the caller's).
            unsafe {
                let start = self.heap.GetCPUDescriptorHandleForHeapStart();
                let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + i * self.step };
                for i in 0..MOST {
                    let plane = planes.get(i).copied();
                    let format = plane
                        .and_then(|p| view_format(p.GetDesc().Format))
                        .unwrap_or(DXGI_FORMAT_R8G8B8A8_UNORM);
                    let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
                        },
                    };
                    device.CreateShaderResourceView(plane, Some(&view), at(i));
                }
                let view = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: self.format,
                    ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                device.CreateUnorderedAccessView(&self.output, None, Some(&view), at(MOST));
                list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                let constants = [planes.len().min(MOST) as u32, self.width, self.height, u32::from(premultiplied)];
                list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                list.SetComputeRootDescriptorTable(1, self.heap.GetGPUDescriptorHandleForHeapStart());
                list.Dispatch(self.width.div_ceil(8), self.height.div_ceil(8), 1);
                list.ResourceBarrier(&[crate::host::transition(
                    &self.output,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bottom_plane_and_the_topmost_are_kept() {
        assert_eq!(kept(0), Vec::<usize>::new());
        assert_eq!(kept(2), vec![0, 1]);
        assert_eq!(kept(MOST), (0..MOST).collect::<Vec<_>>());
        assert_eq!(kept(6), vec![0, 3, 4, 5]);
    }

    #[test]
    fn a_census_tells_straight_from_premultiplied_colour() {
        // Two rows of three pixels, a pitch of 16 bytes: clear, clear with
        // colour, opaque; half-transparent dim (fits premultiplied), half
        // transparent bright (straight), opaque.
        let mut rows = vec![0u8; 32];
        rows[..12].copy_from_slice(&[0, 0, 0, 0, 9, 0, 0, 0, 1, 2, 3, 255]);
        rows[16..28].copy_from_slice(&[60, 60, 60, 128, 200, 10, 10, 128, 0, 0, 0, 255]);
        let c = Census::of(&rows, 3, 2, 16);
        assert_eq!(
            c,
            Census { clear: 2, clear_coloured: 1, opaque: 2, partial: 2, partial_brighter: 1 }
        );
        // A short buffer stops at its last whole row.
        assert_eq!(Census::of(&rows[..20], 3, 2, 16).opaque, 1);
    }
}
