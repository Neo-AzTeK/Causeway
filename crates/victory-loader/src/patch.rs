//! Changes to a mapped image before any of its code runs: a run of bytes
//! replaced only where the bytes there are the ones expected.

/// What became of one change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patched {
    Done,
    /// The image holds other bytes there (another build): left alone.
    Differs,
    Failed(&'static str),
}

/// Whether `expected` is at `at` in the image of `size` bytes at `base`.
///
/// # Safety
/// The image is mapped.
pub unsafe fn matches(base: usize, size: usize, at: usize, expected: &[u8]) -> Patched {
    if at.checked_add(expected.len()).is_none_or(|end| end > size) {
        return Patched::Failed("outside the image");
    }
    // SAFETY: inside the mapped image (checked above).
    let there = unsafe { std::slice::from_raw_parts((base + at) as *const u8, expected.len()) };
    if there == expected { Patched::Done } else { Patched::Differs }
}

/// Writes `code` at `at` if `expected` (at least as long) is there.
///
/// # Safety
/// The image stays mapped and none of its code runs yet.
#[cfg(windows)]
pub unsafe fn write(base: usize, size: usize, at: usize, expected: &[u8], code: &[u8]) -> Patched {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if code.len() > expected.len() {
        return Patched::Failed("replacement longer than the bytes compared");
    }
    // SAFETY: the caller's promise.
    let found = unsafe { matches(base, size, at, expected) };
    if found != Patched::Done {
        return found;
    }
    let to = base + at;
    let mut old = 0;
    // SAFETY: inside the image (checked); made writable for this and put
    // back; none of it runs yet.
    unsafe {
        if VirtualProtect(to as *const _, code.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Patched::Failed("Windows would not make it writable");
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), to as *mut u8, code.len());
        VirtualProtect(to as *const _, code.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), to as *const _, code.len());
    }
    Patched::Done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_expected_bytes_inside_the_image_match() {
        let image = [1u8, 2, 3, 4];
        let base = image.as_ptr() as usize;
        // SAFETY: `image` is live for these calls.
        unsafe {
            assert_eq!(matches(base, 4, 1, &[2, 3]), Patched::Done);
            assert_eq!(matches(base, 4, 1, &[2, 4]), Patched::Differs);
            assert_eq!(matches(base, 4, 3, &[4, 5]), Patched::Failed("outside the image"));
        }
    }
}
