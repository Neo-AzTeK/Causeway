//! Copies between our memory and the title's that fail instead of faulting.
//!
//! Title memory may be unmapped, remapped or protected by the title's other
//! threads while we copy it, so copies went through the kernel
//! (`ReadProcessMemory`), which reports a page it cannot read or write
//! instead of faulting. It locks the pages it copies, which made refresh
//! copies run at a fraction of memory speed on the submitting thread.
//!
//! [`copy`] is one `rep movsb`; [`put_changed`] stores only the dwords
//! that differ (copy-back into memory the title's threads write too). A
//! fault inside either is sent by the handler of
//! [`crate::watch`] (the first in the process) to the copy's failing exit
//! before anything else, taking no lock: the copy fails where the kernel's
//! would (pages loads left without bytes, guarded or unmapped pages), and
//! the callers' fallbacks stay as they are. `VICTORY_SAFE_COPY=0`: through
//! the kernel, as before.
//!
//! After trustno1-coder/VIctory-NVIDIA `7fa0128` (GPL-3.0, as this project),
//! which also sends some faults on to its guard handling first.

use std::sync::OnceLock;

std::arch::global_asm!(
    ".globl victory_safe_copy",
    ".globl victory_safe_copy_at",
    ".globl victory_safe_copy_after",
    ".globl victory_safe_copy_failed",
    // rcx destination, rdx source, r8 bytes; eax: whether all were copied.
    // A leaf that leaves the stack alone (the two registers it must give
    // back are kept in volatile ones), so a stack walk through it works.
    "victory_safe_copy:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "victory_safe_copy_at:",
    "rep movsb",
    "victory_safe_copy_after:",
    "mov eax, 1",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    "victory_safe_copy_failed:",
    "xor eax, eax",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    ".globl victory_safe_put",
    ".globl victory_safe_put_at",
    ".globl victory_safe_put_after",
    ".globl victory_safe_put_failed",
    // AVX2. rcx destination, rdx what was there, r8 what is to be there, r9
    // blocks of eight dwords: stores the dwords in which the two differ,
    // and no other byte. eax: whether all could be stored.
    "victory_safe_put:",
    "test r9, r9",
    "jz 4f",
    "vpcmpeqd ymm3, ymm3, ymm3",
    "2:",
    "vmovdqu ymm1, ymmword ptr [r8]",
    "vpcmpeqd ymm2, ymm1, ymmword ptr [rdx]",
    "vmovmskps eax, ymm2",
    "cmp eax, 255",
    "je 3f",
    "vpxor ymm2, ymm2, ymm3",
    "victory_safe_put_at:",
    "vpmaskmovd ymmword ptr [rcx], ymm2, ymm1",
    "victory_safe_put_after:",
    "nop",
    "3:",
    "add rcx, 32",
    "add rdx, 32",
    "add r8, 32",
    "dec r9",
    "jnz 2b",
    "vzeroupper",
    "4:",
    "mov eax, 1",
    "ret",
    "victory_safe_put_failed:",
    "vzeroupper",
    "xor eax, eax",
    "ret",
);

unsafe extern "system" {
    fn victory_safe_copy(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn victory_safe_copy_at();
    fn victory_safe_copy_after();
    fn victory_safe_copy_failed();
    fn victory_safe_put(dst: *mut u8, was: *const u8, now: *const u8, blocks: usize) -> u32;
    fn victory_safe_put_at();
    fn victory_safe_put_after();
    fn victory_safe_put_failed();
}

/// Puts `now` at `dst` where it differs from `was`, whole dwords (as `dst`
/// is aligned) and not a byte beside them: other threads may be writing
/// those. At the ends, single bytes of a dword only partly in the stretch.
/// False if a page could not be written; then some may have been.
///
/// # Safety
/// As [`copy`]'s.
pub(crate) unsafe fn put_changed(dst: *mut u8, was: &[u8], now: &[u8]) -> bool {
    // SAFETY: the caller's.
    unsafe { put_changed_by(dst, was, now, avx2()) }
}

/// Whether the processor has AVX2 (the 32-byte put); without it, dword by
/// dword.
fn avx2() -> bool {
    static AVX2: OnceLock<bool> = OnceLock::new();
    *AVX2.get_or_init(|| std::arch::is_x86_feature_detected!("avx2"))
}

unsafe fn put_changed_by(dst: *mut u8, was: &[u8], now: &[u8], wide: bool) -> bool {
    assert_eq!(was.len(), now.len());
    let n = now.len();
    let head = (dst.addr().wrapping_neg() & 3).min(n);
    let blocks = if wide { (n - head) / 32 } else { 0 };
    let tail = head + blocks * 32;
    let mut all = true;
    if blocks > 0 {
        // SAFETY: the two slices hold the blocks; the destination's faults
        // leave through the failing exit.
        all &= unsafe { victory_safe_put(dst.add(head), was[head..].as_ptr(), now[head..].as_ptr(), blocks) != 0 };
    }
    let single = |from: usize, to: usize| {
        let mut all = true;
        let mut i = from;
        while i < to {
            // A whole aligned dword, or the bytes there are of one.
            let len = (4 - (dst.addr() + i) % 4).min(to - i);
            if was[i..i + len] != now[i..i + len] {
                // SAFETY: inside the stretch.
                all &= unsafe { copy(dst.add(i), now[i..].as_ptr(), len) };
            }
            i += len;
        }
        all
    };
    all &= single(0, head);
    all &= single(tail, n);
    all
}

/// Whether copies are made here and not by the kernel.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_SAFE_COPY").is_none_or(|v| v != "0");
        if on {
            crate::watch::install();
        }
        on
    })
}

/// Copies `len` bytes. False if a page of the source cannot be read or one
/// of the destination cannot be written; then some of the bytes may have
/// been copied.
///
/// # Safety
/// Of the two ranges, what is not title memory must be valid, and no Rust
/// reference may cover the destination. [`on`] must have been asked.
pub(crate) unsafe fn copy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    // SAFETY: a fault on either side leaves through the failing exit
    // ([`failing_exit`]); the rest is the caller's.
    unsafe { victory_safe_copy(dst, src, len) != 0 }
}

/// For the fault handler: where a fault at instruction `at` is to go on, if
/// it is [`copy`]'s or [`put_changed`]'s.
pub(crate) fn failing_exit(at: usize) -> Option<usize> {
    let (from, to) = (victory_safe_copy_at as *const () as usize, victory_safe_copy_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_safe_copy_failed as *const () as usize);
    }
    let (from, to) = (victory_safe_put_at as *const () as usize, victory_safe_put_after as *const () as usize);
    (from..to).contains(&at).then_some(victory_safe_put_failed as *const () as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
        VirtualFree, VirtualProtect,
    };

    /// Pages of their own (not the C heap: see the crate's notes on tests).
    struct Pages(*mut u8, usize);

    impl Pages {
        fn new(len: usize) -> Pages {
            // SAFETY: plain allocation.
            let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
            assert!(!at.is_null());
            Pages(at.cast(), len)
        }
        fn fill(&self) {
            for i in 0..self.1 {
                // SAFETY: inside the allocation.
                unsafe { self.0.add(i).write((i * 31 + 7) as u8) };
            }
        }
    }

    impl Drop for Pages {
        fn drop(&mut self) {
            // SAFETY: our allocation.
            unsafe { VirtualFree(self.0.cast(), 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn copies_every_length_and_alignment() {
        assert!(on());
        let (a, b) = (Pages::new(1 << 16), Pages::new(1 << 16));
        a.fill();
        for len in [0usize, 1, 3, 4, 8, 31, 64, 255, 4095, 4096, 4097, 60_000] {
            for (da, sa) in [(0usize, 0usize), (1, 0), (0, 3), (5, 2)] {
                // SAFETY: inside the two allocations.
                unsafe {
                    std::ptr::write_bytes(b.0, 0xEE, b.1);
                    assert!(copy(b.0.add(da), a.0.add(sa), len));
                    let (to, from) = (std::slice::from_raw_parts(b.0, b.1), std::slice::from_raw_parts(a.0, a.1));
                    assert_eq!(to[da..da + len], from[sa..sa + len]);
                    assert!(to[..da].iter().chain(&to[da + len..]).all(|&x| x == 0xEE));
                }
            }
        }
    }

    /// The dwords that changed are stored, and no byte of any other, at
    /// every alignment and length, with AVX2 (where there is) and without;
    /// a page that is not there fails.
    #[test]
    fn only_changed_dwords_are_put() {
        assert!(on());
        for wide in [false, avx2()] {
            let pages = Pages::new(3 << 12);
            for at in [0usize, 1, 2, 3, 4, 13, 4090] {
                for len in [0usize, 1, 3, 4, 5, 31, 32, 33, 64, 100, 1000, 4096] {
                    let was: Vec<u8> = (0..len).map(|i| (i * 13 + 1) as u8).collect();
                    for step in [1usize, 5, 17, 64, 10_000] {
                        let mut now = was.clone();
                        for i in (0..len).step_by(step) {
                            now[i] ^= 0x5A;
                        }
                        // Other threads changed everything meanwhile.
                        // SAFETY: inside the allocation.
                        unsafe {
                            std::ptr::write_bytes(pages.0, 0xC3, pages.1);
                            assert!(put_changed_by(pages.0.add(at), &was, &now, wide));
                            let there = std::slice::from_raw_parts(pages.0, pages.1);
                            let base = pages.0.addr();
                            let dwords: std::collections::HashSet<usize> =
                                (0..len).filter(|&i| now[i] != was[i]).map(|i| (base + at + i) / 4).collect();
                            for (k, &byte) in there.iter().enumerate().take(at + len + 64) {
                                let changed = (at..at + len).contains(&k) && dwords.contains(&((base + k) / 4));
                                let expect = if changed { now[k - at] } else { 0xC3 };
                                assert_eq!(byte, expect, "wide {wide} at {at} len {len} step {step} byte {k}");
                            }
                        }
                    }
                }
            }
            // SAFETY: pages of our allocation.
            unsafe {
                VirtualFree(pages.0.add(4096).cast(), 4096, MEM_DECOMMIT);
                let (was, now) = (vec![0u8; 8192], vec![1u8; 8192]);
                assert!(!put_changed_by(pages.0, &was, &now, wide));
                // Nothing differs on the page that is not there: nothing fails.
                let mut now = was.clone();
                now[0] = 1;
                assert!(put_changed_by(pages.0, &was, &now, wide));
            }
        }
    }

    /// Missing, forbidden and read-only pages: the copy fails, at any byte,
    /// and the process goes on.
    #[test]
    fn faults_are_failures() {
        assert!(on());
        let (a, b) = (Pages::new(3 << 12), Pages::new(3 << 12));
        a.fill();
        let mut old = 0;
        // SAFETY: pages of our allocations.
        unsafe {
            assert!(copy(b.0, a.0, b.1));
            VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_NOACCESS, &mut old);
            assert!(!copy(b.0, a.0, b.1));
            assert!(copy(b.0, a.0, 4096));
            assert!(!copy(b.0, a.0.add(8191), 1));
            assert!(copy(b.0, a.0.add(8192), 4096));
            VirtualProtect(a.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);
            VirtualFree(a.0.add(8192).cast(), 4096, MEM_DECOMMIT);
            assert!(!copy(b.0, a.0, b.1));
            VirtualProtect(b.0.add(4096).cast(), 4096, PAGE_READONLY, &mut old);
            assert!(!copy(b.0, a.0, 8192));
            assert!(!copy(std::ptr::without_provenance_mut(0x10), a.0, 4));
            assert!(!copy(b.0, std::ptr::without_provenance(usize::MAX - 7), 4));
            VirtualProtect(b.0.add(4096).cast(), 4096, PAGE_READWRITE, &mut old);
        }
    }
}
