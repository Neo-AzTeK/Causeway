//! Host-visible buffers with device addresses: allocate, import, read, write, free.

use super::*;

/// Every use a backend buffer can be put to: shader storage through its
/// address, index and vertex input, and either end of a copy.
const BDA_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::STORAGE_BUFFER.as_raw()
        | vk::BufferUsageFlags::INDEX_BUFFER.as_raw()
        | vk::BufferUsageFlags::VERTEX_BUFFER.as_raw()
        | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS.as_raw()
        | vk::BufferUsageFlags::TRANSFER_SRC.as_raw()
        | vk::BufferUsageFlags::TRANSFER_DST.as_raw(),
);

impl VkContext {
    /// A buffer bound to fresh memory of the first type that has `props`
    /// (each entry of `props` tried in order). `alloc` extends the allocate
    /// info (device-address flags, a host-pointer import). On any failure
    /// nothing is left allocated.
    pub(super) fn make_buffer(
        &self,
        bci: &vk::BufferCreateInfo<'_>,
        props: &[vk::MemoryPropertyFlags],
        alloc: impl FnOnce(vk::MemoryAllocateInfo<'_>, u64) -> Option<vk::DeviceMemory>,
    ) -> Option<(vk::Buffer, vk::DeviceMemory, vk::MemoryRequirements)> {
        // SAFETY: a valid create info on a live device.
        let buffer = unsafe { self.device.create_buffer(bci, None) }.ok()?;
        // SAFETY: `buffer` was just made on this device.
        let reqs = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let bound = props
            .iter()
            .find_map(|&p| self.find_memory_type(reqs.memory_type_bits, p))
            .and_then(|ty| alloc(vk::MemoryAllocateInfo::default().memory_type_index(ty), reqs.size))
            .and_then(|memory| {
                // SAFETY: both were made on this device; offset 0 meets the requirements.
                match unsafe { self.device.bind_buffer_memory(buffer, memory, 0) } {
                    Ok(()) => Some(memory),
                    Err(_) => {
                        // SAFETY: unbound, unused.
                        unsafe { self.device.free_memory(memory, None) };
                        None
                    }
                }
            });
        match bound {
            Some(memory) => Some((buffer, memory, reqs)),
            None => {
                // SAFETY: unused.
                unsafe { self.device.destroy_buffer(buffer, None) };
                None
            }
        }
    }

    /// `vkAllocateMemory` of `mai` grown to `size`, `None` on failure.
    pub(super) fn allocate(&self, mai: &vk::MemoryAllocateInfo<'_>) -> Option<vk::DeviceMemory> {
        // SAFETY: a valid allocate info (and chain) on a live device.
        unsafe { self.device.allocate_memory(mai, None) }.ok()
    }

    fn device_address(&self, buffer: vk::Buffer) -> u64 {
        // SAFETY: `buffer` was made with `SHADER_DEVICE_ADDRESS` on this device.
        unsafe { self.device.get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer)) }
    }

    /// Returns a persistent HOST_CACHED (with COHERENT if available) mapped
    /// staging buffer of at least `size` bytes, creating it on first use. The
    /// mapped pointer is cached so readbacks avoid per-frame alloc/map/unmap.
    pub(super) fn readback_staging_ptr(&self, size: u64) -> Option<*mut c_void> {
        let mut slot = self.readback_staging.lock();
        if let Some((_, _, ptr, cap, _)) = slot.as_ref()
            && *cap >= size
        {
            return Some(*ptr);
        }
        let cached = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED;
        let coherent = cached | vk::MemoryPropertyFlags::HOST_COHERENT;
        let bci = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::TRANSFER_SRC);
        let (buffer, memory, reqs) =
            self.make_buffer(&bci, &[coherent, cached], |mai, n| self.allocate(&mai.allocation_size(n)))?;
        let is_coherent = self.mem_props.memory_types
            [self.memory_type_of(reqs.memory_type_bits, &[coherent, cached]).unwrap_or(0) as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::HOST_COHERENT);
        // SAFETY: host-visible memory just bound, not mapped yet.
        let ptr = match unsafe { self.device.map_memory(memory, 0, reqs.size, vk::MemoryMapFlags::empty()) } {
            Ok(p) if !p.is_null() => p,
            _ => {
                // SAFETY: unused.
                unsafe {
                    self.device.destroy_buffer(buffer, None);
                    self.device.free_memory(memory, None);
                }
                return None;
            }
        };
        if let Some((old_buf, old_mem, ..)) = slot.replace((buffer, memory, ptr, reqs.size, is_coherent)) {
            // SAFETY: the old staging buffer's readers finished before they
            // returned its data; it is only reached through this slot.
            unsafe {
                self.device.unmap_memory(old_mem);
                self.device.destroy_buffer(old_buf, None);
                self.device.free_memory(old_mem, None);
            }
        }
        Some(ptr)
    }

    /// The memory type `make_buffer` picks for these bits and preferences.
    fn memory_type_of(&self, type_bits: u32, props: &[vk::MemoryPropertyFlags]) -> Option<u32> {
        props.iter().find_map(|&p| self.find_memory_type(type_bits, p))
    }

    /// Allocates a host-visible coherent buffer with a 64-bit Vulkan BDA pointer.
    pub fn alloc_host_bda_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        let bci = vk::BufferCreateInfo::default().size(size).usage(BDA_USAGE);
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let (buffer, memory, _) = self.make_buffer(&bci, &[host], |mai, n| {
            let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
            self.allocate(&mai.allocation_size(n).push_next(&mut flags))
        })?;
        Some(VkBdaBuffer { buffer, memory, size, bda: self.device_address(buffer) })
    }

    /// Zero-copy import of a 4 KiB-aligned host virtual allocation into a
    /// Vulkan BDA buffer via `VK_EXT_external_memory_host`.
    pub fn import_host_bda_buffer(&self, host_ptr: *mut c_void, size: u64) -> Option<VkBdaBuffer> {
        if !self.caps.external_memory_host || host_ptr.is_null() || size == 0 {
            return None;
        }
        let host_alloc = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
        let mut ext_buf = vk::ExternalMemoryBufferCreateInfo::default().handle_types(host_alloc);
        let bci = vk::BufferCreateInfo::default().size(size).usage(BDA_USAGE).push_next(&mut ext_buf);
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let (buffer, memory, _) = self.make_buffer(&bci, &[host, vk::MemoryPropertyFlags::empty()], |mai, n| {
            let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
            let mut import =
                vk::ImportMemoryHostPointerInfoEXT::default().handle_type(host_alloc).host_pointer(host_ptr);
            self.allocate(&mai.allocation_size(n.max(size)).push_next(&mut import).push_next(&mut flags))
        })?;
        Some(VkBdaBuffer { buffer, memory, size, bda: self.device_address(buffer) })
    }

    /// Maps `buf` for the length of `f`. `buf` must not be mapped already.
    fn with_mapped(&self, buf: &VkBdaBuffer, f: impl FnOnce(*mut u8)) -> bool {
        // SAFETY: `buf` is host-visible memory of this device, not mapped now.
        let Ok(ptr) = (unsafe { self.device.map_memory(buf.memory, 0, buf.size, vk::MemoryMapFlags::empty()) }) else {
            return false;
        };
        f(ptr.cast());
        // SAFETY: mapped just above.
        unsafe { self.device.unmap_memory(buf.memory) };
        true
    }

    pub fn write_buffer(&self, buf: &VkBdaBuffer, data: &[u8]) -> bool {
        self.with_mapped(buf, |p| {
            // SAFETY: `p` maps `buf.size` bytes; at most that many are written.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len().min(buf.size as usize)) }
        })
    }

    pub fn read_buffer(&self, buf: &VkBdaBuffer, out: &mut [u8]) -> bool {
        self.with_mapped(buf, |p| {
            // SAFETY: `p` maps `buf.size` bytes; at most that many are read.
            unsafe { std::ptr::copy_nonoverlapping(p, out.as_mut_ptr(), out.len().min(buf.size as usize)) }
        })
    }

    pub fn free_buffer(&self, buf: VkBdaBuffer) {
        // SAFETY: the caller hands the buffer over; no submission uses it any more.
        unsafe {
            self.device.destroy_buffer(buf.buffer, None);
            self.device.free_memory(buf.memory, None);
        }
    }
}

/// Size of the RECTLIST vertex ring.
const RECT_RING: u64 = 4 << 20;

/// The ring's buffer, its persistent mapping (as an address) and the next free offset.
static RECT_RING_STATE: std::sync::Mutex<Option<(vk::Buffer, usize, u64)>> = std::sync::Mutex::new(None);

impl VkContext {
    /// Copies `data` into an ordinary host-visible vertex buffer (not the
    /// sparse BDA buffer) and returns the buffer and offset to bind. When
    /// the ring is full the graphics batch is flushed (it drains the queue)
    /// and the ring starts over, so a draw still queued never has its
    /// vertices overwritten.
    pub fn rect_ring_write(&self, data: &[u8]) -> Option<(vk::Buffer, u64)> {
        let need = (data.len() as u64).div_ceil(256) * 256;
        if need > RECT_RING || lost() {
            return None;
        }
        let mut st = RECT_RING_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if st.is_none() {
            let bci = vk::BufferCreateInfo::default()
                .size(RECT_RING)
                .usage(vk::BufferUsageFlags::VERTEX_BUFFER);
            let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let (buffer, memory, _) =
                self.make_buffer(&bci, &[host], |mai, n| self.allocate(&mai.allocation_size(n)))?;
            // SAFETY: host-visible memory just bound, not mapped yet; it stays mapped.
            let ptr = unsafe { self.device.map_memory(memory, 0, RECT_RING, vk::MemoryMapFlags::empty()) }.ok()?;
            *st = Some((buffer, ptr as usize, 0));
        }
        let (buffer, ptr, next) = st.as_mut()?;
        if *next + need > RECT_RING {
            if !self.flush_graphics_batch() {
                return None;
            }
            *next = 0;
        }
        let at = *next;
        *next += need;
        // SAFETY: `at + need` fits the mapped ring; nothing queued reads this range (see above).
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), (*ptr as *mut u8).add(at as usize), data.len()) };
        Some((*buffer, at))
    }
}
