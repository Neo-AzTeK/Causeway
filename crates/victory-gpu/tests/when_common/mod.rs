//! A made-up scene for `VICTORY_RECORD_WHEN`'s tests: a buffer copy and a
//! cleared picture a frame, recorded when a condition says so. One recorder
//! a process, so each test file runs one [`run`].
#![cfg(all(windows, feature = "diagnostics"))]
#![allow(dead_code)]

use std::mem::ManuallyDrop;
use std::path::PathBuf;

use victory_gpu::replay::record::{self, At, Settings};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

pub struct Scene {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    event: windows::Win32::Foundation::HANDLE,
    value: u64,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    source: ID3D12Resource,
    copied: ID3D12Resource,
    target: ID3D12Resource,
    rtv: ID3D12DescriptorHeap,
}

fn committed(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> ID3D12Resource {
    let props = D3D12_HEAP_PROPERTIES {
        Type: heap,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe {
        device
            .CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made)
            .unwrap();
    }
    made.unwrap()
}

fn buffer() -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 256,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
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

const TARGET: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_RENDER_TARGET;
const FROM: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COPY_SOURCE;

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
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            list.Close().unwrap();
            let target = committed(
                device,
                D3D12_HEAP_TYPE_DEFAULT,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 64,
                    Height: 64,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                FROM,
            );
            let rtv: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            device.CreateRenderTargetView(&target, None, rtv.GetCPUDescriptorHandleForHeapStart());
            Scene {
                device: device.clone(),
                queue,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
                event: CreateEventW(None, false, false, None).unwrap(),
                value: 0,
                allocator,
                list,
                source: committed(device, D3D12_HEAP_TYPE_DEFAULT, &buffer(), D3D12_RESOURCE_STATE_COMMON),
                copied: committed(device, D3D12_HEAP_TYPE_DEFAULT, &buffer(), D3D12_RESOURCE_STATE_COMMON),
                target,
                rtv,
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

    /// One frame: a copy, a clear, a present.
    pub fn frame(&mut self, n: u32) {
        // SAFETY: the last run was waited for; live objects.
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
            let l = &self.list;
            l.CopyBufferRegion(&self.copied, 0, &self.source, 0, 256);
            l.ResourceBarrier(&[moved(&self.target, FROM, TARGET)]);
            let shade = (n % 5) as f32 / 5.0;
            l.ClearRenderTargetView(
                self.rtv.GetCPUDescriptorHandleForHeapStart(),
                &[shade, 0.5, 0.25, 1.0],
                None,
            );
            l.ResourceBarrier(&[moved(&self.target, TARGET, FROM)]);
            l.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(l.cast().unwrap())]);
            self.wait();
            record::present(&self.target, FROM);
        }
    }
}

/// Records the scene with `conditions` set (and no frame to start on);
/// `drive` plays its frames and reports what the host would. The capture's
/// folder, or `None` with no adapter.
pub fn run(conditions: &str, drive: impl FnOnce(&mut Scene)) -> Option<PathBuf> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: plain creation.
    unsafe {
        let _ = D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device);
    }
    let Some(device) = device else {
        eprintln!("no adapter: skipped");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings {
        folder: dir.path().to_owned(),
        at: At::Trigger,
        frames: 1,
        always: false,
        when: victory_gpu::replay::when::parse(conditions).unwrap(),
    };
    let folder = record::start(settings, &device).unwrap();
    let mut scene = Scene::new(&device);
    drive(&mut scene);
    drop(scene);
    record::unhook(&device);
    // The folder lives as long as the process: the test reads it after.
    std::mem::forget(dir);
    Some(folder)
}
