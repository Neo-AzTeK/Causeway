//! Host-visible buffers with device addresses: allocate, import, read, write, free.

use super::*;

impl VkContext {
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
        // (Re)create: prefer HOST_VISIBLE|HOST_CACHED (COHERENT when present).
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
            usage: VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_TRANSFER_SRC_BIT,
            sharing_mode: VK_SHARING_MODE_EXCLUSIVE,
            queue_family_index_count: 0,
            queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0u64;
        if unsafe { (self.vk.create_buffer)(self.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (self.vk.get_buf_mem_reqs)(self.device, buffer, &mut reqs) };
        let coherent = self
            .find_memory_type(
                reqs.memory_type_bits,
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
            )
            .is_some();
        let req_flags = if coherent {
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT
        } else {
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_CACHED_BIT
        };
        let Some(mem_type) = self.find_memory_type(reqs.memory_type_bits, req_flags) else {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS
            || unsafe { (self.vk.bind_buf_mem)(self.device, buffer, memory, 0) } != VK_SUCCESS
        {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        let mut ptr: *mut c_void = std::ptr::null_mut();
        if unsafe { (self.vk.map_mem)(self.device, memory, 0, reqs.size, 0, &mut ptr) } != VK_SUCCESS || ptr.is_null() {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        if let Some((old_buf, old_mem, old_ptr, _, _)) = slot.replace((buffer, memory, ptr, reqs.size, coherent)) {
            unsafe {
                (self.vk.unmap_mem)(self.device, old_mem);
                (self.vk.destroy_buffer)(self.device, old_buf, std::ptr::null());
                (self.vk.free_mem)(self.device, old_mem, std::ptr::null());
            }
            let _ = old_ptr;
        }
        Some(ptr)
    }

    /// Allocates a host-visible coherent buffer with a 64-bit Vulkan BDA pointer.
    pub fn alloc_host_bda_buffer(&self, size: u64) -> Option<VkBdaBuffer> {
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size,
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
        if unsafe { (self.vk.create_buffer)(self.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (self.vk.get_buf_mem_reqs)(self.device, buffer, &mut reqs) };
        let mem_type = self.find_memory_type(
            reqs.memory_type_bits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        )?;
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const flags_info).cast(),
            allocation_size: reqs.size,
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        }
        if unsafe { (self.vk.bind_buf_mem)(self.device, buffer, memory, 0) } != VK_SUCCESS {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda = unsafe { (self.vk.get_bda)(self.device, &bdai) };
        Some(VkBdaBuffer { buffer, memory, size, bda })
    }

    /// Zero-copy import of a 4 KiB-aligned host virtual allocation into a
    /// Vulkan BDA buffer via `VK_EXT_external_memory_host`.
    pub fn import_host_bda_buffer(&self, host_ptr: *mut c_void, size: u64) -> Option<VkBdaBuffer> {
        if !self.caps.external_memory_host || host_ptr.is_null() || size == 0 {
            return None;
        }
        let ext_buf = VkExternalMemoryBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            handle_types: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
        };
        let bci = VkBufferCreateInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
            p_next: (&raw const ext_buf).cast(),
            flags: 0,
            size,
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
        if unsafe { (self.vk.create_buffer)(self.device, &bci, std::ptr::null(), &mut buffer) } != VK_SUCCESS {
            return None;
        }
        let mut reqs = VkMemoryRequirements::default();
        unsafe { (self.vk.get_buf_mem_reqs)(self.device, buffer, &mut reqs) };
        let Some(mem_type) = self.find_memory_type(
            reqs.memory_type_bits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        ).or_else(|| self.find_memory_type(reqs.memory_type_bits, 0)) else {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        };
        let flags_info = VkMemoryAllocateFlagsInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
            p_next: std::ptr::null(),
            flags: VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
            device_mask: 0,
        };
        let import_info = VkImportMemoryHostPointerInfoEXT {
            s_type: VK_STRUCTURE_TYPE_IMPORT_MEMORY_HOST_POINTER_INFO_EXT,
            p_next: (&raw const flags_info).cast(),
            handle_type: VK_EXTERNAL_MEMORY_HANDLE_TYPE_HOST_ALLOCATION_BIT_EXT,
            host_pointer: host_ptr,
        };
        let mai = VkMemoryAllocateInfo {
            s_type: VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
            p_next: (&raw const import_info).cast(),
            allocation_size: reqs.size.max(size),
            memory_type_index: mem_type,
        };
        let mut memory = 0u64;
        if unsafe { (self.vk.alloc_mem)(self.device, &mai, std::ptr::null(), &mut memory) } != VK_SUCCESS {
            unsafe { (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null()) };
            return None;
        }
        if unsafe { (self.vk.bind_buf_mem)(self.device, buffer, memory, 0) } != VK_SUCCESS {
            unsafe {
                (self.vk.free_mem)(self.device, memory, std::ptr::null());
                (self.vk.destroy_buffer)(self.device, buffer, std::ptr::null());
            }
            return None;
        }
        let bdai = VkBufferDeviceAddressInfo {
            s_type: VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO,
            p_next: std::ptr::null(),
            buffer,
        };
        let bda = unsafe { (self.vk.get_bda)(self.device, &bdai) };
        Some(VkBdaBuffer { buffer, memory, size, bda })
    }

    pub fn write_buffer(&self, buf: &VkBdaBuffer, data: &[u8]) -> bool {
        let mut ptr = std::ptr::null_mut();
        if unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } != VK_SUCCESS {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len().min(buf.size as usize));
            (self.vk.unmap_mem)(self.device, buf.memory);
        }
        true
    }

    pub fn read_buffer(&self, buf: &VkBdaBuffer, out: &mut [u8]) -> bool {
        let mut ptr = std::ptr::null_mut();
        if unsafe { (self.vk.map_mem)(self.device, buf.memory, 0, buf.size, 0, &mut ptr) } != VK_SUCCESS {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), out.len().min(buf.size as usize));
            (self.vk.unmap_mem)(self.device, buf.memory);
        }
        true
    }

    pub fn free_buffer(&self, buf: VkBdaBuffer) {
        unsafe {
            (self.vk.destroy_buffer)(self.device, buf.buffer, std::ptr::null());
            (self.vk.free_mem)(self.device, buf.memory, std::ptr::null());
        }
    }

}
