//! Fences: a 64-bit value and the events waiting for it. Only signal calls
//! move one: the title's, and the queue's, which signals at once because its
//! submissions are waited for, or once the one left running is complete
//! (`VICTORY_ASYNC`, `Host::defer_signal`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::object::{self, E_NOTIMPL, FENCE, HRESULT, Iid, Object, S_OK, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

pub(crate) const FENCE_IIDS: [Iid; 5] = [
    guid(
        0x0a753dcf,
        0xc4d8,
        0x4b91,
        [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76],
    ),
    // ID3D12Fence1.
    guid(
        0x433685fe,
        0xe22b,
        0x4ca0,
        [0xa8, 0xdb, 0xb5, 0xb4, 0xf4, 0xdd, 0x0e, 0x4a],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Fence {
    object: Object,
    /// Titles also read it straight from memory, at the fence's GPU
    /// address.
    value: AtomicU64,
    flags: u32,
    /// Events to set once the value reaches theirs (handles as integers),
    /// and since when.
    waiters: Mutex<Vec<(u64, usize, std::time::Instant)>>,
}

fn fence<'a>(this: This) -> &'a Fence {
    // SAFETY: called from fence methods only.
    unsafe { &*this.cast::<Fence>() }
}

pub(crate) extern "system" fn create(
    _: This,
    initial: u64,
    flags: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::debug!(initial, flags, "fence");
    let fence = Box::new(Fence {
        object: Object::new(&FUNCTIONS),
        value: AtomicU64::new(initial),
        flags,
        waiters: Mutex::new(Vec::new()),
    });
    object::hand_out(FENCE, fence, iid, &FENCE_IIDS, out)
}

fn set_event(event: usize) {
    #[cfg(windows)]
    // SAFETY: the title passed an event handle.
    unsafe {
        windows_sys::Win32::System::Threading::SetEvent(event as *mut c_void)
    };
    #[cfg(not(windows))]
    let _ = event;
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        FENCE,
        iid,
        object::is(iid, &FENCE_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Fence>(this)
}
extern "system" fn completed(this: This) -> u64 {
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::FenceReads, 1);
    fence(this).value.load(Ordering::Acquire)
}
/// The fence's value now.
#[cfg(feature = "diagnostics")]
pub(crate) fn value(this: This) -> u64 {
    fence(this).value.load(Ordering::Acquire)
}
extern "system" fn set_event_on_completion(this: This, value: u64, event: *mut c_void) -> HRESULT {
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::FenceWaits, 1);
    let fence = fence(this);
    let mut waiters = fence.waiters.lock().unwrap_or_else(|e| e.into_inner());
    if fence.value.load(Ordering::Acquire) >= value {
        if !event.is_null() {
            set_event(event as usize);
        }
        return S_OK;
    }
    if event.is_null() {
        // shortcut: a null event means "block until reached"; blocking is
        // not implemented, so fail instead of hanging.
        tracing::warn!(value, "blocking fence wait not implemented");
        return E_NOTIMPL;
    }
    waiters.push((value, event as usize, std::time::Instant::now()));
    S_OK
}
/// The title's own signal (a CPU signal of the fence).
extern "system" fn signal_title(this: This, value: u64) -> HRESULT {
    signal_by(this, value, waits::By::Title)
}
/// The queue's signal, given at once: nothing it follows is left running.
pub(crate) fn signal(this: This, value: u64) -> HRESULT {
    signal_by(this, value, waits::By::Queue)
}
fn signal_by(this: This, value: u64, by: waits::By) -> HRESULT {
    let fence = fence(this);
    let mut waiters = fence.waiters.lock().unwrap_or_else(|e| e.into_inner());
    fence.value.store(value, Ordering::Release);
    #[cfg(not(feature = "diagnostics"))]
    let _ = by;
    waiters.retain(|&(wanted, event, _since)| {
        let reached = wanted <= value;
        if reached {
            #[cfg(feature = "diagnostics")]
            waits::ended(_since, by);
            set_event(event);
        }
        !reached
    });
    S_OK
}

/// Keeps a fence alive for a signal held back (`Host::defer_signal`).
pub(crate) fn hold(this: This) {
    object::add_ref(this);
}

/// A held-back signal: given now, then the hold let go. `gpu_done`: when
/// the GPU finished the submission it waited for (its copy-back came
/// between).
pub(crate) fn signal_held(this: This, value: u64, gpu_done: std::time::Instant) {
    signal_by(this, value, waits::By::Landed(gpu_done));
    release(this);
}

/// Diagnostics: how long the title's fence waits (`SetEventOnCompletion`
/// for a value not reached yet) lasted, by what ended them, per frame.
pub(crate) mod waits {
    /// What reached a waited value.
    #[derive(Clone, Copy)]
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) enum By {
        /// The title's own signal.
        Title,
        /// The queue's, given at once.
        Queue,
        /// The queue's, held back until the submission left running had run
        /// (the GPU done at the instant) and been copied back.
        Landed(std::time::Instant),
    }

    /// Per kind (title, queue, landed): waits, their microseconds; then
    /// the landed waits' microseconds after their GPU was done.
    #[cfg(feature = "diagnostics")]
    static SUMS: std::sync::Mutex<([u64; 3], [u64; 3], u64, u64)> = std::sync::Mutex::new(([0; 3], [0; 3], 0, 0));

    /// A wait from `since` ended now, by `by`.
    #[cfg(feature = "diagnostics")]
    pub(super) fn ended(since: std::time::Instant, by: By) {
        let now = std::time::Instant::now();
        let us = now.duration_since(since).as_micros() as u64;
        let mut s = SUMS.lock().unwrap_or_else(|e| e.into_inner());
        let k = match by {
            By::Title => 0,
            By::Queue => 1,
            By::Landed(done) => {
                // Past the GPU's end: what the copy-back held the title.
                s.2 += now.duration_since(done.max(since)).as_micros() as u64;
                2
            }
        };
        s.0[k] += 1;
        s.1[k] += us;
        s.3 = s.3.max(us);
    }

    /// The line over `frames` frames, then the sums start again.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn log(frames: f64) {
        if frames <= 0.0 {
            return;
        }
        let (n, us, after, longest) = std::mem::take(&mut *SUMS.lock().unwrap_or_else(|e| e.into_inner()));
        let ms = |us: u64| us as f64 / 1e3 / frames;
        let per = |n: u64| n as f64 / frames;
        tracing::info!(
            "title fence waits per frame: {:.1} waits, {:.1} ms; ended by a submission landing {:.1} ({:.1} ms, of it {:.1} ms after its GPU was done), \
             the queue at once {:.1} ({:.1} ms), the title's signal {:.1} ({:.1} ms); longest {:.1} ms",
            per(n.iter().sum()),
            ms(us.iter().sum()),
            per(n[2]),
            ms(us[2]),
            ms(after),
            per(n[1]),
            ms(us[1]),
            per(n[0]),
            ms(us[0]),
            longest as f64 / 1e3
        );
    }
}

extern "system" fn creation_flags(this: This) -> u32 {
    fence(this).flags
}
/// Where the value lives (GPU addresses are CPU addresses).
extern "system" fn gpu_address(this: This) -> u64 {
    (&raw const fence(this).value) as u64
}

/// IUnknown 3, object 4, device child 1, fence 3, fence 1 (2, a console
/// one among them).
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<FENCE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = completed as *const (); // 0x40
    f[9] = set_event_on_completion as *const (); // 0x48
    f[10] = signal_title as *const (); // 0x50
    f[11] = creation_flags as *const (); // 0x58
    f[12] = gpu_address as *const (); // 0x60
    Table(f)
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[cfg(windows)]
    #[test]
    fn signals_set_waiting_events() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

        let mut f = std::ptr::null();
        assert_eq!(create(std::ptr::null(), 1, 0, &FENCE_IIDS[0], &mut f), S_OK);
        assert_eq!(slot::<extern "system" fn(This) -> u64>(f, 0x40)(f), 1);
        // SAFETY: plain auto-reset event.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());
        let wait = slot::<extern "system" fn(This, u64, *mut c_void) -> HRESULT>(f, 0x48);
        let signal = slot::<extern "system" fn(This, u64) -> HRESULT>(f, 0x50);
        assert_eq!(wait(f, 5, event), S_OK);
        // SAFETY: a valid event.
        assert_ne!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
        assert_eq!(signal(f, 5), S_OK);
        // SAFETY: as above.
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
        assert_eq!(wait(f, 5, event), S_OK, "already reached");
        // SAFETY: as above.
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
        assert_eq!(wait(f, 9, std::ptr::null_mut()), E_NOTIMPL);
        // The title reads the value at the fence's address.
        let at = slot::<extern "system" fn(This) -> u64>(f, 0x60)(f);
        // SAFETY: the fence's value.
        assert_eq!(unsafe { *(at as *const u64) }, 5);
        // SAFETY: ours.
        unsafe { CloseHandle(event) };
        assert_eq!(slot::<extern "system" fn(This) -> u32>(f, 0x10)(f), 0);
    }

    #[test]
    fn fence1_interface_is_created_and_queried() {
        const FENCE1_IID: Iid = guid(
            0x433685fe,
            0xe22b,
            0x4ca0,
            [0xa8, 0xdb, 0xb5, 0xb4, 0xf4, 0xdd, 0x0e, 0x4a],
        );
        type Query = extern "system" fn(This, *const Iid, *mut This) -> HRESULT;
        type Flags = extern "system" fn(This) -> u32;
        type Release = extern "system" fn(This) -> u32;

        // Direct creation as ID3D12Fence1, and GetCreationFlags at slot 0x58.
        let mut f1 = std::ptr::null();
        assert_eq!(create(std::ptr::null(), 3, 0x5, &FENCE1_IID, &mut f1), S_OK);
        assert!(!f1.is_null());
        assert_eq!(slot::<Flags>(f1, 0x58)(f1), 0x5);
        assert_eq!(slot::<Release>(f1, 0x10)(f1), 0);

        // QueryInterface from ID3D12Fence to ID3D12Fence1 returns the same object.
        let mut f = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), 0, 0x2, &FENCE_IIDS[0], &mut f),
            S_OK
        );
        let mut queried = std::ptr::null();
        assert_eq!(slot::<Query>(f, 0x00)(f, &FENCE1_IID, &mut queried), S_OK);
        assert_eq!(queried, f);
        assert_eq!(slot::<Flags>(queried, 0x58)(queried), 0x2);
        assert_eq!(slot::<Release>(queried, 0x10)(queried), 1);
        assert_eq!(slot::<Release>(f, 0x10)(f), 0);
    }
}
