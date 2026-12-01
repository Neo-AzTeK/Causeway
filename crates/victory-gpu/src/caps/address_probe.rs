//! Probe on the host GPU for `memory-model-choice` (`docs/TODO/memory-probes.md`):
//! one reserved buffer over every title address below 2^40 is made; what
//! mapping and unmapping its tiles costs, per call and per tile; a tile not
//! mapped, and one unmapped after a write, read zeros. Prints its numbers;
//! asserts only what is a fact of the device, not a speed.

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

const TILE: u64 = D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES as u64;

/// A queue of its own, a list and a fence, waited for after each use.
struct Gpu {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
}

impl Gpu {
    fn new(device: &ID3D12Device) -> windows::core::Result<Gpu> {
        let kind = D3D12_COMMAND_LIST_TYPE_DIRECT;
        // SAFETY: plain object creation.
        unsafe {
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, &allocator, None)?;
            list.Close()?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Gpu { queue, allocator, list, fence, value: 0 })
        }
    }

    /// Waits until everything queued so far ran.
    fn wait(&mut self) {
        self.value += 1;
        // SAFETY: our fence and an event of our own, closed after the wait.
        unsafe {
            self.queue.Signal(&self.fence, self.value).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            self.fence.SetEventOnCompletion(self.value, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let _ = CloseHandle(event);
        }
    }

    /// Records with `f`, runs it and waits.
    fn run(&mut self, f: impl FnOnce(&ID3D12GraphicsCommandList)) {
        // SAFETY: the list's last use was waited for.
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
            f(&self.list);
            self.list.Close().unwrap();
            let list: ID3D12CommandList = windows::core::Interface::cast(&self.list).unwrap();
            self.queue.ExecuteCommandLists(&[Some(list)]);
        }
        self.wait();
    }

    /// Maps (`heap` tiles `first`..) or unmaps (`None`) one tile at each of
    /// `tiles`, one region each, in one call.
    fn map(&self, buffer: &ID3D12Resource, tiles: &[u64], heap: Option<(&ID3D12Heap, u32)>) {
        let coordinates: Vec<_> = tiles
            .iter()
            .map(|&t| D3D12_TILED_RESOURCE_COORDINATE { X: t as u32, Y: 0, Z: 0, Subresource: 0 })
            .collect();
        let sizes = vec![D3D12_TILE_REGION_SIZE { NumTiles: 1, ..Default::default() }; tiles.len()];
        let n = tiles.len() as u32;
        // SAFETY: as many regions as sizes; mapped: one range per region, each
        // a tile of the heap (`first` + i is inside it); unmapped: one range
        // of null for them all.
        unsafe {
            match heap {
                Some((heap, first)) => {
                    let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; tiles.len()];
                    let starts: Vec<u32> = (0..n).map(|i| first + i).collect();
                    let counts = vec![1u32; tiles.len()];
                    self.queue.UpdateTileMappings(
                        buffer,
                        n,
                        Some(coordinates.as_ptr()),
                        Some(sizes.as_ptr()),
                        heap,
                        n,
                        Some(flags.as_ptr()),
                        Some(starts.as_ptr()),
                        Some(counts.as_ptr()),
                        D3D12_TILE_MAPPING_FLAG_NONE,
                    );
                }
                None => {
                    let flags = [D3D12_TILE_RANGE_FLAG_NULL];
                    let counts = [n];
                    self.queue.UpdateTileMappings(
                        buffer,
                        n,
                        Some(coordinates.as_ptr()),
                        Some(sizes.as_ptr()),
                        None,
                        1,
                        Some(flags.as_ptr()),
                        None,
                        Some(counts.as_ptr()),
                        D3D12_TILE_MAPPING_FLAG_NONE,
                    );
                }
            }
        }
    }
}

fn buffer_desc(width: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: width,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        // Buffers, reserved ones too, are row-major.
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..Default::default()
    }
}

/// A committed buffer of `bytes` on a heap of `kind`.
fn committed(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = buffer_desc(bytes);
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: plain descriptions and our out pointer.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                state,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

/// The first `n` bytes of a read-back buffer.
fn read(buffer: &ID3D12Resource, n: usize) -> Vec<u8> {
    let mut at = std::ptr::null_mut();
    // SAFETY: a read-back buffer of at least `n` bytes, mapped for reading
    // the copies already waited for, unmapped after.
    unsafe {
        buffer.Map(0, None, Some(&mut at)).unwrap();
        let bytes = std::slice::from_raw_parts(at as *const u8, n).to_vec();
        buffer.Unmap(0, None);
        bytes
    }
}

/// Run by itself (`--ignored`): a device that says it holds the span may
/// lose it (and every other device of the process with it) when the buffer is
/// made, which would fail the tests that share the host.
#[test]
#[ignore = "a probe: a driver may lose every device of the process when the span is made"]
fn a_reserved_buffer_spans_the_title_addresses_and_unmapped_tiles_read_zeros() {
    let Some(host) = crate::host::host() else {
        println!("skipped: no host GPU");
        return;
    };
    let device = &host.device;
    let caps = &host.caps;
    println!(
        "probe: {}: VA bits per resource {:?}, tiled tier {:?}",
        caps.adapter.name, caps.va_bits_per_resource, caps.tiled_tier
    );
    if let Err(r) = super::reserved_address_space(caps) {
        println!("probe: refused: {r}");
        return;
    }
    let span = 1u64 << super::TITLE_ADDRESS_BITS;
    let started = std::time::Instant::now();
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a plain description and our out pointer.
    let made = unsafe { device.CreateReservedResource(&buffer_desc(span), D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) };
    println!("probe: reserved buffer of 2^{} bytes: {made:?} in {:?}", super::TITLE_ADDRESS_BITS, started.elapsed());
    let buffer = buffer.expect("caps say 40 bits fit one resource: the buffer must be made");

    const TILES: u32 = 256; // 16 MiB of tiles
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: a plain description and our out pointer.
    unsafe {
        device
            .CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: u64::from(TILES) * TILE,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: TILE,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                },
                &mut heap,
            )
            .unwrap();
    }
    let heap = heap.unwrap();
    let mut gpu = Gpu::new(device).unwrap();
    let all = span / TILE;
    // Spread over the whole span, as the title's mappings are.
    let spread: Vec<u64> = (0..u64::from(TILES)).map(|i| i * (all / u64::from(TILES)) + i % 7).collect();

    // One tile per call, then all of them in one call; map and unmap.
    let time = |gpu: &mut Gpu, f: &dyn Fn(&Gpu)| {
        let started = std::time::Instant::now();
        f(gpu);
        let cpu = started.elapsed();
        gpu.wait();
        (cpu, started.elapsed())
    };
    let (cpu, all_done) = time(&mut gpu, &|g| {
        for (i, &t) in spread.iter().enumerate() {
            g.map(&buffer, &[t], Some((&heap, i as u32)));
        }
    });
    println!("probe: map {TILES} tiles one per call: {:?}/call on the CPU, {:?} until done", cpu / TILES, all_done);
    let (cpu, all_done) = time(&mut gpu, &|g| g.map(&buffer, &spread, None));
    println!("probe: unmap {TILES} tiles in one call: {cpu:?} on the CPU, {all_done:?} until done");
    let (cpu, all_done) = time(&mut gpu, &|g| g.map(&buffer, &spread, Some((&heap, 0))));
    println!("probe: map {TILES} tiles in one call: {cpu:?} on the CPU ({:?}/tile), {all_done:?} until done", cpu / TILES);

    // A mapped tile holds what is written; unmapped, it reads zeros, as does
    // a tile never mapped.
    let written = spread[3];
    let never = spread[3] + 1;
    let upload = committed(device, D3D12_HEAP_TYPE_UPLOAD, TILE, D3D12_RESOURCE_STATE_GENERIC_READ);
    let back = committed(device, D3D12_HEAP_TYPE_READBACK, 3 * TILE, D3D12_RESOURCE_STATE_COPY_DEST);
    let mut at = std::ptr::null_mut();
    // SAFETY: an upload buffer of one tile, written whole then unmapped.
    unsafe {
        upload.Map(0, None, Some(&mut at)).unwrap();
        std::ptr::write_bytes(at as *mut u8, 0xab, TILE as usize);
        upload.Unmap(0, None);
    }
    // SAFETY: buffers in the common or their heap's state, copies inside them.
    gpu.run(|l| unsafe {
        l.CopyBufferRegion(&buffer, written * TILE, &upload, 0, TILE);
        l.CopyBufferRegion(&back, 0, &buffer, written * TILE, TILE);
    });
    assert!(read(&back, TILE as usize).iter().all(|&b| b == 0xab), "a mapped tile keeps what was written");
    gpu.map(&buffer, &[written], None);
    // SAFETY: as above.
    gpu.run(|l| unsafe {
        l.CopyBufferRegion(&back, TILE, &buffer, written * TILE, TILE);
        l.CopyBufferRegion(&back, 2 * TILE, &buffer, never * TILE, TILE);
    });
    let bytes = read(&back, 3 * TILE as usize);
    let zeros = |r: std::ops::Range<u64>| bytes[(r.start * TILE) as usize..(r.end * TILE) as usize].iter().all(|&b| b == 0);
    println!("probe: unmapped after a write reads zeros: {}; never mapped reads zeros: {}", zeros(1..2), zeros(2..3));
    assert!(zeros(1..2), "a tile unmapped after a write reads zeros");
    assert!(zeros(2..3), "a tile never mapped reads zeros");
}
