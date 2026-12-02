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
const UFFD_FEATURE_PAGEFAULT_FLAG_WP: u64 = 1 << 0;
const UFFD_FEATURE_WP_ASYNC: u64 = 1 << 15;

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
}
