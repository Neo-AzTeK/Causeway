//! What a title (or the code hooking it) may tell us about its memory, by
//! meaning and not by the title's functions. Every call is a hint: with none
//! made (another title, an unknown build, `VICTORY_OFF=title_hooks`) the
//! detection in [`crate::watch`] finds the same changes, slower, so a missed
//! hint costs time and nothing else. A wrong hint degrades where it can: a
//! write that faults on a page announced final ends the promise.
//!
//! The calls are free functions taking address ranges; they hold no state of
//! their own beyond [`will_read`]'s list, and they do nothing while the
//! switch is off.
//!
//! shortcut: a range announced final that nothing guarded when it was
//! announced stays unguarded after its next copy, so a title write there
//! goes unseen unless announced ([`written`]); the title's promise is
//! trusted there.

use std::ops::Range;
use std::sync::Mutex;

/// Whether announcements are used (`VICTORY_OFF=title_hooks` ignores them,
/// to compare on one build).
pub fn enabled() -> bool {
    crate::switch::kept("title_hooks")
}

/// The bytes of `range` changed (or are about to): marked changed in every
/// copy holding them, with no fault needed. The title wrote them, so with
/// the write watch only the parts it wrote are copied.
pub fn written(range: Range<usize>) {
    if enabled() && range.start < range.end {
        crate::watch::announce_written(range.start, range.end - range.start);
    }
}

/// `range` is complete and no longer changes until freed or mapped again:
/// the next copy of it is its last, and it is not guarded again.
pub fn final_until_freed(range: Range<usize>) {
    if enabled() && range.start < range.end {
        crate::watch::announce_final(range.start, range.end - range.start);
    }
}

/// The memory of `range` is gone (as [`crate::title_memory_freed`], for part
/// of an allocation): nothing there is final any more.
pub fn released(range: Range<usize>) {
    if enabled() && range.start < range.end {
        crate::watch::announce_released(range.start, range.end - range.start);
    }
}

/// Puts `range` (the graphics heap, say) in announce-only mode: no guard,
/// no write watch and no scan there; what is copied is what [`written`]
/// said, and a change nothing announced (a load, a remap) copies the whole
/// page. Only for a title whose announcements cover every CPU write there
/// (`victory-game`'s hooks install all of them or none). A remap or a free
/// ends it. Takes the range out again with [`detection`].
pub fn announce_only(range: Range<usize>) {
    if enabled() && range.start < range.end {
        crate::watch::announce_only(range.start, range.end - range.start, true);
    }
}

/// Detection handles `range` again (the default).
pub fn detection(range: Range<usize>) {
    if range.start < range.end {
        crate::watch::announce_only(range.start, range.end - range.start, false);
    }
}

/// The ranges only the GPU writes, and the named ranges.
type Layout = (Vec<Range<usize>>, Vec<(Range<usize>, &'static str)>);

/// The title buffer the announcements feed, and the address that names it.
struct Fed {
    at: usize,
    /// The buffer as registered now (`[start, end)`), if one holds `at`.
    buffer: Option<(usize, usize)>,
}

static FED: Mutex<Option<Fed>> = Mutex::new(None);

/// Whether the fed buffer goes in announce-only mode: a switch of its own
/// (`VICTORY_ANNOUNCE_ONLY=1`) while the announcements are measured; with it
/// off the buffer is only named, for the coverage check of a diagnostics
/// build.
fn only_mode() -> bool {
    enabled() && crate::switch::on("VICTORY_ANNOUNCE_ONLY")
}

/// The title's announcements cover the registered title buffer holding
/// `address` (the lowest-starting, and of those the largest, as the title's
/// own heap is: one resource over everything in it): it is fed by them from
/// the moment it is registered, and in announce-only mode where the switch
/// says ([`only_mode`]); every other buffer stays on detection. The address
/// is anything inside that buffer the caller knows; the buffer may be
/// registered before or after this call.
pub fn announce_only_buffer_at(address: usize) {
    let buffer = crate::shadow::outermost_buffer_at(address);
    *FED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Fed { at: address, buffer: None });
    if let Some((start, end)) = buffer {
        feed(address, start, end);
    }
}

/// A title buffer `[start, end)` was registered: it becomes the fed one if
/// it holds the address and is lower or larger than the one before.
pub(crate) fn buffer_registered(start: usize, end: usize) {
    let at = match &*FED.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(f) if (start..end).contains(&f.at) => f.at,
        _ => return,
    };
    feed(at, start, end);
}

fn feed(at: usize, start: usize, end: usize) {
    let old = {
        let mut fed = FED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = fed.as_mut().filter(|f| f.at == at) else { return };
        if let Some((s, e)) = f.buffer
            && (s < start || (s == start && e >= end))
        {
            return;
        }
        f.buffer.replace((start, end))
    };
    println!("title hooks    fed buffer {start:#x}..{end:#x}");
    #[cfg(feature = "diagnostics")]
    crate::watch::cover_buffer(start, end);
    if only_mode() {
        if let Some((s, e)) = old {
            detection(s..e);
        }
        announce_only(start..end);
    }
}

/// Diagnostics: a title reservation `range` was made (watched if it holds
/// the range `VICTORY_WRITER_RANGE` asks for).
#[cfg(feature = "diagnostics")]
pub fn reservation_made(range: Range<usize>) {
    #[cfg(windows)]
    crate::writer::reserved(range.start, range.end);
    #[cfg(not(windows))]
    let _ = range;
}

/// What the title says about the layout of its memory, for the reports
/// (coverage of announcements, `docs/TODO/title-hooks.md`): the ranges only
/// the GPU writes, and names of ranges. Replaced whole at each call; the
/// title's heap moves between frames.
static LAYOUT: Mutex<Layout> = Mutex::new((Vec::new(), Vec::new()));

/// These ranges are written by the GPU alone: the CPU writes nothing there,
/// so no announcement is owed for them.
pub fn card_only(ranges: Vec<Range<usize>>) {
    LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).0 = ranges;
}

/// Names for ranges of memory, for the reports (the first match wins).
pub fn name_ranges(named: Vec<(Range<usize>, &'static str)>) {
    LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).1 = named;
}

/// Whether `address` lies in a range only the GPU writes ([`card_only`]).
pub fn is_card_only(address: usize) -> bool {
    let layout = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    layout.0.iter().any(|r| r.contains(&address))
}

/// The name of the range holding `address` ([`name_ranges`]), or "other".
pub fn name_of(address: usize) -> &'static str {
    let layout = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    layout.1.iter().find(|(r, _)| r.contains(&address)).map_or("other", |&(_, name)| name)
}

/// The named range holding `address` ([`name_ranges`]), with its name.
#[cfg(feature = "diagnostics")]
pub(crate) fn region_of(address: usize) -> Option<(Range<usize>, &'static str)> {
    let layout = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    layout.1.iter().find(|(r, _)| r.contains(&address)).cloned()
}

/// A texture's bytes in `memory` are complete, `levels` mip levels of them:
/// the textures staged over it are read now, as after a disk load.
pub fn texture_ready(memory: Range<usize>, levels: u32) {
    if !enabled() || memory.start >= memory.end || levels == 0 {
        return;
    }
    crate::watch::announce_written(memory.start, memory.end - memory.start);
    crate::texture::loaded(memory.start, memory.end - memory.start);
}

/// Ranges the CPU is about to read results of the GPU in.
static WILL_READ: Mutex<Vec<Range<usize>>> = Mutex::new(Vec::new());

/// The CPU is about to read `range`, where GPU work wrote: it should be
/// copied back now. Kept for the copy-back ([`take_will_read`]); with no
/// consumer it is dropped by the next take.
pub fn will_read(range: Range<usize>) {
    if enabled() && range.start < range.end {
        WILL_READ
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(range);
    }
}

/// The ranges announced by [`will_read`] since the last call, sorted and
/// merged.
pub fn take_will_read() -> Vec<Range<usize>> {
    let mut all = std::mem::take(&mut *WILL_READ.lock().unwrap_or_else(|e| e.into_inner()));
    all.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(all.len());
    for r in all {
        match merged.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => merged.push(r),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::{PAGE, tests::{free, pool}, track};

    /// The fed buffer is the lowest-starting, largest registered one holding
    /// the address, whether it is registered before the call or after.
    #[test]
    fn the_fed_buffer_is_the_outermost_one_holding_the_address() {
        use crate::shadow::{register, unregister};
        let p = pool(4);
        let fed = || FED.lock().unwrap().as_ref().and_then(|f| f.buffer);
        register(0xA1, p as u64 + PAGE as u64, PAGE as u64);
        register(0xA2, p as u64, 2 * PAGE as u64);
        announce_only_buffer_at(p + PAGE + 8);
        assert_eq!(fed(), Some((p, p + 2 * PAGE)), "the lower of two holding it");
        // A buffer registered later, lower and larger, takes over; one that
        // does not hold the address, or is smaller, does not.
        register(0xA3, p as u64 + 3 * PAGE as u64, PAGE as u64);
        register(0xA4, p as u64, PAGE as u64);
        assert_eq!(fed(), Some((p, p + 2 * PAGE)));
        register(0xA5, p as u64, 4 * PAGE as u64);
        assert_eq!(fed(), Some((p, p + 4 * PAGE)));
        for r in 0xA1..=0xA5 {
            unregister(r, if r == 0xA1 { p as u64 + PAGE as u64 } else if r == 0xA3 { p as u64 + 3 * PAGE as u64 } else { p as u64 });
        }
        free(p);
    }

    fn bytes(p: usize, r: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
        r.into_iter().map(|(a, b)| (a - p, b - p)).collect()
    }

    /// An announced write is copied without a fault: its page was guarded,
    /// is open after the announcement, and the write after it marks nothing
    /// by a fault.
    #[test]
    fn an_announced_write_is_copied_without_a_fault() {
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, 2 * PAGE)]);
        assert!(crate::watch::is_guarded(p / PAGE));
        written(p + 8..p + 16);
        assert!(!crate::watch::is_guarded(p / PAGE), "open: no fault needed");
        assert!(crate::watch::is_guarded(p / PAGE + 1), "other pages stay");
        // SAFETY: our pool, open since the announcement.
        unsafe { ((p + 8) as *mut u8).write_volatile(7) };
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, PAGE)]);
        drop(t);
        free(p);
    }

    /// A final range is copied once and not guarded again; a page guarded
    /// before the announcement stays so, and a write there ends the promise.
    #[test]
    fn a_final_range_is_not_guarded_again() {
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        let first = p / PAGE;
        final_until_freed(p + PAGE..p + 2 * PAGE);
        assert_eq!(crate::watch::final_pages(first, first + 2), 1);
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, 2 * PAGE)]);
        assert!(crate::watch::is_guarded(first));
        assert!(!crate::watch::is_guarded(first + 1), "final: not guarded");
        assert!(bytes(p, t.take(p, p + 2 * PAGE)).is_empty(), "copied once");
        // A guarded page announced final, then written: the fault ends it.
        final_until_freed(p..p + PAGE);
        // SAFETY: our pool; the fault handler opens the guard.
        unsafe { (p as *mut u8).write_volatile(1) };
        assert_eq!(crate::watch::final_pages(first, first + 1), 0);
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, PAGE)]);
        assert!(crate::watch::is_guarded(first), "guarded again as ever");
        drop(t);
        free(p);
    }

    /// `released` and a free drop finality, so the next tenant is guarded.
    #[test]
    fn released_drops_a_final_range() {
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        let first = p / PAGE;
        final_until_freed(p..p + 2 * PAGE);
        released(p..p + PAGE);
        assert_eq!(crate::watch::final_pages(first, first + 2), 1);
        let _ = t.take(p, p + 2 * PAGE);
        assert!(crate::watch::is_guarded(first), "released: guarded");
        assert!(!crate::watch::is_guarded(first + 1), "still final");
        drop(t);
        free(p);
        assert_eq!(crate::watch::final_pages(first, first + 2), 0, "freed");
    }

    /// In announce-only mode an announced write reaches the copy (its bytes
    /// only), an unannounced write is neither seen nor guarded, a change
    /// nothing announced copies whole, and with the mode off detection
    /// works as before.
    #[test]
    fn announce_only_copies_what_was_announced() {
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        let first = p / PAGE;
        announce_only(p..p + 2 * PAGE);
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, 2 * PAGE)], "the first copy is whole");
        assert!(!crate::watch::is_guarded(first), "never guarded");
        assert!(!crate::watch::is_guarded(first + 1));
        // An unannounced write: not seen.
        // SAFETY: our pool, unguarded.
        unsafe { (p as *mut u8).write_volatile(1) };
        assert!(t.take(p, p + 2 * PAGE).is_empty(), "not scanned");
        // An announced one: its bytes only.
        written(p + PAGE + 100..p + PAGE + 164);
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(PAGE + 100, PAGE + 164)]);
        assert!(t.take(p, p + 2 * PAGE).is_empty(), "taken once");
        // A kernel write nobody announced: the whole page.
        drop(crate::watch::kernel_will_write(p + 8, 4));
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, PAGE)]);
        assert!(!crate::watch::is_guarded(first));
        // Mode off: guards again, faults seen.
        detection(p..p + 2 * PAGE);
        let _ = t.take(p, p + 2 * PAGE);
        assert!(crate::watch::is_guarded(first), "detection guards");
        // SAFETY: our pool; the handler opens the guard.
        unsafe { (p as *mut u8).write_volatile(2) };
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(0, PAGE)]);
        drop(t);
        free(p);
    }

    /// Announcing announce-only pages does not wait for the guard lock, and
    /// the taker still sees them.
    #[test]
    fn an_announce_only_announcement_does_not_take_the_guard_lock() {
        let p = pool(2);
        let t = track(p, 2 * PAGE, true).expect("tracked");
        announce_only(p..p + 2 * PAGE);
        let _ = t.take(p, p + 2 * PAGE);
        let held = crate::watch::hold_guard_lock();
        let (done, heard) = std::sync::mpsc::channel();
        let addr = p;
        let announcer = std::thread::spawn(move || {
            written(addr + 10..addr + 20);
            done.send(()).ok();
        });
        let finished = heard.recv_timeout(std::time::Duration::from_secs(10));
        drop(held);
        announcer.join().expect("joined");
        assert!(finished.is_ok(), "waited for the guard lock");
        assert_eq!(bytes(p, t.take(p, p + 2 * PAGE)), [(10, 20)]);
        detection(p..p + 2 * PAGE);
        drop(t);
        free(p);
    }

    #[test]
    fn will_read_ranges_merge() {
        will_read(30..40);
        will_read(10..20);
        will_read(15..25);
        will_read(5..5);
        let got = take_will_read();
        assert!(got.contains(&(10..25)) && got.contains(&(30..40)), "{got:?}");
        assert!(take_will_read().is_empty());
    }
}
