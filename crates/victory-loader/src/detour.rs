//! Small hooks in the title's code, for the announcements it makes to us
//! (`victory_gpu::announce`): a function entry turned into a jump to a thunk,
//! or a `call rel32` redirected to one. Written for Causeway after
//! larp-amd a02f916 (`crates/larp-loader/src/callhook.rs`, itself from
//! Darner, GPL-3.0); the thunk bytes follow the Win64 calling convention, so
//! they look alike by necessity.
//!
//! The thunk lives on a page within `rel32` reach of the image. It saves
//! the volatile general registers, the flags and `xmm0`-`xmm5`, calls a
//! routine of ours with a pointer to the saved registers ([`Regs`]),
//! restores all of it, runs the instructions the jump replaced and
//! continues in the original code: the title sees the registers, flags and
//! stack it would see without the hook. The routine runs on an aligned
//! stack with its shadow space, and may change [`Regs::ret`] to a stub from
//! [`after_stub`], which calls a second routine with the function's `rax`
//! when it returns.
//!
//! Every write checks the bytes it replaces first and refuses (changing
//! nothing) if they differ: the per-build offsets and prologues live in
//! `victory-game`'s hooks, and a wrong build must not be patched.

use std::sync::Mutex;

use anyhow::{Result, bail};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// The volatile general registers as the thunk saved them, lowest address
/// first (the order they were pushed in, reversed). `ret` is the return
/// address of the hooked call, writable.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Regs {
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rax: u64,
    pub flags: u64,
    pub ret: u64,
}

/// Our routine run before the hooked code.
pub type Before = unsafe extern "C" fn(*mut Regs);
/// Our routine run when a function whose return was taken ([`after_stub`])
/// returns: its `rax`, and the slot to put the real return address in.
pub type After = unsafe extern "C" fn(u64, *mut u64);

/// Bytes of stack the thunk reserves: 32 of shadow space, 6 xmm registers
/// of 16, and 8 to align the stack.
const FRAME: u32 = 0x88;

/// Whether `code` (at address `site`) is `call target`.
pub fn is_call_to(code: &[u8], site: usize, target: usize) -> bool {
    match code {
        [0xE8, a, b, c, d, ..] => {
            let rel = i64::from(i32::from_le_bytes([*a, *b, *c, *d]));
            (site as i64 + 5 + rel) as usize == target
        }
        _ => false,
    }
}

/// `mov rax, imm64; call rax`.
fn call_absolute(code: &mut Vec<u8>, to: usize) {
    code.extend([0x48, 0xB8]);
    code.extend((to as u64).to_le_bytes());
    code.extend([0xFF, 0xD0]);
}

/// The thunk: save, call `before`, restore, run `replaced`, jump to
/// `resume`. Position independent.
fn before_thunk(before: usize, replaced: &[u8], resume: usize) -> Vec<u8> {
    let mut c = Vec::new();
    // pushfq; push rax, rcx, rdx; push r8-r11.
    c.extend([0x9C, 0x50, 0x51, 0x52]);
    c.extend([0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53]);
    c.extend([0x48, 0x81, 0xEC]);
    c.extend(FRAME.to_le_bytes()); // sub rsp, FRAME
    for x in 0..6u8 {
        // movdqu [rsp + 0x20 + 16 x], xmm x
        c.extend([0xF3, 0x0F, 0x7F, 0x44 | (x << 3), 0x24, 0x20 + 0x10 * x]);
    }
    // lea rcx, [rsp + FRAME]: the saved registers.
    c.extend([0x48, 0x8D, 0x8C, 0x24]);
    c.extend(FRAME.to_le_bytes());
    call_absolute(&mut c, before);
    for x in 0..6u8 {
        c.extend([0xF3, 0x0F, 0x6F, 0x44 | (x << 3), 0x24, 0x20 + 0x10 * x]);
    }
    c.extend([0x48, 0x81, 0xC4]);
    c.extend(FRAME.to_le_bytes()); // add rsp, FRAME
    c.extend([0x41, 0x5B, 0x41, 0x5A, 0x41, 0x59, 0x41, 0x58]); // pop r11-r8
    c.extend([0x5A, 0x59, 0x58, 0x9D]); // pop rdx, rcx, rax; popfq
    c.extend(replaced);
    c.extend([0xFF, 0x25, 0, 0, 0, 0]); // jmp [rip + 0]
    c.extend((resume as u64).to_le_bytes());
    c
}

/// What a function whose return was taken returns to: calls `after` with
/// its `rax` and a slot for the real return address, then returns there
/// with `rax` and `xmm0` as the function left them.
fn after_code(after: usize) -> Vec<u8> {
    // sub rsp, 8; push rax; sub rsp, 0x30: 8 + 8 + 48 keeps the alignment.
    let mut c = vec![0x48, 0x83, 0xEC, 0x08, 0x50, 0x48, 0x83, 0xEC, 0x30];
    c.extend([0xF3, 0x0F, 0x7F, 0x44, 0x24, 0x20]); // movdqu [rsp+0x20], xmm0
    c.extend([0x48, 0x89, 0xC1]); // mov rcx, rax
    c.extend([0x48, 0x8D, 0x54, 0x24, 0x38]); // lea rdx, [rsp+0x38]: the 8 pad bytes
    call_absolute(&mut c, after);
    c.extend([0xF3, 0x0F, 0x6F, 0x44, 0x24, 0x20]); // movdqu xmm0, [rsp+0x20]
    c.extend([0x48, 0x83, 0xC4, 0x30, 0x58, 0xC3]); // add rsp, 0x30; pop rax; ret
    c
}

/// Our code on a fresh page within reach of `near_to`, made executable.
fn place(near_to: usize, code: &[u8]) -> Result<usize> {
    if code.len() > 4096 {
        bail!("hook thunk too large");
    }
    let page = crate::tls::near(near_to, 0)?;
    // SAFETY: a fresh writable page of ours, 4096 bytes.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len()) };
    let mut old = 0;
    // SAFETY: our page.
    if unsafe { VirtualProtect(page.cast(), 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!("VirtualProtect(hook thunk): {}", std::io::Error::last_os_error());
    }
    Ok(page as usize)
}

/// Writes `bytes` over the code at `at`.
///
/// # Safety
/// `at..at + bytes.len()` is mapped code no thread is running.
unsafe fn write_code(at: usize, bytes: &[u8]) -> Result<()> {
    let mut old = 0;
    // SAFETY: the caller's range.
    if unsafe { VirtualProtect(at as _, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        bail!("VirtualProtect(code): {}", std::io::Error::last_os_error());
    }
    // SAFETY: writable now; the caller promises nothing runs it.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        VirtualProtect(at as _, bytes.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as _, bytes.len());
    }
    Ok(())
}

fn rel32(from_end: usize, to: usize) -> Result<[u8; 4]> {
    match i32::try_from(to as i64 - from_end as i64) {
        Ok(r) => Ok(r.to_le_bytes()),
        Err(_) => bail!("hook thunk out of rel32 reach"),
    }
}

/// Redirects the `call target` at `site` to a thunk that runs `before`,
/// then `target`. Refuses unless the 5 bytes there are that call.
///
/// # Safety
/// `site` is mapped title code that no thread runs yet.
pub unsafe fn redirect_call(site: usize, target: usize, before: Before) -> Result<()> {
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(site as *const u8, 5) };
    if !is_call_to(found, site, target) {
        bail!("bytes at {site:#x} are {found:02x?}, not a call to {target:#x}");
    }
    let thunk = place(site, &before_thunk(before as usize, &[], target))?;
    let mut call = vec![0xE8];
    call.extend(rel32(site + 5, thunk)?);
    // SAFETY: the caller's promise.
    unsafe { write_code(site, &call) }
}

/// Turns the function entry at `entry`, whose first bytes must be
/// `prologue` (whole instructions, position independent, 5 bytes or more),
/// into a jump to a thunk that runs `before`, then the prologue, then the
/// function from `entry + prologue.len()`. Refuses if the bytes differ.
///
/// # Safety
/// `entry` is mapped title code that no thread runs yet, and no code jumps
/// into the middle of the prologue.
pub unsafe fn hook_entry(entry: usize, prologue: &[u8], before: Before) -> Result<()> {
    if prologue.len() < 5 {
        bail!("a prologue of {} bytes has no room for a jump", prologue.len());
    }
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(entry as *const u8, prologue.len()) };
    if found != prologue {
        bail!("bytes at {entry:#x} are {found:02x?}, expected {prologue:02x?}");
    }
    let thunk = place(
        entry,
        &before_thunk(before as usize, prologue, entry + prologue.len()),
    )?;
    let mut jump = vec![0xE9];
    jump.extend(rel32(entry + 5, thunk)?);
    jump.resize(prologue.len(), 0x90);
    // SAFETY: the caller's promise.
    unsafe { write_code(entry, &jump) }
}

/// Replaces the function at `entry` by `ours` (same signature), whose first
/// bytes must be `prologue`: whole instructions, position independent
/// except for the RIP-relative operands whose 32-bit displacements sit at
/// the offsets `rip_relative` of the prologue, five bytes or more, no
/// branch in it and none into it. Returns the address of the function as it
/// was (a copy of the prologue with those displacements adjusted, then a
/// jump to the rest), to call from `ours`. Refuses (changing nothing) if
/// the bytes differ or a displacement cannot reach its target from the copy.
///
/// # Safety
/// `entry` is mapped title code that no thread runs yet, and `ours` lives
/// as long as the process.
pub unsafe fn hook_replace(
    entry: usize,
    prologue: &[u8],
    rip_relative: &[usize],
    ours: usize,
) -> Result<usize> {
    let len = prologue.len();
    if len < 5 {
        bail!("a prologue of {len} bytes has no room for a jump");
    }
    if let Some(at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        bail!("a displacement at offset {at} is outside the {len} byte prologue");
    }
    // SAFETY: the caller's mapped code.
    let found = unsafe { std::slice::from_raw_parts(entry as *const u8, len) };
    if found != prologue {
        bail!("bytes at {entry:#x} are {found:02x?}, expected {prologue:02x?}");
    }
    // The page holds a relay to `ours` (a jump the entry's rel32 reaches)
    // and then the copy of the prologue.
    const RELAY: usize = 14;
    let mut code = vec![0xFF, 0x25, 0, 0, 0, 0]; // jmp [rip + 0]
    code.extend((ours as u64).to_le_bytes());
    debug_assert_eq!(code.len(), RELAY);
    code.extend(prologue);
    let page = crate::tls::near(entry, 0)? as usize;
    let copy = page + RELAY;
    for &at in rip_relative {
        let field = RELAY + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (entry + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| anyhow::anyhow!("operand at {aimed:#x} out of reach of the copy"))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend([0xFF, 0x25, 0, 0, 0, 0]); // jmp [rip + 0]
    code.extend(((entry + len) as u64).to_le_bytes());
    // SAFETY: a fresh writable page of ours.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len()) };
    let mut old = 0;
    // SAFETY: our page.
    if unsafe { VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!("VirtualProtect(hook page): {}", std::io::Error::last_os_error());
    }
    let mut jump = vec![0xE9];
    jump.extend(rel32(entry + 5, page)?);
    jump.resize(len, 0x90);
    // SAFETY: the caller's promise.
    unsafe { write_code(entry, &jump) }?;
    Ok(copy)
}

/// The stub that calls `after` on a taken return (see the module); one per
/// routine, made once.
pub fn after_stub(after: After) -> Result<usize> {
    static MADE: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, stub)) = made.iter().find(|m| m.0 == after as usize) {
        return Ok(stub);
    }
    // Any page does: the stub is reached by a return, not a rel32.
    let stub = place(after as usize, &after_code(after as usize))?;
    made.push((after as usize, stub));
    Ok(stub)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEEN: Mutex<Vec<Regs>> = Mutex::new(Vec::new());
    static ENTRY_SEEN: Mutex<Vec<Regs>> = Mutex::new(Vec::new());
    static RETURNED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
    static STUB: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static RETURNS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    extern "C" fn target(a: u64, b: u64, c: u64, d: u64) -> u64 {
        a * 1000 + b * 100 + c * 10 + d
    }

    unsafe extern "C" fn record(regs: *mut Regs) {
        // SAFETY: the thunk's saved registers.
        SEEN.lock().unwrap().push(unsafe { *regs });
    }

    unsafe extern "C" fn take_return(regs: *mut Regs) {
        // SAFETY: the thunk's saved registers.
        let r = unsafe { &mut *regs };
        ENTRY_SEEN.lock().unwrap().push(*r);
        RETURNS.with(|s| s.borrow_mut().push(r.ret));
        r.ret = STUB.load(Ordering::Relaxed) as u64;
    }

    unsafe extern "C" fn returned(rax: u64, slot: *mut u64) {
        let ret = RETURNS.with(|s| s.borrow_mut().pop()).expect("a taken return");
        RETURNED.lock().unwrap().push((rax, ret));
        // SAFETY: the stub's slot.
        unsafe { *slot = ret };
    }

    /// An executable page of ours near `near_to` holding `code`.
    fn code_page(near_to: usize, code: &[u8]) -> usize {
        place(near_to, code).unwrap()
    }

    #[test]
    fn a_call_is_recognised_by_its_bytes() {
        let (site, target) = (0x1_4000_1000usize, 0x1_4000_1040usize);
        let mut code = vec![0xE8];
        code.extend(((target - site - 5) as i32).to_le_bytes());
        assert!(is_call_to(&code, site, target));
        assert!(!is_call_to(&code, site, target + 1));
        assert!(!is_call_to(&code[..4], site, target));
        code[0] = 0xE9;
        assert!(!is_call_to(&code, site, target));
    }

    #[test]
    fn a_redirected_call_runs_the_routine_then_the_target() {
        let t = target as *const () as usize;
        // sub rsp,0x28; call target; add rsp,0x28; ret. The call's operand
        // needs the page's address, so the page is made first.
        let probe = crate::tls::near(t, 0).unwrap() as usize;
        let mut code = vec![0x48, 0x83, 0xEC, 0x28, 0xE8, 0, 0, 0, 0, 0x48, 0x83, 0xC4, 0x28, 0xC3];
        code[5..9].copy_from_slice(&rel32(probe + 9, t).unwrap());
        // SAFETY: our fresh page.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), probe as *mut u8, code.len()) };
        let mut old = 0;
        // SAFETY: our page.
        unsafe { VirtualProtect(probe as _, 4096, PAGE_EXECUTE_READ, &mut old) };
        let site = probe + 4;
        // SAFETY: our page holding a four-argument Win64 routine.
        let f: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(probe) };
        // A wrong target is refused and changes nothing.
        // SAFETY: our page, not running.
        assert!(unsafe { redirect_call(site, t + 1, record) }.is_err());
        // SAFETY: our page, not running.
        unsafe { redirect_call(site, t, record) }.unwrap();
        SEEN.lock().unwrap().clear();
        assert_eq!(f(1, 2, 3, 4), 1234);
        assert_eq!(f(5, 6, 7, 8), 5678);
        let seen = SEEN.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!((seen[0].rcx, seen[0].rdx, seen[0].r8, seen[0].r9), (1, 2, 3, 4));
        assert_eq!(seen[0].ret as usize, site + 5);
        assert_eq!((seen[1].rcx, seen[1].r9), (5, 8));
    }

    #[test]
    fn an_entry_hook_sees_the_arguments_and_the_return() {
        // push rsi; push rdi; push rbx; sub rsp,0x20 | lea rax,[rcx+rdx] |
        // add rsp,0x20; pop rbx; pop rdi; pop rsi; ret
        let prologue = [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];
        let mut code = prologue.to_vec();
        code.extend([0x48, 0x8D, 0x04, 0x11, 0x48, 0x83, 0xC4, 0x20, 0x5B, 0x5F, 0x5E, 0xC3]);
        let entry = code_page(record as *const () as usize, &code);
        STUB.store(after_stub(returned).unwrap(), Ordering::Relaxed);
        let wrong = [0x55, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20];
        // SAFETY: our page, not running.
        assert!(unsafe { hook_entry(entry, &wrong, take_return) }.is_err());
        // SAFETY: refused, so the bytes are as they were.
        assert_eq!(unsafe { std::slice::from_raw_parts(entry as *const u8, 7) }, &prologue);
        // SAFETY: our page, not running.
        unsafe { hook_entry(entry, &prologue, take_return) }.unwrap();
        // SAFETY: our page holding a two-argument Win64 routine.
        let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(entry) };
        ENTRY_SEEN.lock().unwrap().clear();
        RETURNED.lock().unwrap().clear();
        assert_eq!(f(40, 2), 42);
        assert_eq!(f(7, 8), 15);
        let seen = ENTRY_SEEN.lock().unwrap().clone();
        assert_eq!((seen[0].rcx, seen[0].rdx), (40, 2));
        let back = RETURNED.lock().unwrap().clone();
        assert_eq!(back.iter().map(|b| b.0).collect::<Vec<_>>(), [42, 15]);
        assert_eq!(back[0].1, seen[0].ret);
    }

    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn replacement(x: u64) -> u64 {
        let original: extern "C" fn(u64) -> u64 =
            // SAFETY: the trampoline `hook_replace` returned.
            unsafe { std::mem::transmute(ORIGINAL.load(Ordering::Relaxed)) };
        original(x) + 1000
    }

    #[test]
    fn a_replaced_function_reaches_its_rip_relative_operand_through_the_copy() {
        // movzx eax, byte [rip + 25]; ret; padding; the byte at 32.
        let prologue = [0x0F, 0xB6, 0x05, 25, 0, 0, 0];
        let mut code = prologue.to_vec();
        code.push(0xC3);
        code.resize(32, 0xCC);
        code.push(7);
        let entry = code_page(replacement as *const () as usize, &code);
        // SAFETY: our page holding a Win64 routine.
        let f: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(entry) };
        assert_eq!(f(0), 7);
        // Wrong displacement offsets and wrong bytes are refused.
        // SAFETY: our page, not running.
        assert!(unsafe { hook_replace(entry, &prologue, &[4], replacement as *const () as usize) }.is_err());
        let wrong = [0x0F, 0xB6, 0x05, 26, 0, 0, 0];
        // SAFETY: as above.
        assert!(unsafe { hook_replace(entry, &wrong, &[3], replacement as *const () as usize) }.is_err());
        assert_eq!(f(0), 7, "refused: unchanged");
        // SAFETY: as above.
        let original = unsafe { hook_replace(entry, &prologue, &[3], replacement as *const () as usize) }.unwrap();
        ORIGINAL.store(original, Ordering::Relaxed);
        assert_eq!(f(0), 1007, "ours ran, and the original read its byte");
        assert_eq!(f(5), 1007);
    }
}
