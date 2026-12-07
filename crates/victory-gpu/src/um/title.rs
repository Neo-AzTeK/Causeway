//! Title memory from the card driver, for `victory-hle`'s XMem: pools of
//! the driver's memory in place of file-mapping sections, shown at the
//! title's addresses in place of section views.
//!
//! A shown range is first committed in Wine's books (private read-write
//! memory replacing the placeholder), then the driver puts its pages over
//! it. Wine then lets `VirtualProtect` guard the range, and the guards hold
//! on the driver's pages (write tracking, `crate::watch`, keeps working); a
//! placeholder the driver covers directly reads as reserved there, and
//! `VirtualProtect` refuses it. Hiding undoes both: the driver takes its
//! pages away, then the range goes back to a placeholder.

use std::ffi::c_void;
use std::collections::BTreeMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::System::Memory as mem;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::driver::{Driver, READ_WRITE, driver};
use super::residency;
use crate::caps::AdapterInfo;

/// The driver, when title memory is to come from it: `VICTORY_UM` on and a
/// driver that shows memory at our addresses and took the title range.
/// shortcut: picked before D3D12 has a device, so with no adapter to
/// match: the first discrete card (`docs/TODO/radv-unified-memory.md`).
fn usable() -> Option<&'static Driver> {
    driver(&AdapterInfo::default()).filter(|d| d.caps.takes_title_space)
}

/// Whether title memory comes from the card driver in this process.
pub fn active() -> bool {
    usable().is_some()
}

/// Whether the active driver alias supports moving paged pool pages between
/// host RAM and VRAM (`UnifiedMemoryCaps::moves_pages`).
pub(crate) fn moves_pages() -> bool {
    usable().is_some_and(|d| d.caps.moves_pages)
}

/// The ranges pools show now, by address: their lengths. Wine sees them as
/// plain committed memory, which `crate::watch` must not take for the C
/// heap.
static SHOWN: RwLock<BTreeMap<usize, usize>> = RwLock::new(BTreeMap::new());

/// The shown ranges of pools in video memory ([`Pool::on_card`]), by
/// address: their lengths. A subset of [`SHOWN`].
static CARD_SHOWN: RwLock<BTreeMap<usize, usize>> = RwLock::new(BTreeMap::new());

/// Whether pools in video memory show all of `[at, at + n)` (one shown
/// range; CPU reads there are uncached, see [`read_streaming`]).
pub(crate) fn on_card_covers(at: usize, n: usize) -> bool {
    let shown = CARD_SHOWN.read().unwrap_or_else(|e| e.into_inner());
    shown.range(..=at).next_back().is_some_and(|(&start, &len)| at.saturating_add(n) <= start + len)
}

/// Whether any page of `[at, at + n)` is currently in video memory (either a
/// fixed `Pool::on_card` range or a paged pool page).
pub(crate) fn on_card_any(at: usize, n: usize) -> bool {
    on_card_covers(at, n) || residency::any_on_card(at, n)
}

/// Copies `len` bytes from `src` to `dst` with streaming loads
/// (`MOVNTDQA`), a 64-byte line at a time: reads of write-combined video
/// memory then fill a line buffer instead of each going to the card alone.
/// Plain loads for the unaligned head and tail.
///
/// # Safety
/// `src` readable and `dst` writable for `len` bytes, not overlapping.
pub(crate) unsafe fn read_streaming(dst: *mut u8, src: *const u8, len: usize) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: the caller's ranges; SSE4.1 is present.
        unsafe { stream(dst, src, len) };
        return;
    }
    // SAFETY: the caller's ranges.
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn stream(dst: *mut u8, src: *const u8, len: usize) {
    use std::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_mfence, _mm_storeu_si128, _mm_stream_load_si128};
    let head = src.align_offset(16).min(len);
    // SAFETY: inside the caller's ranges throughout: `head` and the tail are
    // at most `len`, the lines end at or before `len`; aligned loads at
    // `src + head` and multiples of 16 after it.
    unsafe {
        std::ptr::copy_nonoverlapping(src, dst, head);
        let (mut at, end) = (head, head + (len - head) / 64 * 64);
        // Earlier writes to this memory seen before the streaming reads.
        _mm_mfence();
        while at < end {
            let s = src.add(at).cast::<__m128i>();
            let (a, b, c, d) = (
                _mm_stream_load_si128(s),
                _mm_stream_load_si128(s.add(1)),
                _mm_stream_load_si128(s.add(2)),
                _mm_stream_load_si128(s.add(3)),
            );
            let o = dst.add(at).cast::<__m128i>();
            _mm_storeu_si128(o, a);
            _mm_storeu_si128(o.add(1), b);
            _mm_storeu_si128(o.add(2), c);
            _mm_storeu_si128(o.add(3), d);
            at += 64;
        }
        while at + 16 <= len {
            _mm_storeu_si128(dst.add(at).cast(), _mm_loadu_si128(src.add(at).cast()));
            at += 16;
        }
        std::ptr::copy_nonoverlapping(src.add(at), dst.add(at), len - at);
    }
}

/// Whether a pool shows the page at `at`.
pub(crate) fn holds(at: usize) -> bool {
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    shown.range(..=at).next_back().is_some_and(|(&start, &len)| at < start + len)
}

/// Where the shown ranges that follow one another from `at` end (`at`
/// where none shows it).
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_to(at: usize) -> usize {
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let Some((&start, &len)) = shown.range(..=at).next_back() else { return at };
    let mut reach = start + len;
    if reach <= at {
        return at;
    }
    while let Some(&len) = shown.get(&reach) {
        reach += len;
    }
    reach
}

/// Whether pools show all of `[at, at + n)`, through shown ranges that
/// follow one another.
pub(crate) fn covers(at: usize, n: usize) -> bool {
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let end = at.saturating_add(n.max(1));
    let Some((&start, &len)) = shown.range(..=at).next_back() else { return false };
    let mut reach = start + len;
    if reach <= at {
        return false;
    }
    while reach < end {
        match shown.get(&reach) {
            Some(&len) => reach += len,
            None => return false,
        }
    }
    true
}

/// Bytes of title pools alive, for the log and the ledger.
static POOLED: AtomicU64 = AtomicU64::new(0);

/// Bytes of title pools alive, and the size of the system memory heap the
/// card maps them in (0 when unified memory is off).
pub fn pooled() -> (u64, u64) {
    (POOLED.load(Ordering::Relaxed), usable().map_or(0, |d| d.ram_heap))
}

/// Whether title pools may grow by `len` bytes more: the card maps them
/// whole, beside everything else of the process's in system memory (vkd3d's
/// upload heaps, textures moved out of video memory), and a submission
/// whose memory passes the heap is refused by the kernel ("not enough
/// memory for command submission"): the device is lost.
/// shortcut: a fixed share, a quarter of the heap. On a 16 GB laptop (7.6
/// GB heap) the rest peaked at 5.2 GB in the world, so pools of 2.4 GB
/// lost the device and 1.2 GB did not; another machine may need another
/// share.
pub fn room_for(len: usize, heap: u64) -> bool {
    pooled_room(POOLED.load(Ordering::Relaxed), len as u64, heap)
}

fn pooled_room(pooled: u64, len: u64, heap: u64) -> bool {
    pooled.saturating_add(len) <= heap / 4
}

/// Bytes of title pools in video memory alive.
static ON_CARD: AtomicU64 = AtomicU64::new(0);

/// Whether pools in video memory may grow by `len` bytes more: within
/// `room` (`um::card_room`, from the CPU-mapped video heap).
fn card_room_for(on_card: u64, len: u64, room: u64) -> bool {
    on_card.saturating_add(len) <= room
}

/// Driver memory for title pages, freed when dropped (after every range
/// showing it is hidden: the caller keeps it alive while shown).
pub struct Pool {
    memory: u64,
    window: usize,
    len: usize,
    card: bool,
    residency: Option<usize>,
}

impl Pool {
    /// `len` bytes of system memory the card reads in place; `None` when
    /// unified memory is off or the driver gives none.
    pub fn new(len: usize) -> Option<Pool> {
        let d = usable()?;
        if residency::enabled() && d.caps.moves_pages {
            let window = d.paged(len as u64, false)?;
            let id = residency::opened(window, len as u64, false, false);
            let total = POOLED.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
            tracing::debug!(mb = len >> 20, total_mb = total >> 20, paged = true, "unified memory: title pool");
            return Some(Pool { memory: 0, window, len, card: false, residency: id });
        }
        let (memory, window) = d.memory_of(len as u64, d.ram)?;
        let total = POOLED.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
        tracing::debug!(mb = len >> 20, total_mb = total >> 20, "unified memory: title pool");
        Some(Pool { memory, window, len, card: false, residency: None })
    }

    /// `len` bytes of video memory the CPU maps (resizable BAR), as the
    /// console's write-combined memory: no room taken in the system memory
    /// heap the card maps (whose limit loses the device), but CPU reads of
    /// it are slow (uncached). `None` when unified memory is off, the card
    /// has no such memory, or pools there would pass `um::card_room`.
    pub fn on_card(len: usize) -> Option<Pool> {
        let d = usable()?;
        let (kind, room) = d.vram?;
        let mut on = ON_CARD.load(Ordering::Relaxed);
        loop {
            if !card_room_for(on, len as u64, room) {
                return None;
            }
            match ON_CARD.compare_exchange(on, on + len as u64, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => on = now,
            }
        }
        if residency::enabled() && d.caps.moves_pages {
            let Some(window) = d.paged(len as u64, true) else {
                ON_CARD.fetch_sub(len as u64, Ordering::Relaxed);
                return None;
            };
            let id = residency::opened(window, len as u64, true, true);
            tracing::debug!(mb = len >> 20, card_mb = (on + len as u64) >> 20, paged = true, "unified memory: title pool in video memory");
            return Some(Pool { memory: 0, window, len, card: true, residency: id });
        }
        let Some((memory, window)) = d.memory_of(len as u64, kind) else {
            ON_CARD.fetch_sub(len as u64, Ordering::Relaxed);
            return None;
        };
        tracing::debug!(mb = len >> 20, card_mb = (on + len as u64) >> 20, "unified memory: title pool in video memory");
        Some(Pool { memory, window, len, card: true, residency: None })
    }

    /// Whether the pool is video memory ([`Pool::on_card`]).
    pub fn is_on_card(&self) -> bool {
        self.card
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The driver's own mapping of the pool, `len` bytes: writes there are
    /// seen at every title address showing the pool, and by the card.
    pub fn window(&self) -> *mut u8 {
        self.window as *mut u8
    }

    /// Shows `len` bytes from `offset` at `at`, which must lie in one
    /// placeholder of the title's (page aligned, inside `um::SPACE`);
    /// false, with the placeholder as it was, if Wine or the driver refuse.
    pub fn show(&self, offset: usize, len: usize, at: usize) -> bool {
        let Some(d) = usable() else { return false };
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return false;
        }
        // SAFETY: `[at, at + len)` is a placeholder range of the title's:
        // split out (harmless when it is the whole placeholder), then
        // committed in its place; both act only on placeholders.
        let committed = unsafe {
            mem::VirtualFree(at as *mut c_void, len, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
            mem::VirtualAlloc2(
                GetCurrentProcess(),
                at as *mut c_void,
                len,
                mem::MEM_RESERVE | mem::MEM_COMMIT | mem::MEM_REPLACE_PLACEHOLDER,
                mem::PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        } as usize;
        if committed != at {
            tracing::warn!(at = format_args!("{at:#x}"), len, error = %std::io::Error::last_os_error(), "unified memory: not a placeholder");
            return false;
        }
        let shown = if self.residency.is_some() {
            d.show_as(0, self.window, offset as u64, len, at, READ_WRITE)
        } else {
            d.show(self.memory, offset as u64, len, at)
        };
        if shown {
            SHOWN.write().unwrap_or_else(|e| e.into_inner()).insert(at, len);
            if let Some(id) = self.residency {
                residency::shown(id, offset as u64, len, at);
            } else if self.card {
                CARD_SHOWN.write().unwrap_or_else(|e| e.into_inner()).insert(at, len);
            }
            if let Some(vmm) = crate::vmm::global() {
                vmm.register_range(
                    at as u64,
                    len as u64,
                    crate::vmm::AllocClass::ReadWrite,
                    crate::vmm::PageHome::DriverUnified { on_card: self.card && self.residency.is_none() },
                    crate::vmm::next_tick(),
                );
            }
            return true;
        }
        tracing::warn!(at = format_args!("{at:#x}"), len, "unified memory: the driver did not show a pool");
        // SAFETY: the range just committed, back to a placeholder.
        unsafe { mem::VirtualFree(at as *mut c_void, len, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER) };
        false
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        if let Some(id) = self.residency {
            residency::closed(id);
            if let Some(d) = usable() {
                d.paged_gone(self.window);
            }
        } else if let Some(d) = usable() {
            d.free_memory(self.memory);
        }
        let counter = if self.card { &ON_CARD } else { &POOLED };
        counter.fetch_sub(self.len as u64, Ordering::Relaxed);
    }
}

/// Bytes of title pools in video memory alive, and the room they have
/// (0 when unified memory is off or the card has no CPU-mapped memory).
pub fn on_card() -> (u64, u64) {
    (ON_CARD.load(Ordering::Relaxed), usable().and_then(|d| d.vram).map_or(0, |(_, room)| room))
}

/// Takes back `[at, at + len)`, which one `Pool::show` showed whole, and
/// leaves a placeholder there.
pub fn hide(at: usize, len: usize) {
    SHOWN.write().unwrap_or_else(|e| e.into_inner()).remove(&at);
    CARD_SHOWN.write().unwrap_or_else(|e| e.into_inner()).remove(&at);
    residency::hidden(at, len);
    if let Some(vmm) = crate::vmm::global() {
        vmm.unregister_range(at as u64, len as u64);
    }
    if let Some(d) = usable() {
        d.hide(at, len);
    }
    // SAFETY: a range `Pool::show` committed; it becomes a placeholder.
    unsafe { mem::VirtualFree(at as *mut c_void, len, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER) };
}

/// The highest title address unified memory may give: the end of the range
/// the driver took as card addresses.
pub fn highest() -> usize {
    super::SPACE.1 - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The laptop's case: a 7.6 GB heap takes the 1.16 GB block and the
    /// small ones after it, not the 1.28 GB one that lost the device.
    #[test]
    fn pools_stay_within_a_quarter_of_the_heap() {
        const MB: u64 = 1 << 20;
        let heap = 7600 * MB;
        assert!(pooled_room(0, 1162 * MB, heap));
        assert!(!pooled_room(1162 * MB, 1277 * MB, heap));
        assert!(pooled_room(1162 * MB, 490 * MB, heap));
        assert!(pooled_room(0, heap / 4, heap));
        assert!(!pooled_room(1, heap / 4, heap));
        assert!(!pooled_room(u64::MAX, 1, heap));
    }

    /// Every alignment and length around the 16- and 64-byte steps copies
    /// exactly, and nothing past `len`.
    #[test]
    fn streaming_reads_copy_every_byte_at_any_alignment() {
        let src: Vec<u8> = (0..1024u32).map(|i| (i * 7 + 3) as u8).collect();
        for offset in 0..20 {
            for len in [0, 1, 15, 16, 17, 63, 64, 65, 127, 128, 200, 700] {
                let mut dst = vec![0xEEu8; len + 8];
                // SAFETY: both inside their vectors.
                unsafe { read_streaming(dst.as_mut_ptr(), src.as_ptr().add(offset), len) };
                assert_eq!(&dst[..len], &src[offset..offset + len], "offset {offset} len {len}");
                assert!(dst[len..].iter().all(|&b| b == 0xEE), "offset {offset} len {len}: past the end");
            }
        }
    }

    /// Reads of a pool in video memory: plain copies against streaming ones
    /// (prints both; the bytes must agree). `VICTORY_UM=1` only.
    #[test]
    fn streaming_reads_of_video_memory_are_faster() {
        if !active() || on_card().1 == 0 {
            println!("skipped: VICTORY_UM off or no CPU-mapped video memory");
            return;
        }
        const N: usize = 8 << 20;
        let pool = Pool::on_card(N).expect("pool");
        let window = pool.window();
        // SAFETY: the pool's window, `N` bytes.
        unsafe {
            for i in 0..N / 8 {
                (window as *mut u64).add(i).write_volatile(i as u64 * 0x9E37_79B9);
            }
        }
        let (mut plain, mut streamed) = (vec![0u8; N], vec![0u8; N]);
        let t = std::time::Instant::now();
        // SAFETY: as above, into our vectors.
        unsafe { std::ptr::copy_nonoverlapping(window, plain.as_mut_ptr(), N) };
        let plain_s = t.elapsed().as_secs_f64();
        let t = std::time::Instant::now();
        // SAFETY: as above.
        unsafe { read_streaming(streamed.as_mut_ptr(), window, N) };
        let streamed_s = t.elapsed().as_secs_f64();
        let mb = N as f64 / 1048576.0;
        println!("video memory reads: plain {:.0} MB/s, streaming {:.0} MB/s", mb / plain_s, mb / streamed_s);
        assert!(plain == streamed, "the same bytes");
        // SAFETY: as above.
        assert_eq!(unsafe { (window as *const u64).add(12345).read_volatile() }, 12345 * 0x9E37_79B9);
    }

    #[test]
    fn pools_on_the_card_stay_within_its_room() {
        const MB: u64 = 1 << 20;
        let room = 2048 * MB;
        assert!(card_room_for(0, 1277 * MB, room), "the write-combined block");
        assert!(!card_room_for(1277 * MB, 1162 * MB, room));
        assert!(card_room_for(1277 * MB, 771 * MB, room));
        assert!(!card_room_for(u64::MAX, 1, room));
        assert!(!card_room_for(0, 1, 0), "no CPU-mapped video memory");
    }

    /// A pool shown at two placeholders: both addresses and the window
    /// share bytes, a guard on one faults writes there only, and hiding
    /// gives the placeholders back.
    #[test]
    fn pool_shown_twice_shares_and_guards() {
        if !active() {
            println!("skipped: VICTORY_UM off or no driver alias");
            return;
        }
        const N: usize = 4 << 20;
        let place = || {
            let mut req = mem::MEM_ADDRESS_REQUIREMENTS {
                LowestStartingAddress: (1usize << 32) as *mut c_void,
                HighestEndingAddress: highest() as *mut c_void,
                Alignment: N,
            };
            let mut p = mem::MEM_EXTENDED_PARAMETER::default();
            p.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
            p.Anonymous2.Pointer = (&raw mut req).cast();
            // SAFETY: a fresh placeholder of ours.
            let at = unsafe {
                mem::VirtualAlloc2(
                    GetCurrentProcess(),
                    std::ptr::null_mut(),
                    N,
                    mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER,
                    mem::PAGE_NOACCESS,
                    &mut p,
                    1,
                )
            };
            at as usize
        };
        let (a, b) = (place(), place());
        assert!(a != 0 && b != 0);
        let pool = Pool::new(N).expect("pool");
        // Half of the pool at each, the second half at `b`'s second half.
        assert!(pool.show(0, N, a));
        assert!(pool.show(N / 2, N / 2, b + N / 2));
        // SAFETY: shown ranges and the pool's window.
        unsafe {
            (a as *mut u64).add(N / 16).write_volatile(7);
            assert_eq!(((b + N / 2) as *const u64).read_volatile(), 7);
            assert_eq!((pool.window() as *const u64).add(N / 16).read_volatile(), 7);
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn IsBadWritePtr(p: *const c_void, n: usize) -> i32;
        }
        let mut old = 0;
        // SAFETY: our shown range; only its protection changes.
        assert_ne!(unsafe { mem::VirtualProtect(a as *const c_void, 65536, mem::PAGE_READONLY, &mut old) }, 0);
        // SAFETY: probes by catching the fault.
        unsafe {
            assert_ne!(IsBadWritePtr(a as *const c_void, 8), 0);
            assert_eq!(IsBadWritePtr((a + 65536) as *const c_void, 8), 0);
            mem::VirtualProtect(a as *const c_void, 65536, mem::PAGE_READWRITE, &mut old);
        }
        assert!(holds(a + N - 1) && holds(b + N / 2) && !holds(b));
        assert!(covers(a, N) && covers(b + N / 2, N / 2) && !covers(b + N / 2 - 1, 2));
        hide(a, N);
        hide(b + N / 2, N / 2);
        assert!(!holds(a));
        // Placeholders again: the same range takes a pool once more.
        assert!(pool.show(0, N / 2, a));
        hide(a, N / 2);
    }
}
