//! The title address space as one sparse buffer with a device address.

use super::*;

/// Native Vulkan `2^40`-byte sparse buffer implementing [`GpuMemoryBackend`]
/// with a single 64-bit BDA base pointer and batched `vkQueueBindSparse`.
pub struct VkSparseBackend<'a> {
    ctx: &'a VkContext,
    pub buffer: u64,
    pub bda_base: u64,
    mem_type: u32,
    host_visible: bool,
    state: Mutex<SparseState>,
}

struct SparseState {
    mapped: HashMap<u32, (usize, u32)>,
    host_imported: std::collections::HashSet<u32>,
    host_heaps: Vec<u64>,
    free: Vec<Vec<u32>>,
    heaps: Vec<u64>,
    heap_ptrs: Vec<*mut u8>,
    max_heaps: usize,
    pending: Vec<VkSparseMemoryBind>,
}

// SAFETY: `heap_ptrs` are persistent coherent host-visible mappings guarded by `state`.
unsafe impl Send for SparseState {}
unsafe impl Sync for SparseState {}

impl<'a> VkSparseBackend<'a> {
    pub fn new(ctx: &'a VkContext, caps: &Caps) -> Option<Self> {
        if !ctx.caps.sparse_residency_buffer || !ctx.caps.buffer_device_address {
            return None;
        }
        let ext_buf = VkExternalMemoryBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
        };
        let mut bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: if ctx.caps.external_memory_host {
                (&raw const ext_buf).cast()
            } else {
                std::ptr::null()
            },
            flags: VK_BUFFER_CREATE_SPARSE_BINDING_BIT | VK_BUFFER_CREATE_SPARSE_RESIDENCY_BIT,
            size: ADDRESS_SPAN,
            usage: VK_BUFFER_USAGE_STORAGE_BUFFER_BIT
                | VK_BUFFER_USAGE_INDEX_BUFFER_BIT
                | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT
                | VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT
                | VK_BUFFER_USAGE_TRANSFER_SRC_BIT
                | VK_BUFFER_USAGE_TRANSFER_DST_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0u64;
        if unsafe { (ctx.vk.create_buffer)(ctx.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            bci.p_next = std::ptr::null();
            if unsafe { (ctx.vk.create_buffer)(ctx.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
                return None;
            }
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (ctx.vk.get_buf_mem_reqs)(ctx.device, buffer, &mut reqs) };
        let hv = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
        let (mem_type, host_visible) = if let Some(t) = ctx.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT | hv) {
            (t, true)
        } else if let Some(t) = ctx.find_memory_type(reqs.memory_type_bits, hv) {
            (t, true)
        } else {
            (ctx.find_memory_type(reqs.memory_type_bits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT)?, false)
        };
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda_base = unsafe { (ctx.vk.get_bda)(ctx.device, &bdai) };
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

    fn alloc_chunk(&self) -> Option<(u64, *mut u8)> {
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let chunk_size = u64::from(CHUNK_TILES) * TILE_SIZE;
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const flags_info).cast(),
            allocation_size: chunk_size,
            memory_type_index: self.mem_type,
        };
        let mut mem = 0u64;
        if unsafe { (self.ctx.vk.alloc_mem)(self.ctx.device, &mai, std::ptr::null(), &mut mem) } != VK_SUCCESS {
            return None;
        }
        let mut ptr = std::ptr::null_mut();
        if self.host_visible
            && unsafe { (self.ctx.vk.map_mem)(self.ctx.device, mem, 0, chunk_size, 0, &mut ptr) } != VK_SUCCESS
        {
            ptr = std::ptr::null_mut();
        }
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
        unsafe {
            (self.ctx.vk.destroy_buffer)(self.ctx.device, self.buffer, std::ptr::null());
            for &mem in &s.heaps {
                (self.ctx.vk.free_mem)(self.ctx.device, mem, std::ptr::null());
            }
            for &mem in &s.host_heaps {
                (self.ctx.vk.free_mem)(self.ctx.device, mem, std::ptr::null());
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
            s.pending.push(VkSparseMemoryBind {
                resource_offset: u64::from(tile) * TILE_SIZE,
                size: TILE_SIZE,
                memory: mem,
                memory_offset: u64::from(heap_tile) * TILE_SIZE,
                flags: 0,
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
                s.pending.push(VkSparseMemoryBind {
                    resource_offset: u64::from(tile) * TILE_SIZE,
                    size: TILE_SIZE,
                    memory: 0,
                    memory_offset: 0,
                    flags: 0,
                });
            }
        }
        true
    }

    fn flush_mappings(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.pending.is_empty() {
            return;
        }
        let binds = std::mem::take(&mut s.pending);
        // Bind in bounded batches: a single vkQueueBindSparse with thousands of
        // binds can fail (rc=-4) at the world transition, leaving the BDA buffer
        // unmapped and the title writing to a null pointer. Chunk to 256.
        let _ql = self.ctx.queue_lock.lock();
        for chunk in binds.chunks(256) {
            let buf_bind = VkSparseBufferMemoryBindInfo {
                buffer: self.buffer,
                bind_count: chunk.len() as u32,
                binds: chunk.as_ptr(),
            };
            let bsi = VkBindSparseInfo {
                s_type: VK_STRUCTURE_TYPE_BIND_SPARSE_INFO,
                p_next: std::ptr::null(),
                wait_sem_count: 0,
                wait_sems: std::ptr::null(),
                buffer_bind_count: 1,
                buffer_binds: &buf_bind,
                image_opaque_bind_count: 0,
                image_opaque_binds: std::ptr::null(),
                image_bind_count: 0,
                image_binds: std::ptr::null(),
                signal_sem_count: 0,
                signal_sems: std::ptr::null(),
            };
            unsafe {
                let rc = (self.ctx.vk.queue_bind_sparse)(self.ctx.queue, 1, &bsi, 0);
                if rc != VK_SUCCESS {
                    let first_bad = chunk.first().map(|b| (b.resource_offset, b.size, b.memory, b.memory_offset));
                    tracing::warn!(
                        rc,
                        bind_count = chunk.len(),
                        first = ?first_bad,
                        "native Vulkan: queue_bind_sparse (BDA buffer) failed"
                    );
                }
                // No queue_wait_idle per chunk: binds and later submits are
                // ordered on the same queue, and the bound tiles are written by
                // the host (host-visible memory), not read back by the CPU.
            }
        }
    }
}

