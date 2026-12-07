//! The native Vulkan context's locks, on Wine's `WaitOnAddress` or on Win32
//! critical sections (`VICTORY_LOCKS=cs`).
//!
//! The frame loop's stall (`docs/TODO/frame-loop-stall.md`) parked its
//! waiters in `WaitOnAddress` (`RtlWaitOnAddress` → `ZwWaitForAlertByThreadId`)
//! on these mutexes with no holder in any dump — the shape of waits whose
//! wakes are lost (WineHQ bug 50448's family), not of a held lock. Rust's
//! `std::sync::Mutex` waits that way on Windows. A Win32 critical section's
//! contended wait is a different mechanism — `RtlpWaitForCriticalSection`
//! waits on a server semaphore — so taking these locks on critical sections
//! leaves the suspected path entirely. `VICTORY_LOCKS=cs` switches every
//! [`NativeMutex`] of the Vulkan context to it for an A/B run; the default
//! keeps the std mutex, and a lock never mixes the two: the mode is read
//! once per process (the first lock), and every waiter takes the same one.
//!
//! shortcut: unlike the std mutex, a critical section is recursive — a path
//! that locks the same mutex twice on one thread would deadlock on the std
//! side and proceed on the cs side. No such path exists today (the std side
//! would hang every run at once); the difference only ever removes a deadlock.

use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};

/// The x64 `CRITICAL_SECTION` Wine lays out like Windows (6 members, 40
/// bytes); padded for alignment margin. Initialized by name in `new`.
#[repr(C, align(8))]
struct CriticalSection {
    bytes: [u8; 48],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn InitializeCriticalSection(cs: *mut std::ffi::c_void);
    fn EnterCriticalSection(cs: *mut std::ffi::c_void);
    fn LeaveCriticalSection(cs: *mut std::ffi::c_void);
    fn DeleteCriticalSection(cs: *mut std::ffi::c_void);
}

/// Whether this process's [`NativeMutex`]es wait on critical sections.
fn cs_mode() -> bool {
    static CS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CS.get_or_init(|| std::env::var("VICTORY_LOCKS").ok().as_deref() == Some("cs"))
}

/// The Vulkan context's mutex: [`std::sync::Mutex`] waits by default,
/// `VICTORY_LOCKS=cs` waits on a Win32 critical section instead.
pub(crate) struct NativeMutex<T> {
    data: UnsafeCell<T>,
    /// The critical section, initialized in `new` and used only in cs mode.
    cs: UnsafeCell<CriticalSection>,
    /// The std mutex held across the data in the default mode.
    std: std::sync::Mutex<()>,
}

// SAFETY: `data` is only reached while the lock is held (either primitive
// gives exclusive access), so `T: Send` carries over like on `std::sync::Mutex`.
unsafe impl<T: Send> Send for NativeMutex<T> {}
// SAFETY: as for `Send`: `data` is only reached under the lock.
unsafe impl<T: Send> Sync for NativeMutex<T> {}

impl<T> NativeMutex<T> {
    /// Makes the lock around `value`.
    pub(crate) fn new(value: T) -> Self {
        let cs = UnsafeCell::new(CriticalSection { bytes: [0; 48] });
        // SAFETY: `cs` is a valid, aligned `CRITICAL_SECTION` slot.
        unsafe { InitializeCriticalSection(cs.get().cast()) };
        Self { data: UnsafeCell::new(value), cs, std: std::sync::Mutex::new(()) }
    }

    /// Locks, blocking like `std::sync::Mutex::lock` but without poisoning:
    /// the guard is always handed out (the callers used
    /// `unwrap_or_else(|e| e.into_inner())` anyway).
    pub(crate) fn lock(&self) -> NativeGuard<'_, T> {
        if cs_mode() {
            // SAFETY: `cs` was initialized in `new` and not yet deleted.
            unsafe { EnterCriticalSection(self.cs.get().cast()) };
            NativeGuard { mutex: self, std: None }
        } else {
            NativeGuard {
                mutex: self,
                std: Some(self.std.lock().unwrap_or_else(|e| e.into_inner())),
            }
        }
    }
}

impl<T> Drop for NativeMutex<T> {
    fn drop(&mut self) {
        // SAFETY: `cs` was initialized in `new` and this is the last hand at it.
        unsafe { DeleteCriticalSection(self.cs.get().cast()) };
    }
}

/// The [`NativeMutex`] guard: exclusive `Deref`/`DerefMut` to the data.
pub(crate) struct NativeGuard<'a, T> {
    mutex: &'a NativeMutex<T>,
    /// Held while the default mode's lock is taken; `None` in cs mode.
    std: Option<std::sync::MutexGuard<'a, ()>>,
}

impl<T> Deref for NativeGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the lock is held for the guard's lifetime.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> DerefMut for NativeGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the lock is held for the guard's lifetime, and `&mut self`
        // makes this the only hand at the data.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Drop for NativeGuard<'_, T> {
    fn drop(&mut self) {
        match self.std.take() {
            // Dropping the std guard releases it.
            Some(_) => {}
            // SAFETY: `EnterCriticalSection` paired with this leave; `cs`
            // outlives the guard (the mutex borrows it).
            None => unsafe { LeaveCriticalSection(self.mutex.cs.get().cast()) },
        }
    }
}
