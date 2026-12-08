//! The detours of the title's graphics-heap functions: each calls
//! `victory_game::hooks::heap_events` around the title's function (what the
//! arguments mean is decided there, over title memory read through [`Raw`])
//! and hands the byte ranges it returns to `victory_gpu::announce::written`.
//! What the announcement does with a range is the GPU side's business.
//!
//! This file holds no layouts, offsets or title logic: the functions and
//! layouts for the build are `victory_game::hooks::heap`, their meaning is
//! `victory_game::hooks::heap_events`.

use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use victory_game::hooks::heap::{self as h, Layout};
use victory_game::hooks::heap_events::{HeapEvents, ReadMem};
use victory_gpu::announce;

/// The events of the build's image, set before the first detour is placed.
static EVENTS: OnceLock<HeapEvents> = OnceLock::new();

/// The functions as they were, by the indices of `victory_game::hooks::heap`.
static ORIGINALS: [AtomicUsize; h::COUNT] = [const { AtomicUsize::new(0) }; h::COUNT];

/// Whether every detour is placed: until then (and if one cannot be) each
/// detour only calls its function.
static ALL_IN: AtomicBool = AtomicBool::new(false);

/// Stores where the function of site `index` continues (the copy of its
/// start `hook_replace` made).
pub fn set_original(index: usize, at: usize) {
    ORIGINALS[index].store(at, Ordering::Release);
}

/// Sets the layout the detours read and the image's base; before any is
/// placed.
pub fn set_image(layout: Layout, base: usize) {
    let _ = EVENTS.set(HeapEvents::new(layout, base));
}

/// Every detour is in: they announce from now on.
pub fn all_in() {
    ALL_IN.store(true, Ordering::Release);
}

/// The events, once every detour is in.
fn live() -> Option<&'static HeapEvents> {
    if ALL_IN.load(Ordering::Acquire) {
        EVENTS.get()
    } else {
        None
    }
}

/// # Safety
/// Slot `row` of [`ORIGINALS`] holds the function as it was, of type `F`
/// (stored before its detour could be reached).
unsafe fn original<F: Copy>(row: usize) -> F {
    let at = ORIGINALS[row].load(Ordering::Acquire);
    // SAFETY: by the contract, a function pointer of type `F`.
    unsafe { std::mem::transmute_copy(&at) }
}

/// The title's memory as the detours see it: the process's own, at the
/// addresses its structures hold.
struct Raw;

impl ReadMem for Raw {
    fn read(&self, address: usize, out: &mut [u8]) -> bool {
        // SAFETY: the detours read the structures the title passed to the
        // function being detoured (alive for the call) and its globals in the
        // mapped image, at the offsets of the layout for this build. An
        // aligned four or eight bytes is one load, as the title's own globals
        // may be stored meanwhile by another thread.
        unsafe {
            match out.len() {
                4 if address.is_multiple_of(4) => {
                    out.copy_from_slice(&(address as *const u32).read_volatile().to_ne_bytes());
                }
                8 if address.is_multiple_of(8) => {
                    out.copy_from_slice(&(address as *const u64).read_volatile().to_ne_bytes());
                }
                n => std::ptr::copy_nonoverlapping(address as *const u8, out.as_mut_ptr(), n),
            }
        }
        true
    }
}

/// These ranges of the heap are written (and final until written again).
fn tell(ranges: Vec<Range<usize>>) {
    for range in ranges {
        announce::written(range);
    }
}

/// The flips between two lines of what the events saw.
#[cfg(feature = "diagnostics")]
const FLIPS_PER_LINE: u64 = 300;
static FLIPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the announced buffer has been named to `victory_gpu::announce`.
static FED: AtomicBool = AtomicBool::new(false);

/// In place of the cache write-back of `[address, address + len)`.
extern "system" fn flush_range(address: usize, len: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { original(h::FLUSH_RANGE) };
    if let Some(e) = live() {
        tell(e.flush_range(&Raw, address, len));
    }
    original(address, len)
}

/// In place of the frame heaps' flip.
extern "system" fn frame_flip() -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn() -> u64 = unsafe { original(h::FRAME_FLIP) };
    if let Some(e) = live() {
        let flip = e.flip(&Raw);
        tell(flip.written);
        // Once the title has made its pool, the buffer around it is the one
        // the announcements feed.
        if !FED.load(Ordering::Relaxed) {
            let at = e.heap_address(&Raw);
            if at != 0 {
                FED.store(true, Ordering::Relaxed);
                announce::announce_only_buffer_at(at);
            }
        }
        announce::card_only(flip.card_only);
        announce::name_ranges(flip.named);
        #[cfg(feature = "diagnostics")]
        if FLIPS.fetch_add(1, Ordering::Relaxed) % FLIPS_PER_LINE == FLIPS_PER_LINE - 1 {
            println!("title hooks    saw: {}", e.seen_line());
        }
        #[cfg(not(feature = "diagnostics"))]
        FLIPS.fetch_add(1, Ordering::Relaxed);
    }
    original()
}

/// In place of the graphics queue's enqueue of a batch of lists.
extern "system" fn queue_lists(batch: usize, b: usize, c: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(h::QUEUE_LISTS) };
    if let Some(e) = live() {
        tell(e.queue_lists(&Raw, batch));
    }
    original(batch, b, c)
}

/// In place of the compute queues' enqueue of a batch.
extern "system" fn queue_batch(queue: usize, batch: usize, c: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(h::QUEUE_BATCH) };
    if let Some(e) = live() {
        tell(e.queue_batch(&Raw, batch));
    }
    original(queue, batch, c)
}

/// In place of the discard of a batch never executed.
extern "system" fn queue_discard(queue: usize, batch: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { original(h::QUEUE_DISCARD) };
    if let Some(e) = live() {
        e.queue_discard(&Raw, batch);
    }
    original(queue, batch)
}

/// In place of a graphics context's keeping enqueue `(state, token, ctx)`.
extern "system" fn context_kick(state: usize, token: usize, ctx: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(h::CONTEXT_KICK) };
    // The note lives until the function returns.
    let _note = live().map(|e| e.context_kick(&Raw, state));
    original(state, token, ctx)
}

/// In place of the end of a render phase `(ctx)`.
extern "system" fn phase_submit(ctx: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::PHASE_SUBMIT) };
    let _note = live().and_then(|e| e.phase_submit(&Raw, ctx));
    original(ctx)
}

/// In place of an async compute context's keeping enqueue `(state, token,
/// cctx)`.
extern "system" fn compute_kick(state: usize, token: usize, cctx: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(h::COMPUTE_KICK) };
    let Some(e) = live() else {
        return original(state, token, cctx);
    };
    let (told, entry) = e.compute_kick(&Raw, state);
    tell(told);
    let result = original(state, token, cctx);
    tell(e.compute_kick_returned(&Raw, state, entry));
    result
}

/// In place of the creation of a material's constants `(material)`.
extern "system" fn constants_create(material: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::CONSTANTS_CREATE) };
    let result = original(material);
    if let Some(e) = live() {
        tell(e.constants_created(&Raw, material));
    }
    result
}

/// In place of the setter of one parameter `(material, param, source,
/// size)`; a setter is in flight from before the function to after its
/// announcement.
extern "system" fn constants_set(material: usize, param: usize, source: usize, size: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize, usize) -> u64 = unsafe { original(h::CONSTANTS_SET) };
    let Some(e) = live() else {
        return original(material, param, source, size);
    };
    let _setting = e.setting(material);
    let result = original(material, param, source, size);
    tell(e.constants_set(&Raw, material, param));
    result
}

/// In place of the copy of one parameter from another material `(material,
/// param, source, source param)`.
extern "system" fn constants_copy(material: usize, param: usize, source: usize, source_param: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize, usize) -> u64 = unsafe { original(h::CONSTANTS_COPY) };
    let result = original(material, param, source, source_param);
    if let Some(e) = live() {
        tell(e.constants_copied(&Raw, material, param));
    }
    result
}

/// In place of the setter of one texture slot `(material, slot)`; a setter
/// is in flight until its announcement.
extern "system" fn slot_set(material: usize, slot: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize) -> u64 = unsafe { original(h::SLOT_SET) };
    let Some(e) = live() else {
        return original(material, slot);
    };
    let setting = e.setting(material);
    let result = original(material, slot);
    tell(e.slots_written(&Raw, material));
    drop(setting);
    result
}

/// In place of the rebuild of the slot table `(material)`.
extern "system" fn slot_rebuild(material: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::SLOT_REBUILD) };
    let Some(e) = live() else {
        return original(material);
    };
    let setting = e.setting(material);
    let result = original(material);
    tell(e.slots_written(&Raw, material));
    drop(setting);
    result
}

/// In place of the bind of a material's constants `(material, ctx,
/// descriptor)`.
extern "system" fn constants_bind(material: usize, ctx: usize, descriptor: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, usize) -> u64 = unsafe { original(h::CONSTANTS_BIND) };
    let Some(e) = live().filter(|_| descriptor != 0) else {
        return original(material, ctx, descriptor);
    };
    tell(e.bind(&Raw, material, descriptor));
    let result = original(material, ctx, descriptor);
    e.bind_returned(material);
    result
}

/// In place of the writer of one 48-byte record `(set)`.
extern "system" fn record_rebuild(set: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::RECORD_REBUILD) };
    let Some(e) = live() else {
        return original(set);
    };
    let writes = e.record_rebuild(&Raw, set);
    let result = original(set);
    if writes {
        tell(e.record_rebuilt(&Raw, result));
    }
    result
}

/// In place of the builder of an item's draw record `(item, model, a, b, e)`
/// (the fifth on the stack, passed on there).
extern "system" fn draw_record_build(item: usize, model: usize, a: u64, b: u64, e: u64) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, usize, u64, u64, u64) -> u64 = unsafe { original(h::DRAW_RECORD_BUILD) };
    let result = original(item, model, a, b, e);
    if let Some(events) = live() {
        tell(events.draw_record_built(&Raw, item));
    }
    result
}

/// In place of a view's finish job `(vis)`.
extern "system" fn view_lists_finish(vis: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(h::VIEW_LISTS_FINISH) };
    let result = original(vis);
    if let Some(e) = live() {
        tell(e.view_lists_finished(&Raw, vis));
    }
    result
}

/// The detours' addresses, by the indices of `victory_game::hooks::heap`.
pub fn routines() -> [usize; h::COUNT] {
    let mut r = [0; h::COUNT];
    r[h::FLUSH_RANGE] = flush_range as *const () as usize;
    r[h::FRAME_FLIP] = frame_flip as *const () as usize;
    r[h::QUEUE_LISTS] = queue_lists as *const () as usize;
    r[h::QUEUE_BATCH] = queue_batch as *const () as usize;
    r[h::QUEUE_DISCARD] = queue_discard as *const () as usize;
    r[h::CONTEXT_KICK] = context_kick as *const () as usize;
    r[h::COMPUTE_KICK] = compute_kick as *const () as usize;
    r[h::PHASE_SUBMIT] = phase_submit as *const () as usize;
    r[h::CONSTANTS_CREATE] = constants_create as *const () as usize;
    r[h::CONSTANTS_SET] = constants_set as *const () as usize;
    r[h::CONSTANTS_COPY] = constants_copy as *const () as usize;
    r[h::SLOT_SET] = slot_set as *const () as usize;
    r[h::SLOT_REBUILD] = slot_rebuild as *const () as usize;
    r[h::CONSTANTS_BIND] = constants_bind as *const () as usize;
    r[h::RECORD_REBUILD] = record_rebuild as *const () as usize;
    r[h::DRAW_RECORD_BUILD] = draw_record_build as *const () as usize;
    r[h::VIEW_LISTS_FINISH] = view_lists_finish as *const () as usize;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_detours_are_all_distinct() {
        let r = routines();
        assert!(r.iter().all(|&a| a != 0));
        let mut sorted = r.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), h::COUNT);
    }

    #[test]
    fn raw_memory_reads_what_is_there() {
        let words = [0x1122_3344_5566_7788u64, 7];
        let at = words.as_ptr() as usize;
        let mut b = [0u8; 8];
        assert!(Raw.read(at, &mut b));
        assert_eq!(u64::from_ne_bytes(b), words[0]);
        let mut c = [0u8; 4];
        assert!(Raw.read(at + 8, &mut c));
        assert_eq!(u32::from_ne_bytes(c), 7);
        let mut d = [0u8; 3];
        assert!(Raw.read(at + 1, &mut d));
        assert_eq!(d, words[0].to_ne_bytes()[1..4]);
    }
}
