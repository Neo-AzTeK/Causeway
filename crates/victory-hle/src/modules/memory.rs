//! The host's `VirtualAlloc` and `VirtualFree` as the title calls them
//! (outside XMem): passed through unchanged, counted so the memory ledger
//! sees what the title commits this way (`docs/memory.md`, step 0).
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;

use victory_gpu::ledger::{Owner, add};
use windows_sys::core::BOOL;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEMORY_BASIC_INFORMATION, VirtualQuery,
};

/// See the module notes. A commit adds its size; the ledger figure is
/// approximate (committing committed pages again counts them again).
pub extern "system" fn VirtualAlloc(address: *const c_void, size: usize, kind: u32, protect: u32) -> *mut c_void {
    // SAFETY: the title's call, passed through.
    let p = unsafe { windows_sys::Win32::System::Memory::VirtualAlloc(address, size, kind, protect) };
    if !p.is_null() {
        if kind & MEM_COMMIT != 0 {
            add(Owner::TitleVirtualDirect, size as i64);
        }
        #[cfg(feature = "diagnostics")]
        if kind & windows_sys::Win32::System::Memory::MEM_RESERVE != 0 {
            victory_gpu::ledger::title_allocation(p as usize, true);
        }
    }
    p
}

/// See the module notes. A release takes off what the allocation had
/// committed, asked before it goes.
pub extern "system" fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    // The card driver's blocks (`xmem`): released through it; a decommit
    // keeps them whole (the host's would leave the driver's pages shown).
    if crate::modules::xmem::is_unified(address as usize) {
        return match kind {
            MEM_RELEASE => crate::modules::xmem::unified_free(address as usize).into(),
            _ => 1,
        };
    }
    let committed = match kind {
        MEM_RELEASE => committed_in(address as usize),
        MEM_DECOMMIT => size,
        _ => 0,
    };
    // SAFETY: the title's call, passed through.
    let ok = unsafe { windows_sys::Win32::System::Memory::VirtualFree(address, size, kind) };
    if ok != 0 {
        add(Owner::TitleVirtualDirect, -(committed as i64));
        #[cfg(feature = "diagnostics")]
        if kind == MEM_RELEASE {
            victory_gpu::ledger::title_allocation(address as usize, false);
        }
    }
    ok
}

/// Committed bytes of the allocation starting at `base`.
fn committed_in(base: usize) -> usize {
    let (mut at, mut committed) = (base, 0);
    loop {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0 || info.AllocationBase as usize != base {
            return committed;
        }
        if info.State == MEM_COMMIT {
            committed += info.RegionSize;
        }
        at = info.BaseAddress as usize + info.RegionSize;
    }
}

pub(crate) fn module() -> crate::HleModule {
    crate::HleModule {
        name: "memory",
        dlls: &["api-ms-win-core-memory-*", "kernel32.dll", "kernelbase.dll"],
        exports: vec![crate::hle_export!(VirtualAlloc), crate::hle_export!(VirtualFree)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Commits count while they live: a commit adds, a decommit and a
    /// release take off.
    #[test]
    fn title_commits_are_counted_until_freed() {
        let before = victory_gpu::ledger::bytes(Owner::TitleVirtualDirect);
        let p = VirtualAlloc(std::ptr::null(), 4 << 16, windows_sys::Win32::System::Memory::MEM_RESERVE, windows_sys::Win32::System::Memory::PAGE_READWRITE);
        assert!(!p.is_null());
        let c = VirtualAlloc(p, 2 << 16, MEM_COMMIT, windows_sys::Win32::System::Memory::PAGE_READWRITE);
        assert_eq!(c, p);
        // Other tests may count too: at least ours.
        assert!(victory_gpu::ledger::bytes(Owner::TitleVirtualDirect) - before >= 2 << 16);
        assert_ne!(VirtualFree(p, 1 << 16, MEM_DECOMMIT), 0);
        assert_eq!(committed_in(p as usize), 1 << 16);
        assert_ne!(VirtualFree(p, 0, MEM_RELEASE), 0);
        assert_eq!(committed_in(p as usize), 0);
    }
}
