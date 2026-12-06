//! The title address space as one sparse buffer with a device address.

use super::*;

/// Native Vulkan `2^40`-byte sparse buffer implementing [`GpuMemoryBackend`]
/// with a single 64-bit BDA base pointer and batched `vkQueueBindSparse`.
pub struct VkSparseBackend<'a> {
    ctx: &'a VkContext,
    pub buffer: vk::Buffer,
    pub bda_base: u64,
    mem_type: u32,
    host_visible: bool,
    state: Mutex<SparseState>,
}

struct SparseState {
    mapped: HashMap<u32, (usize, u32)>,
    host_imported: std::collections::HashSet<u32>,
    host_heaps: Vec<vk::DeviceMemory>,
    free: Vec<Vec<u32>>,
    heaps: Vec<vk::DeviceMemory>,
    heap_ptrs: Vec<*mut u8>,
    max_heaps: usize,
    pending: Vec<vk::SparseMemoryBind>,
}

// SAFETY: `heap_ptrs` are persistent coherent host-visible mappings guarded by `state`.
unsafe impl Send for SparseState {}
// SAFETY: as for `Send`.
unsafe impl Sync for SparseState {}

impl<'a> VkSparseBackend<'a> {
    pub fn new(ctx: &'a VkContext, caps: &Caps) -> Option<Self> {
        if !ctx.caps.sparse_residency_buffer || !ctx.caps.buffer_device_address {
            return None;
        }
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER
            | vk::BufferUsageFlags::INDEX_BUFFER
            | vk::BufferUsageFlags::VERTEX_BUFFER
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
            | vk::BufferUsageFlags::TRANSFER_SRC
            | vk::BufferUsageFlags::TRANSFER_DST;
        let bci = vk::BufferCreateInfo::default()
            .flags(vk::BufferCreateFlags::SPARSE_BINDING | vk::BufferCreateFlags::SPARSE_RESIDENCY)
            .size(ADDRESS_SPAN)
            .usage(usage);
        let mut ext_buf = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT);
        // SAFETY: valid create infos on a live device. Host-memory import
        // first when the extension is there, then without it.
        let buffer = unsafe {
            let with_ext = if ctx.caps.external_memory_host {
                ctx.device.create_buffer(&bci.push_next(&mut ext_buf), None).ok()
            } else {
                None
            };
            match with_ext {
                Some(b) => b,
                None => ctx.device.create_buffer(&bci, None).ok()?,
            }
        };
        // SAFETY: `buffer` was just made on this device.
        let reqs = unsafe { ctx.device.get_buffer_memory_requirements(buffer) };
        let hv = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let picked = if let Some(t) = ctx.find_memory_type(reqs.memory_type_bits, local | hv) {
            Some((t, true))
        } else if let Some(t) = ctx.find_memory_type(reqs.memory_type_bits, hv) {
            Some((t, true))
        } else {
            ctx.find_memory_type(reqs.memory_type_bits, local).map(|t| (t, false))
        };
        let Some((mem_type, host_visible)) = picked else {
            // SAFETY: unused.
            unsafe { ctx.device.destroy_buffer(buffer, None) };
            return None;
        };
        // SAFETY: made with `SHADER_DEVICE_ADDRESS` on this device.
        let bda_base =
            unsafe { ctx.device.get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer)) };
        tracing::info!(bda_base = format_args!("{bda_base:#x}"), bda_end = format_args!("{:#x}", bda_base + ADDRESS_SPAN), size = ADDRESS_SPAN, "native Vulkan sparse BDA buffer created");
        let budget = memory_plan(caps).budget;
        let max_heaps = ((budget / 2) / (u64::from(CHUNK_TILES) * TILE_SIZE)).max(1) as usize;
        let backend = Self {
            ctx,
            buffer,
            bda_base,
            mem_type,
            host_visible,
            state: Mutex::new(SparseState {
                mapped: HashMap::new(),
                host_imported: std::collections::HashSet::new(),
                host_heaps: Vec::new(),
                free: Vec::new(),
                heaps: Vec::new(),
                heap_ptrs: Vec::new(),
                max_heaps,
                pending: Vec::new(),
            }),
        };
        // Map BDA tile 0 (offset 0) to a shared zero page so the emitter's
        // bad-address guard (redirect to BDA offset 0) reads defined zeros
        // instead of faulting on an unmapped page.
        if GpuMemoryBackend::map_pages(&backend, 0, 1, PageHome::DeviceVram) {
            GpuMemoryBackend::flush_mappings(&backend);
            let zeros = vec![0u8; TILE_SIZE as usize];
            let _ = backend.write_mapped(0, &zeros);
        }
        Some(backend)
    }

    fn alloc_chunk(&self) -> Option<(vk::DeviceMemory, *mut u8)> {
        let chunk_size = u64::from(CHUNK_TILES) * TILE_SIZE;
        let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
        let mai = vk::MemoryAllocateInfo::default()
            .allocation_size(chunk_size)
            .memory_type_index(self.mem_type)
            .push_next(&mut flags);
        let mem = self.ctx.allocate(&mai)?;
        let ptr = if self.host_visible {
            // SAFETY: host-visible memory just made, not mapped yet; mapped
            // for the life of the backend.
            unsafe { self.ctx.device.map_memory(mem, 0, chunk_size, vk::MemoryMapFlags::empty()) }
                .unwrap_or(std::ptr::null_mut())
        } else {
            std::ptr::null_mut()
        };
        Some((mem, ptr.cast::<u8>()))
    }

    /// Zero-copy imports full 64 KiB tiles within `[addr, addr + len)` directly
    /// from host virtual memory via `VK_EXT_external_memory_host`, skipping copies
    /// in [`Self::write_mapped`] and [`Self::read_mapped`].
    pub fn ensure_host_imported(&self, _addr: u64, _len: usize) -> usize {
        // Zero-copy per-tile import is allowed only when the host exposes
        // `VK_EXT_external_memory_host` and the driver does NOT alias title
        // memory (no unified-memory alias): the patched RADV's
        // AMDGPU_VA_OP_REPLACE fails with -ENOENT when a title VA already has a
        // PTE from the UM alias. Otherwise fall through to ensure_mapped +
        // write_mapped (shared alloc_chunk tiles), which copies the title bytes
        // without a per-tile import.
        if !(self.ctx.caps.external_memory_host && !um_alias_active()) {
            return 0;
        }
        // Import path retained for the non-UM host-memory case; the per-tile
        // VkDeviceMemory import is not yet wired, so fall through.
        0
    }

    /// Ensures `[addr, addr + len)` is mapped in the `2^40` sparse buffer.
    pub fn ensure_mapped(&self, addr: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = addr.checked_add(len as u64) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = addr & !(TILE_SIZE - 1);
        let last_tile = (end - 1) & !(TILE_SIZE - 1);
        let pages = ((last_tile - first) / TILE_SIZE + 1) as usize;
        if GpuMemoryBackend::map_pages(self, first, pages, PageHome::DeviceVram) {
            GpuMemoryBackend::flush_mappings(self);
            true
        } else {
            false
        }
    }

    /// Copies host bytes into already-mapped host-visible sparse tiles.
    pub fn write_mapped(&self, addr: u64, src: &[u8]) -> bool {
        if !self.host_visible || src.is_empty() {
            return src.is_empty();
        }
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut off = 0usize;
        while off < src.len() {
            let cur = addr + off as u64;
            let tile = (cur / TILE_SIZE) as u32;
            let in_tile = (cur % TILE_SIZE) as usize;
            let chunk = (src.len() - off).min(TILE_SIZE as usize - in_tile);
            if s.host_imported.contains(&tile) {
                off += chunk;
                continue;
            }
            let Some(&(heap_idx, heap_tile)) = s.mapped.get(&tile) else {
                return false;
            };
            let base = s.heap_ptrs[heap_idx];
            if base.is_null() {
                return false;
            }
            // SAFETY: `base` maps a whole chunk; `heap_tile` is inside it and
            // `in_tile + chunk <= TILE_SIZE`.
            unsafe {
                let dst = base.add(heap_tile as usize * TILE_SIZE as usize + in_tile);
                std::ptr::copy_nonoverlapping(src.as_ptr().add(off), dst, chunk);
            }
            off += chunk;
        }
        true
    }

    /// Whether `[addr, addr + len)` is fully mapped in the sparse BDA buffer.
    pub fn is_mapped(&self, addr: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let first = (addr / TILE_SIZE) as u32;
        let last = ((addr + len as u64 - 1) / TILE_SIZE) as u32;
        (first..=last).all(|t| s.mapped.contains_key(&t) || s.host_imported.contains(&t))
    }

    /// Reads bytes from already-mapped host-visible sparse tiles.
    pub fn read_mapped(&self, addr: u64, dst: &mut [u8]) -> bool {
        if !self.host_visible || dst.is_empty() {
            return dst.is_empty();
        }
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut off = 0usize;
        while off < dst.len() {
            let cur = addr + off as u64;
            let tile = (cur / TILE_SIZE) as u32;
            let in_tile = (cur % TILE_SIZE) as usize;
            let chunk = (dst.len() - off).min(TILE_SIZE as usize - in_tile);
            if s.host_imported.contains(&tile) {
                off += chunk;
                continue;
            }
            let Some(&(heap_idx, heap_tile)) = s.mapped.get(&tile) else {
                return false;
            };
            let base = s.heap_ptrs[heap_idx];
            if base.is_null() {
                return false;
            }
            // SAFETY: as in `write_mapped`.
            unsafe {
                let src = base.add(heap_tile as usize * TILE_SIZE as usize + in_tile);
                std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr().add(off), chunk);
            }
            off += chunk;
        }
        true
    }
}

impl Drop for VkSparseBackend<'_> {
    fn drop(&mut self) {
        let s = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the backend owns the buffer and its tile memory; the
        // context outlives it and nothing submitted after the drop uses them.
        unsafe {
            self.ctx.device.destroy_buffer(self.buffer, None);
            for &mem in s.heaps.iter().chain(&s.host_heaps) {
                self.ctx.device.free_memory(mem, None);
            }
        }
    }
}

impl GpuMemoryBackend for VkSparseBackend<'_> {
    fn map_pages(&self, base_addr: u64, pages: usize, _home: PageHome) -> bool {
        if pages == 0 {
            return true;
        }
        let Some(end) = base_addr.checked_add(pages as u64 * PAGE_SIZE) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = (base_addr / PAGE_SIZE) as u32;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..pages as u32 {
            let tile = first + i;
            if s.mapped.contains_key(&tile) || s.host_imported.contains(&tile) {
                continue;
            }
            let (heap_idx, heap_tile) = if let Some(h) = s.free.iter().position(|f| !f.is_empty()) {
                (h, s.free[h].pop().unwrap())
            } else if s.heaps.len() < s.max_heaps {
                let Some((mem, ptr)) = self.alloc_chunk() else {
                    return false;
                };
                s.heaps.push(mem);
                s.heap_ptrs.push(ptr);
                s.free.push((1..CHUNK_TILES).rev().collect());
                (s.heaps.len() - 1, 0)
            } else {
                return false;
            };
            let mem = s.heaps[heap_idx];
            s.mapped.insert(tile, (heap_idx, heap_tile));
            s.pending.push(vk::SparseMemoryBind {
                resource_offset: u64::from(tile) * TILE_SIZE,
                size: TILE_SIZE,
                memory: mem,
                memory_offset: u64::from(heap_tile) * TILE_SIZE,
                flags: vk::SparseMemoryBindFlags::empty(),
            });
        }
        true
    }

    fn unmap_pages(&self, base_addr: u64, pages: usize) -> bool {
        if pages == 0 {
            return true;
        }
        let Some(end) = base_addr.checked_add(pages as u64 * PAGE_SIZE) else {
            return false;
        };
        if end > ADDRESS_SPAN {
            return false;
        }
        let first = (base_addr / PAGE_SIZE) as u32;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..pages as u32 {
            let tile = first + i;
            if let Some((heap_idx, heap_tile)) = s.mapped.remove(&tile) {
                s.free[heap_idx].push(heap_tile);
                s.pending.push(vk::SparseMemoryBind {
                    resource_offset: u64::from(tile) * TILE_SIZE,
                    size: TILE_SIZE,
                    memory: vk::DeviceMemory::null(),
                    memory_offset: 0,
                    flags: vk::SparseMemoryBindFlags::empty(),
                });
            }
        }
        true
    }

    fn flush_mappings(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if lost() {
            // Nothing binds on a lost device; the tiles stay unmapped.
            s.pending.clear();
            return;
        }
        if s.pending.is_empty() {
            return;
        }
        let binds = std::mem::take(&mut s.pending);
        // Bind in bounded batches: a single vkQueueBindSparse with thousands of
        // binds can fail (rc=-4) at the world transition, leaving the BDA buffer
        // unmapped and the title writing to a null pointer. Chunk to 256.
        let _ql = self.ctx.queue_lock.lock();
        for chunk in binds.chunks(256) {
            let buf_binds = [vk::SparseBufferMemoryBindInfo::default().buffer(self.buffer).binds(chunk)];
            let bsi = vk::BindSparseInfo::default().buffer_binds(&buf_binds);
            // SAFETY: the buffer and every bound memory belong to this
            // device; the queue is used under `queue_lock`.
            let bound = check("sparse buffer bind", unsafe { self.ctx.device.queue_bind_sparse(self.ctx.queue, &[bsi], vk::Fence::null()) });
            if bound.is_ok() {
                journal::submitted(None, || format!("bind sparse BDA buffer: {} binds", chunk.len()));
            }
            if let Err(rc) = bound {
                let first_bad = chunk.first().map(|b| (b.resource_offset, b.size, b.memory, b.memory_offset));
                tracing::warn!(
                    ?rc,
                    bind_count = chunk.len(),
                    first = ?first_bad,
                    "native Vulkan: queue_bind_sparse (BDA buffer) failed"
                );
            }
            // No queue_wait_idle per chunk: the bound tiles are written by
            // the host (host-visible memory), not read back by the CPU.
        }
        // The spec orders a bind against later submits only through a
        // semaphore or a wait; the RECTLIST hang may be a draw reading a
        // tile whose bind has not run (`docs/TODO/vk-intro-freeze.md`).
        if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_VK_BIND_WAIT") {
            // SAFETY: the queue is ours, used under `queue_lock`.
            let t = std::time::Instant::now();
            let ok = check("sparse bind drain", unsafe { self.ctx.device.queue_wait_idle(self.ctx.queue) }).is_ok();
            journal::waited("sparse bind drain", t, ok, None);
        }
    }
}

