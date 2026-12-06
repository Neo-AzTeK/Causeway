//! Page-level residency between system memory and video memory for driver
//! page pools (`VICTORY_PAGES=1`, `docs/TODO/radv-unified-memory.md` step 4).
//!
//! When enabled on a driver with `moves_pages`, title pools are allocated as
//! paged pools (`Driver::paged`) rather than pinned `memory_of` allocations.
//! A background thread (`govern`) promotes hot GPU-used pages to video memory
//! within `card_room` and live VRAM pressure (`crate::vram::room`), and demotes
//! cold, pressed, or CPU-read pages back to system memory so runs stay under
//! VRAM/GTT budgets without driver eviction stalls.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use super::SPACE;
use super::driver::driver;
use crate::caps::AdapterInfo;

const K64: usize = 64 << 10;
const PAGES: usize = SPACE.1 >> 16;
const MOST_POOLS: usize = 255;

const TICK: Duration = Duration::from_millis(200);
const WAVE_TICKS: u64 = 4; // 800 ms between placement passes
const MOST_PAGES: usize = 256; // 16 MiB per pass
const RUN_LIMIT: usize = 16; // max contiguous pages per `place` call
const WHOLE: usize = 64 << 20; // skip whole-heap heat marks >= 64 MiB
const READ_THRESHOLD: usize = 4096;

const WARM_HITS: u8 = 2;
const COLD_AGE: u8 = 150;
const NEVER_SETTLED_TICKS: u64 = 600;
const BUSY_PAGES: usize = 512;
const PROBATION_TICKS: u8 = 10;
const PROMOTE_COOLDOWN_TICKS: u64 = 15; // 3 s after VRAM pressure demotion

const FLAG_ON_CARD: u8 = 1;
const FLAG_TOUCHED: u8 = 2;
const FLAG_STRIKES: u8 = 0xf0;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE_VRAM: AtomicU64 = AtomicU64::new(0);
static BUSY_TICKS: AtomicU64 = AtomicU64::new(0);
static LAST_DEMOTE_TICK: AtomicU64 = AtomicU64::new(0);

static POOLS: RwLock<Vec<Option<Arc<Paged>>>> = RwLock::new(Vec::new());
static FORWARD: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];
static HEAT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static CARD_PAGES: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];

static STAT_UP: AtomicU64 = AtomicU64::new(0);
static STAT_DOWN_COLD: AtomicU64 = AtomicU64::new(0);
static STAT_DOWN_ROOM: AtomicU64 = AtomicU64::new(0);
static STAT_DOWN_TOUCHED: AtomicU64 = AtomicU64::new(0);
static STAT_MOVE_US: AtomicU64 = AtomicU64::new(0);
static STAT_NOT_PLACED: AtomicU64 = AtomicU64::new(0);

/// Whether paged pool residency is enabled: on automatically when the active
/// driver reports `moves_pages` (unless `VICTORY_PAGES=0`), or forced with
/// `VICTORY_PAGES=1`.
pub(crate) fn enabled() -> bool {
    static ENV: OnceLock<Option<bool>> = OnceLock::new();
    match *ENV.get_or_init(|| match std::env::var("VICTORY_PAGES").ok().as_deref() {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }) {
        Some(v) => v,
        None => super::title::moves_pages(),
    }
}

fn wave_ticks() -> u64 {
    static VAL: OnceLock<u64> = OnceLock::new();
    *VAL.get_or_init(|| {
        std::env::var("VICTORY_PAGE_PASS_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(WAVE_TICKS, |ms| (ms / TICK.as_millis() as u64).clamp(1, 25))
    })
}

fn max_pages_per_pass() -> usize {
    static VAL: OnceLock<usize> = OnceLock::new();
    *VAL.get_or_init(|| {
        std::env::var("VICTORY_PAGE_MOVE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(MOST_PAGES, |mb| ((mb.clamp(1, 1024) << 20) / K64 as u64) as usize)
    })
}

struct Paged {
    window: usize,
    bytes: u64,
    opened_tick: u64,
    combined: bool,
    age: Box<[AtomicU8]>,
    hits: Box<[AtomicU8]>,
    flags: Box<[AtomicU8]>,
    quiet: Box<[AtomicU8]>,
    view: Box<[AtomicU32]>,
}

impl Paged {
    fn pages(&self) -> usize {
        self.flags.len()
    }

    fn page_bytes(&self, index: usize) -> u64 {
        (self.bytes - (index * K64) as u64).min(K64 as u64)
    }
}

fn pool(id: usize) -> Option<Arc<Paged>> {
    POOLS.read().unwrap_or_else(|e| e.into_inner()).get(id).cloned().flatten()
}

fn forward(page: usize) -> Option<(usize, usize)> {
    match FORWARD.get(page)?.load(Ordering::Acquire) {
        0 => None,
        word => Some(((word >> 24) as usize - 1, (word & 0xff_ffff) as usize)),
    }
}

fn set_card_bit(at: usize, len: usize, on: bool) {
    if len == 0 || at >= SPACE.1 {
        return;
    }
    let first = at >> 16;
    let last = (at.saturating_add(len).min(SPACE.1) - 1) >> 16;
    for (word, card) in CARD_PAGES.iter().enumerate().take(last / 64 + 1).skip(first / 64) {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if on {
            card.fetch_or(mask, Ordering::Release);
        } else {
            card.fetch_and(!mask, Ordering::Release);
        }
    }
}

/// Whether any 64 KiB page overlapping `[at, at + len)` is currently in video
/// memory in a paged pool.
pub(crate) fn any_on_card(at: usize, len: usize) -> bool {
    if len == 0 || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let first = at >> 16;
    let last = (at.saturating_add(len).min(SPACE.1) - 1) >> 16;
    for (word, card) in CARD_PAGES.iter().enumerate().take(last / 64 + 1).skip(first / 64) {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if card.load(Ordering::Acquire) & mask != 0 {
            return true;
        }
    }
    false
}

/// Registers a newly opened driver page pool, returning its residency ID.
pub(super) fn opened(window: usize, bytes: u64, card: bool, combined: bool) -> Option<usize> {
    let pages = bytes.div_ceil(K64 as u64) as usize;
    if pages > 0xff_ffff {
        return None;
    }
    let zero_u8 = |n: usize| (0..n).map(|_| AtomicU8::new(0)).collect::<Box<[AtomicU8]>>();
    let paged = Arc::new(Paged {
        window,
        bytes,
        opened_tick: BUSY_TICKS.load(Ordering::Relaxed),
        combined,
        age: (0..pages).map(|_| AtomicU8::new(u8::MAX)).collect(),
        hits: zero_u8(pages),
        flags: (0..pages).map(|_| AtomicU8::new(if card { FLAG_ON_CARD } else { 0 })).collect(),
        quiet: zero_u8(pages),
        view: (0..pages).map(|_| AtomicU32::new(0)).collect(),
    });
    if card {
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
    }
    let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
    let id = if let Some(slot) = pools.iter().position(Option::is_none) {
        slot
    } else if pools.len() < MOST_POOLS {
        pools.push(None);
        pools.len() - 1
    } else {
        if card {
            LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
        }
        return None;
    };
    pools[id] = Some(paged);
    drop(pools);

    if !ACTIVE.swap(true, Ordering::AcqRel) {
        let spawned = std::thread::Builder::new().name("page residency".into()).spawn(govern);
        if spawned.is_err() {
            ACTIVE.store(false, Ordering::Release);
        }
    }
    Some(id)
}

/// Unregisters a dropped page pool.
pub(super) fn closed(id: usize) {
    let Some(paged) = POOLS.write().unwrap_or_else(|e| e.into_inner()).get_mut(id).and_then(Option::take) else {
        return;
    };
    let on_card_bytes: u64 = (0..paged.pages())
        .filter(|&i| paged.flags[i].load(Ordering::Acquire) & FLAG_ON_CARD != 0)
        .map(|i| paged.page_bytes(i))
        .sum();
    if on_card_bytes != 0 {
        LIVE_VRAM.fetch_sub(on_card_bytes, Ordering::Relaxed);
    }
}

/// Records that `[at, at + len)` shows `[offset, offset + len)` of pool `id`.
pub(super) fn shown(id: usize, offset: u64, len: usize, at: usize) {
    let Some(paged) = pool(id) else { return };
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if index >= paged.pages() || page >= PAGES {
            break;
        }
        FORWARD[page].store(((id as u32 + 1) << 24) | index as u32, Ordering::Release);
        paged.view[index].store(page as u32, Ordering::Release);
        if paged.flags[index].load(Ordering::Acquire) & FLAG_ON_CARD != 0 {
            set_card_bit(page << 16, K64, true);
        }
    }
}

/// Records that `[at, at + len)` is no longer shown.
pub(super) fn hidden(at: usize, len: usize) {
    for k in 0..len.div_ceil(K64) {
        let page = (at >> 16) + k;
        if page >= PAGES {
            break;
        }
        let word = FORWARD[page].swap(0, Ordering::AcqRel);
        if word != 0 {
            let id = (word >> 24) as usize - 1;
            let index = (word & 0xff_ffff) as usize;
            if let Some(paged) = pool(id).filter(|p| index < p.pages()) {
                let _ = paged.view[index].compare_exchange(page as u32, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }
    set_card_bit(at, len, false);
}

/// Marks `[at, at + len)` as recently used by the GPU.
pub(crate) fn heat(at: usize, len: usize) {
    if len == 0 || len >= WHOLE || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let first = at >> 16;
    let last = (at.saturating_add(len).min(SPACE.1) - 1) >> 16;
    for (word, heat) in HEAT.iter().enumerate().take(last / 64 + 1).skip(first / 64) {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if heat.load(Ordering::Relaxed) & mask != mask {
            heat.fetch_or(mask, Ordering::Relaxed);
        }
    }
}

/// Marks card-resident pages read by the CPU through the BAR so the next pass
/// demotes them to system memory and puts them on probation.
pub(crate) fn read_through(at: usize, len: usize) {
    if len < READ_THRESHOLD || !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let mut held: Option<(usize, Arc<Paged>)> = None;
    for page in at >> 16..end.div_ceil(K64) {
        let Some((id, index)) = forward(page) else { continue };
        if held.as_ref().is_none_or(|(of, _)| *of != id) {
            held = pool(id).map(|p| (id, p));
        }
        let Some((_, paged)) = held.as_ref().filter(|(_, p)| index < p.pages()) else { continue };
        if paged.flags[index].load(Ordering::Relaxed) & (FLAG_ON_CARD | FLAG_TOUCHED) == FLAG_ON_CARD {
            paged.flags[index].fetch_or(FLAG_TOUCHED, Ordering::AcqRel);
        }
    }
}

fn strike(paged: &Paged, index: usize) {
    let flags = paged.flags[index].load(Ordering::Acquire);
    let strikes = ((flags & FLAG_STRIKES) >> 4).saturating_add(1).min(15);
    paged.flags[index].store((flags & !(FLAG_TOUCHED | FLAG_STRIKES)) | (strikes << 4), Ordering::Release);
    paged.quiet[index].store((u32::from(PROBATION_TICKS) << strikes.min(5)).min(255) as u8, Ordering::Release);
}

#[derive(Clone, Copy)]
struct Move {
    id: usize,
    index: usize,
    weight: u8,
}

fn coalesce_runs(mut moves: Vec<Move>, limit: usize) -> Vec<(usize, usize, usize)> {
    moves.sort_unstable_by_key(|m| std::cmp::Reverse(m.weight));
    moves.truncate(limit);
    moves.sort_unstable_by_key(|m| (m.id, m.index));
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for m in moves {
        match runs.last_mut() {
            Some((id, first, n)) if *id == m.id && *first + *n == m.index && *n < RUN_LIMIT => *n += 1,
            _ => runs.push((m.id, m.index, 1)),
        }
    }
    runs
}

fn mark_placed(paged: &Paged, index: usize, card: bool) {
    let was = if card {
        paged.flags[index].fetch_or(FLAG_ON_CARD, Ordering::AcqRel)
    } else {
        paged.flags[index].fetch_and(!FLAG_ON_CARD, Ordering::AcqRel)
    };
    if (was & FLAG_ON_CARD != 0) == card {
        return;
    }
    let bytes = paged.page_bytes(index);
    if card {
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
    } else {
        LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
    }
    let view_page = paged.view[index].load(Ordering::Acquire) as usize;
    if view_page != 0 {
        set_card_bit(view_page << 16, K64, card);
    }
}

fn place_run(paged: &Paged, first: usize, n: usize, card: bool) -> bool {
    let Some(d) = driver(&AdapterInfo::default()) else { return false };
    let len = (n * K64).min((paged.bytes - (first * K64) as u64) as usize);
    let started = Instant::now();
    let ok = d.place(paged.window, (first * K64) as u64, len, card, false);
    STAT_MOVE_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    if !ok {
        STAT_NOT_PLACED.fetch_add(n as u64, Ordering::Relaxed);
        return false;
    }
    for index in first..first + n {
        mark_placed(paged, index, card);
    }
    true
}

fn govern() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: current thread handle is valid.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut ticks = 0u64;
    loop {
        std::thread::sleep(TICK);
        ticks += 1;
        tick(ticks);
    }
}

fn tick(ticks: u64) {
    let pools: Vec<(usize, Arc<Paged>)> = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .enumerate()
        .filter_map(|(id, p)| Some((id, p.clone()?)))
        .collect();
    if pools.is_empty() {
        return;
    }

    let mut warm: Vec<(&Arc<Paged>, usize)> = Vec::new();
    for (w, word) in HEAT.iter().enumerate() {
        if word.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let mut bits = word.swap(0, Ordering::Relaxed);
        while bits != 0 {
            let page = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let Some((id, index)) = forward(page) else { continue };
            if let Some((_, paged)) = pools.iter().find(|(i, p)| *i == id && index < p.pages()) {
                warm.push((paged, index));
            }
        }
    }

    if warm.len() >= BUSY_PAGES {
        let busy = BUSY_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        for (_, paged) in &pools {
            for age in paged.age.iter() {
                let a = age.load(Ordering::Relaxed);
                if a < u8::MAX - 1 {
                    age.store(a + 1, Ordering::Relaxed);
                }
            }
            if busy.is_multiple_of(32) {
                for hits in paged.hits.iter() {
                    let h = hits.load(Ordering::Relaxed);
                    if h != 0 {
                        hits.store(h / 2, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    for (paged, index) in warm {
        paged.age[index].store(0, Ordering::Relaxed);
        let h = paged.hits[index].load(Ordering::Relaxed);
        paged.hits[index].store(h.saturating_add(1), Ordering::Relaxed);
    }

    let Some(d) = driver(&AdapterInfo::default()) else { return };
    let Some((_, room)) = d.vram else { return };
    let Some((total, used)) = d.usage() else { return };
    let free = total.saturating_sub(used);
    let live = LIVE_VRAM.load(Ordering::Relaxed);
    let gov = crate::vram::pressure();
    // Keep at least 1/8 of the host-visible GPU heap free AND obey the dual-pool
    // governor so demoting VRAM pages into system memory never exhausts GTT/RAM.
    let gtt_floor = (total / 8).max(256 << 20);
    let gtt_safe = free >= gtt_floor && gov.demote_vram_to_ram_ok;
    let demote_pressed = gtt_safe && (!crate::vram::room() || live > room);
    if demote_pressed {
        LAST_DEMOTE_TICK.store(ticks, Ordering::Relaxed);
    }
    let cooled = ticks.saturating_sub(LAST_DEMOTE_TICK.load(Ordering::Relaxed)) >= PROMOTE_COOLDOWN_TICKS;
    let promote_ok = cooled && crate::vram::room() && live < room.saturating_sub(128 << 20) && free >= gtt_floor;
    if !ticks.is_multiple_of(wave_ticks()) && !demote_pressed {
        return;
    }

    let (mut up, mut cold, mut on_card, mut reached): (Vec<Move>, Vec<Move>, Vec<Move>, Vec<Move>) = Default::default();
    let busy_now = BUSY_TICKS.load(Ordering::Relaxed);
    for (id, paged) in &pools {
        let settled = busy_now.saturating_sub(paged.opened_tick) >= NEVER_SETTLED_TICKS;
        for index in 0..paged.pages() {
            let flags = paged.flags[index].load(Ordering::Relaxed);
            let age = paged.age[index].load(Ordering::Relaxed);
            if flags & FLAG_ON_CARD != 0 {
                let m = Move { id: *id, index, weight: age };
                if flags & FLAG_TOUCHED != 0 {
                    reached.push(m);
                } else if (age >= COLD_AGE && age != u8::MAX) || (age == u8::MAX && settled && !paged.combined) {
                    cold.push(m);
                } else if demote_pressed {
                    on_card.push(m);
                }
                continue;
            }
            let hits = paged.hits[index].load(Ordering::Relaxed);
            if age > 1 || hits < WARM_HITS {
                continue;
            }
            let quiet = paged.quiet[index].load(Ordering::Relaxed);
            if quiet != 0 {
                paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                continue;
            }
            up.push(Move { id: *id, index, weight: hits.saturating_sub(age) });
        }
    }

    let budget = max_pages_per_pass();
    let mut moved_any = false;
    let by_id = |id: usize| pools.iter().find(|(i, _)| *i == id).map(|(_, p)| p);

    for (id, first, n) in coalesce_runs(reached, budget) {
        if let Some(paged) = by_id(id)
            && place_run(paged, first, n, false)
        {
            moved_any = true;
            for idx in first..first + n {
                strike(paged, idx);
            }
            STAT_DOWN_TOUCHED.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    let mut down_budget = if demote_pressed { budget.max(4096) } else { budget };
    for (id, first, n) in coalesce_runs(cold, down_budget) {
        if let Some(paged) = by_id(id)
            && place_run(paged, first, n, false)
        {
            moved_any = true;
            down_budget = down_budget.saturating_sub(n);
            STAT_DOWN_COLD.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    if demote_pressed && down_budget > 0 {
        for (id, first, n) in coalesce_runs(on_card, down_budget) {
            if let Some(paged) = by_id(id)
                && place_run(paged, first, n, false)
            {
                moved_any = true;
                down_budget = down_budget.saturating_sub(n);
                for idx in first..first + n {
                    strike(paged, idx);
                }
                STAT_DOWN_ROOM.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }

    if promote_ok {
        let mut live_now = LIVE_VRAM.load(Ordering::Relaxed);
        for (id, first, n) in coalesce_runs(up, budget) {
            let add = (n * K64) as u64;
            if live_now.saturating_add(add) > room {
                break;
            }
            if let Some(paged) = by_id(id)
                && place_run(paged, first, n, true)
            {
                moved_any = true;
                live_now = live_now.saturating_add(add);
                STAT_UP.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }

    if moved_any {
        let started = Instant::now();
        d.place(0, 0, 0, false, false);
        STAT_MOVE_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    if ticks.is_multiple_of(25) {
        let up_n = STAT_UP.swap(0, Ordering::Relaxed);
        let cold_n = STAT_DOWN_COLD.swap(0, Ordering::Relaxed);
        let room_n = STAT_DOWN_ROOM.swap(0, Ordering::Relaxed);
        let touch_n = STAT_DOWN_TOUCHED.swap(0, Ordering::Relaxed);
        let us = STAT_MOVE_US.swap(0, Ordering::Relaxed);
        let live_mb = LIVE_VRAM.load(Ordering::Relaxed) >> 20;
        if live_mb > 0 || up_n + cold_n + room_n + touch_n > 0 {
            tracing::info!(
                live_mb,
                room_mb = room >> 20,
                free_mb = free >> 20,
                up = up_n,
                down_cold = cold_n,
                down_room = room_n,
                down_touched = touch_n,
                move_ms = us / 1000,
                "residency"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesce_runs_picks_heaviest_and_splits_at_run_limit() {
        let moves = (0..20)
            .map(|i| Move { id: 1, index: i, weight: (i as u8) + 1 })
            .chain(std::iter::once(Move { id: 0, index: 5, weight: 100 }))
            .collect();
        let runs = coalesce_runs(moves, 18);
        assert_eq!(runs[0], (0, 5, 1));
        assert_eq!(runs[1], (1, 3, 16));
        assert_eq!(runs[2], (1, 19, 1));
    }

    #[test]
    fn card_bitset_tracks_page_ranges() {
        let base = SPACE.0 + (10 << 20);
        assert!(!any_on_card(base, 2 * K64));
        ACTIVE.store(true, Ordering::Release);
        set_card_bit(base, 2 * K64, true);
        assert!(any_on_card(base + 128, 64));
        assert!(!any_on_card(base + 2 * K64, K64));
        set_card_bit(base, K64, false);
        assert!(!any_on_card(base, K64));
        assert!(any_on_card(base + K64, K64));
        set_card_bit(base + K64, K64, false);
    }
}
