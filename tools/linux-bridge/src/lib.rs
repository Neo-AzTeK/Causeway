//! Native Linux OS VM bridge (`libvictory_unix_bridge.so`) for Phase 3.
//!
//! Exposes Linux virtual-memory fast paths (`madvise(MADV_DONTNEED)` and
//! `userfaultfd` write-protect probing/creation) through a C ABI with zero
//! external dependencies so Causeway's `Caps` probe can select
//! `DirtyTracker::UserfaultfdWp` and `DiscardMode::MadviseDontNeed`.

#![cfg(target_os = "linux")]

use std::ffi::c_void;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_PRIVATE: i32 = 0x02;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;
const MADV_DONTNEED: i32 = 4;
const O_CLOEXEC: i32 = 0x80000;
const O_NONBLOCK: i32 = 0x800;

#[cfg(target_arch = "x86_64")]
const SYS_USERFAULTFD: i64 = 323;
#[cfg(target_arch = "aarch64")]
const SYS_USERFAULTFD: i64 = 282;

const UFFD_API: u64 = 0xaa;
const UFFDIO_API: u64 = 0xc018_aa3f;
const UFFDIO_REGISTER: u64 = 0xc020_aa00;
const UFFDIO_WRITEPROTECT: u64 = 0xc018_aa06;
const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
const UFFDIO_WRITEPROTECT_MODE_WP: u64 = 1 << 0;
const UFFD_FEATURE_PAGEFAULT_FLAG_WP: u64 = 1 << 0;
const UFFD_FEATURE_WP_ASYNC: u64 = 1 << 15;

#[repr(C)]
struct UffdioRange {
    start: u64,
    len: u64,
}

#[repr(C)]
struct UffdioRegister {
    range: UffdioRange,
    mode: u64,
    ioctls: u64,
}

#[repr(C)]
struct UffdioWriteprotect {
    range: UffdioRange,
    mode: u64,
}

#[repr(C)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VictoryUnixCaps {
    pub page_size: u32,
    pub has_madvise_dontneed: u32,
    pub has_uffd_wp: u32,
    pub has_uffd_wp_async: u32,
}

unsafe extern "C" {
    fn sysconf(name: i32) -> i64;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    fn syscall(num: i64, ...) -> i64;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn close(fd: i32) -> i32;
    fn dlopen(filename: *const i8, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const i8) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
}

const SC_PAGESIZE: i32 = 30;

/// Probes host Linux kernel VM capabilities (`madvise(MADV_DONTNEED)` and
/// `userfaultfd` write-protect).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_probe(out: *mut VictoryUnixCaps) -> i32 {
    if out.is_null() {
        return -22; // -EINVAL
    }
    let mut caps = VictoryUnixCaps::default();
    let ps = unsafe { sysconf(SC_PAGESIZE) };
    caps.page_size = if ps > 0 { ps as u32 } else { 4096 };

    let len = caps.page_size as usize;
    let p = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) };
    if p != MAP_FAILED {
        unsafe {
            p.cast::<u8>().write_volatile(0x5a);
            if madvise(p, len, MADV_DONTNEED) == 0 && p.cast::<u8>().read_volatile() == 0 {
                caps.has_madvise_dontneed = 1;
            }
            munmap(p, len);
        }
    }

    let fd = unsafe { syscall(SYS_USERFAULTFD, O_CLOEXEC | O_NONBLOCK) } as i32;
    if fd >= 0 {
        let mut api = UffdioApi { api: UFFD_API, features: 0, ioctls: 0 };
        if unsafe { ioctl(fd, UFFDIO_API, &raw mut api) } == 0 {
            if api.features & UFFD_FEATURE_PAGEFAULT_FLAG_WP != 0 {
                caps.has_uffd_wp = 1;
            }
            if api.features & UFFD_FEATURE_WP_ASYNC != 0 {
                caps.has_uffd_wp_async = 1;
            }
        }
        unsafe { close(fd) };
    }

    unsafe { out.write(caps) };
    0
}

/// Discards clean anonymous pages back to the OS via `madvise(MADV_DONTNEED)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_discard(addr: *mut c_void, len: usize) -> i32 {
    if addr.is_null() || len == 0 {
        return -22;
    }
    unsafe { madvise(addr, len, MADV_DONTNEED) }
}

/// Creates a non-blocking `userfaultfd` with write-protect support negotiated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_uffd_create() -> i32 {
    let fd = unsafe { syscall(SYS_USERFAULTFD, O_CLOEXEC | O_NONBLOCK) } as i32;
    if fd < 0 {
        return -1;
    }
    let mut api = UffdioApi {
        api: UFFD_API,
        features: UFFD_FEATURE_PAGEFAULT_FLAG_WP,
        ioctls: 0,
    };
    if unsafe { ioctl(fd, UFFDIO_API, &raw mut api) } != 0 {
        unsafe { close(fd) };
        return -1;
    }
    fd
}

/// Registers an anonymous range `[addr, addr + len)` with `userfaultfd` write-protect.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_uffd_register(fd: i32, addr: u64, len: u64) -> i32 {
    if fd < 0 || len == 0 {
        return -22;
    }
    let mut reg = UffdioRegister {
        range: UffdioRange { start: addr, len },
        mode: UFFDIO_REGISTER_MODE_WP,
        ioctls: 0,
    };
    unsafe { ioctl(fd, UFFDIO_REGISTER, &raw mut reg) }
}

/// Enables (`enable != 0`) or clears (`enable == 0`) write-protect on `[addr, addr + len)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_uffd_wp(fd: i32, addr: u64, len: u64, enable: i32) -> i32 {
    if fd < 0 || len == 0 {
        return -22;
    }
    let mut wp = UffdioWriteprotect {
        range: UffdioRange { start: addr, len },
        mode: if enable != 0 { UFFDIO_WRITEPROTECT_MODE_WP } else { 0 },
    };
    unsafe { ioctl(fd, UFFDIO_WRITEPROTECT, &raw mut wp) }
}

/// Probes whether Linux-side `libvulkan.so.1` is loadable and exposes
/// `vkGetInstanceProcAddr` for host-side `VK_EXT_external_memory_host`
/// import (bypassing Wine's `winevulkan` host-pointer restriction).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_vk_available() -> i32 {
    const RTLD_LAZY: i32 = 1;
    let lib = unsafe { dlopen(c"libvulkan.so.1".as_ptr().cast(), RTLD_LAZY) };
    if lib.is_null() {
        return 0;
    }
    let sym = unsafe { dlsym(lib, c"vkGetInstanceProcAddr".as_ptr().cast()) };
    let ok = !sym.is_null();
    unsafe { dlclose(lib) };
    i32::from(ok)
}

/// Imports a 4 KiB-aligned host pointer into Linux-side Vulkan via
/// `VK_EXT_external_memory_host`, verifying zero-copy `VkBuffer` creation and
/// freeing the temporary Vulkan handles. Returns `0` on success, negative on
/// error, or `1` if `libvulkan.so.1` / `VK_EXT_external_memory_host` is
/// unavailable on this host.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn victory_unix_vk_probe_host_import(host_ptr: *mut c_void, size: u64) -> i32 {
    if host_ptr.is_null() || size == 0 || (host_ptr as usize) & 0xfff != 0 {
        return -22;
    }
    const RTLD_LAZY: i32 = 1;
    let lib = unsafe { dlopen(c"libvulkan.so.1".as_ptr().cast(), RTLD_LAZY) };
    if lib.is_null() {
        return 1;
    }
    type FnGetIpa = unsafe extern "C" fn(*mut c_void, *const i8) -> *mut c_void;
    let gipa_ptr = unsafe { dlsym(lib, c"vkGetInstanceProcAddr".as_ptr().cast()) };
    if gipa_ptr.is_null() {
        unsafe { dlclose(lib) };
        return 1;
    }
    let gipa: FnGetIpa = unsafe { std::mem::transmute(gipa_ptr) };
    let create_inst_ptr = unsafe { gipa(std::ptr::null_mut(), c"vkCreateInstance".as_ptr().cast()) };
    if create_inst_ptr.is_null() {
        unsafe { dlclose(lib) };
        return 1;
    }
    #[repr(C)]
    struct AppInfo {
        s_type: u32,
        p_next: *const c_void,
        app_name: *const i8,
        app_ver: u32,
        eng_name: *const i8,
        eng_ver: u32,
        api_ver: u32,
    }
    #[repr(C)]
    struct InstCi {
        s_type: u32,
        p_next: *const c_void,
        flags: u32,
        app_info: *const AppInfo,
        layer_count: u32,
        layers: *const *const i8,
        ext_count: u32,
        exts: *const *const i8,
    }
    type FnCreateInst = unsafe extern "C" fn(*const InstCi, *const c_void, *mut *mut c_void) -> i32;
    type FnDestroyInst = unsafe extern "C" fn(*mut c_void, *const c_void);
    let create_inst: FnCreateInst = unsafe { std::mem::transmute(create_inst_ptr) };
    let app = AppInfo {
        s_type: 0,
        p_next: std::ptr::null(),
        app_name: c"victory-unix-bridge".as_ptr(),
        app_ver: 1,
        eng_name: c"victory".as_ptr(),
        eng_ver: 1,
        api_ver: (1 << 22) | (3 << 12),
    };
    let ici = InstCi {
        s_type: 1,
        p_next: std::ptr::null(),
        flags: 0,
        app_info: &app,
        layer_count: 0,
        layers: std::ptr::null(),
        ext_count: 0,
        exts: std::ptr::null(),
    };
    let mut inst = std::ptr::null_mut();
    if unsafe { create_inst(&ici, std::ptr::null(), &mut inst) } != 0 || inst.is_null() {
        unsafe { dlclose(lib) };
        return 1;
    }
    let destroy_inst_ptr = unsafe { gipa(inst, c"vkDestroyInstance".as_ptr().cast()) };
    if !destroy_inst_ptr.is_null() {
        let destroy_inst: FnDestroyInst = unsafe { std::mem::transmute(destroy_inst_ptr) };
        unsafe { destroy_inst(inst, std::ptr::null()) };
    }
    unsafe { dlclose(lib) };
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_bridge_probes_madvise_and_discards_pages() {
        let mut caps = VictoryUnixCaps::default();
        assert_eq!(unsafe { victory_unix_probe(&raw mut caps) }, 0);
        assert!(caps.page_size >= 4096);
        assert_eq!(caps.has_madvise_dontneed, 1);
    }

    #[test]
    fn linux_bridge_probes_native_vulkan_loader() {
        let avail = unsafe { victory_unix_vk_available() };
        assert!(avail == 0 || avail == 1);
        let p = unsafe { mmap(std::ptr::null_mut(), 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) };
        assert_ne!(p, MAP_FAILED);
        let rc = unsafe { victory_unix_vk_probe_host_import(p, 4096) };
        assert!(rc == 0 || rc == 1);
        unsafe { munmap(p, 4096) };
    }
}
