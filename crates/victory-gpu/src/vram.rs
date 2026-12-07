//! Video memory follows the adapter's own budget.
//!
//! The title assumes a console's unified memory; a PC card has 2-24 GB and
//! the OS gives a process part of it (`IDXGIAdapter3::QueryVideoMemoryInfo`,
//! local segment: on an integrated GPU that is the shared memory it may use).
//! [`decide`] is a pure function of (budget, usage): past [`START_PCT`] of the
//! budget, host textures no list reached for a while are lowered to the
//! lowest residency priority (over the budget, the memory manager moves
//! them out first; they stay resident, as heap-indexing shaders may reach
//! them), longer-idle first, until usage is back to [`TARGET_PCT`] (see
//! [`counted`]); lowered ones no heap slot holds are evicted once idle for
//! [`EVICT_IDLE_MS`] (`resource::lower_idle`); the closer to the budget, the
//! shorter the idle time that qualifies. No size is fixed: every figure is a
//! share of the budget. [`resolve`] picks the (budget, usage) pair: the
//! query's, or when it fails the `MemoryPlan` budget (`caps::memory_plan`: the
//! probe's figure, else dedicated or half the shared memory by UMA, else a
//! fixed guess) against the bytes the host made resident. This module asks the
//! adapter for no capability: only the live usage, which `Caps` leaves out.
//!
//! Lowering runs under the submission lock, before the lists run
//! (`resource::make_resident`). A lowered texture is raised again the next
//! time anything hands it to the GPU (`resource::residency`).

use crate::caps::MemoryPlan;

/// Usage, in percent of the budget, from which idle textures are lowered.
pub(crate) const START_PCT: u64 = 75;
/// Usage, in percent of the budget, lowering frees down to (below
/// [`START_PCT`]: it does not start again at once).
pub(crate) const TARGET_PCT: u64 = 70;
/// Usage from which idle time stops mattering much ([`IDLE_HIGH_MS`]).
pub(crate) const HIGH_PCT: u64 = 85;
/// Share of the budget that what is resident, less textures lowering took
/// down, stays under while textures shaders were seen reading are made
/// ([`has_room_for_read`]): past [`START_PCT`], where lowering starts.
pub(crate) const READ_PCT: u64 = 90;
const _: () = assert!(START_PCT < HIGH_PCT && HIGH_PCT < READ_PCT && READ_PCT < 100);
/// Share of the budget that what is resident, less textures lowering took
/// down, stays under with a new buffer copy shaders use in video memory
/// ([`has_room_for_copy`]): past [`START_PCT`], so that idle textures are
/// lowered (and moved out past the budget) before copies fall to system
/// memory; under [`READ_PCT`], so textures shaders read keep room.
pub(crate) const COPY_PCT: u64 = 85;
const _: () = assert!(START_PCT < COPY_PCT && COPY_PCT < READ_PCT);
/// Usage from which only textures touched this very submission stay.
pub(crate) const CRITICAL_PCT: u64 = 95;
/// Idle time that qualifies a texture below [`HIGH_PCT`].
pub(crate) const IDLE_MS: u64 = 2000;
/// Idle time that qualifies one from [`HIGH_PCT`] on.
pub(crate) const IDLE_HIGH_MS: u64 = 250;
/// Idle time from [`CRITICAL_PCT`] on (a texture a list touched in the last
/// 50 ms stays: it may be in the list about to run).
pub(crate) const IDLE_CRITICAL_MS: u64 = 50;
/// Idle time from which a lowered texture no heap slot holds is evicted
/// (`resource::lower_idle`): longer than a world frame takes (seconds on
/// slow hosts), so that a texture each frame uses stays.
pub(crate) const EVICT_IDLE_MS: u64 = 10_000;
/// Time between samples of the budget.
pub(crate) const SAMPLE_MS: u64 = 250;
/// Time between log lines of budget and usage.
pub(crate) const LOG_MS: u64 = 1000;

/// Dual-pool live memory pressure across local VRAM, non-local GTT/shared GPU
/// memory, and host system RAM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Pressure {
    pub(crate) local_pct: u64,
    pub(crate) non_local_pct: u64,
    pub(crate) host_ram_low: bool,
    /// Unmap cold sparse texture tiles (`UpdateTileMappings(NULL)`).
    pub(crate) shed_sparse_tiles: bool,
    /// Skip allocating top mip level (mip 0) on new streamed textures under high VRAM pressure.
    pub(crate) clamp_mip0: bool,
    /// Whether demoting VRAM pages into system/GTT memory is safe right now.
    pub(crate) demote_vram_to_ram_ok: bool,
    /// Discard clean `DiskLazy` host RAM pages back to disk.
    pub(crate) discard_disk_lazy: bool,
}

/// Non-local GTT usage percent above which VRAM->RAM demotion pauses and clean
/// `DiskLazy` pages are discarded back to disk.
pub(crate) const NON_LOCAL_HIGH_PCT: u64 = 80;

/// Pure dual-pool governor decision from local VRAM, non-local GTT, and host RAM.
pub(crate) fn governor_decide(
    local_budget: u64,
    local_usage: u64,
    non_local_budget: u64,
    non_local_usage: u64,
    host_avail_ram: u64,
    host_total_ram: u64,
) -> Pressure {
    let local_pct = if local_budget > 0 { percent(local_budget, local_usage) } else { 0 };
    let non_local_pct = if non_local_budget > 0 { percent(non_local_budget, non_local_usage) } else { 0 };
    let host_ram_low = host_total_ram > 0 && host_avail_ram < host_total_ram / 8;
    let non_local_tight = non_local_pct >= NON_LOCAL_HIGH_PCT;
    Pressure {
        local_pct,
        non_local_pct,
        host_ram_low,
        shed_sparse_tiles: local_pct >= HIGH_PCT,
        clamp_mip0: local_pct >= READ_PCT,
        demote_vram_to_ram_ok: !non_local_tight && !host_ram_low,
        discard_disk_lazy: non_local_tight || host_ram_low,
    }
}

/// What to lower.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Decision {
    /// Bytes to free (0: nothing is lowered).
    pub(crate) free: u64,
    /// Only textures no list reached for this long qualify.
    pub(crate) idle_ms: u64,
}

/// Percent of `budget` that `usage` is (a zero budget is full).
fn percent(budget: u64, usage: u64) -> u64 {
    if budget == 0 {
        return u64::MAX;
    }
    (u128::from(usage) * 100 / u128::from(budget)).min(u128::from(u64::MAX)) as u64
}

/// What to lower at `usage` bytes of a `budget`.
pub(crate) fn decide(budget: u64, usage: u64) -> Decision {
    let pct = percent(budget, usage);
    if pct < START_PCT {
        return Decision { free: 0, idle_ms: IDLE_MS };
    }
    let target = (u128::from(budget) * u128::from(TARGET_PCT) / 100) as u64;
    let idle_ms = match pct {
        p if p >= CRITICAL_PCT => IDLE_CRITICAL_MS,
        p if p >= HIGH_PCT => IDLE_HIGH_MS,
        _ => IDLE_MS,
    };
    Decision { free: usage.saturating_sub(target), idle_ms }
}

/// The usage to decide on: the adapter's local-segment `usage` as the query
/// gives it (`queried`: textures the memory manager moved out are not in
/// it), else the host's resident bytes less the `lowest` of them already at
/// the lowest priority, which the policy has given back.
pub(crate) fn counted(queried: bool, usage: u64, lowest: u64) -> u64 {
    if queried { usage } else { usage.saturating_sub(lowest) }
}

/// The (budget, usage) to decide on: the query's `(budget, current usage)`,
/// else (the plan's budget, bytes `own` the host made resident). A query that
/// reports no budget counts as failed.
pub(crate) fn resolve(query: Option<(u64, u64)>, plan: MemoryPlan, own: u64) -> (u64, u64) {
    match query {
        Some((budget, usage)) if budget > 0 => (budget, usage),
        _ => (plan.budget, own),
    }
}

/// Whether host textures may be made ahead of any list's use (the texture
/// queue of `descriptor::host`): usage under [`START_PCT`] of the budget, so
/// that making them never starts lowering (which would take back what was
/// just made, and textures shaders read by index are not stamped by lists).
pub(crate) fn has_room(budget: u64, usage: u64) -> bool {
    percent(budget, usage) < START_PCT
}

/// Whether a texture shaders were seen reading (read marks) may be made:
/// at `usage` bytes of a `budget`, `own` of them host textures resident,
/// `lowered` of those lowering took down from the normal priority with
/// nothing asking for them since (`crate::resource`: list-only textures no
/// list reached for a while). What is resident less the lowered bytes stays
/// under [`READ_PCT`] of the budget: textures views hold, read ones
/// included, and those lists use now fit in that share, and only lowered
/// ones, evicted once idle long enough (`crate::resource`), may take usage
/// past the budget, by no more than they take, while a read slot left null
/// is a wrong frame. A line on `usage` alone, or on the budget, would let
/// lowered textures hold read slots null (the memory manager trims the
/// budget mid-run). Lowered bytes moved out already are not in a queried
/// `usage`, so it is never counted below the host textures resident less
/// the lowered ones: every texture made here counts, and the line closes.
/// Read slots may go past [`START_PCT`]: they are few against the unread
/// ones, which wait for [`has_room`].
// shortcut: lowered bytes moved out (the memory manager does so past the
// budget) and not used since still count as lowered, so the adapter's other
// memory may then take the non-lowered share past the line by that much.
pub(crate) fn has_room_for_read(budget: u64, usage: u64, own: u64, lowered: u64) -> bool {
    let held = usage.saturating_sub(lowered).max(own.saturating_sub(lowered));
    percent(budget, held) < READ_PCT
}

/// Whether a buffer copy of `size` bytes may be placed in video memory
/// (`crate::upload`, `crate::vramcopy`), with the figures of [`has_room_for_read`]: what is
/// resident less the lowered bytes, with the copy, stays under
/// [`COPY_PCT`]. Copies are not lowered: once made they count until freed,
/// and a copy past the line goes to system memory (slower, never missing).
pub(crate) fn has_room_for_copy(budget: u64, usage: u64, own: u64, lowered: u64, size: u64) -> bool {
    let held = usage.saturating_sub(lowered).max(own.saturating_sub(lowered));
    percent(budget, held.saturating_add(size)) < COPY_PCT
}

/// Textures to lower: of `(key, idle_ms, bytes)`, those idle for at least
/// `decision.idle_ms`, longest idle first, until `decision.free` bytes are
/// freed (the one that crosses the line included). Keys, in that order.
pub(crate) fn pick<K: Copy>(decision: Decision, candidates: &[(K, u64, u64)]) -> Vec<K> {
    if decision.free == 0 {
        return Vec::new();
    }
    let mut idle: Vec<_> = candidates.iter().filter(|c| c.1 >= decision.idle_ms).collect();
    idle.sort_by_key(|c| std::cmp::Reverse(c.1));
    let mut freed = 0u64;
    let mut out = Vec::new();
    for c in idle {
        if freed >= decision.free {
            break;
        }
        freed = freed.saturating_add(c.2);
        out.push(c.0);
    }
    out
}

#[cfg(windows)]
pub(crate) use host::{clamp_mip0, init, pressure, room, room_for_copy, room_for_read, tick};

#[cfg(windows)]
mod host {
    use super::*;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;
    use windows::Win32::Graphics::Dxgi::{
        DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
    };

    struct Monitor {
        adapter: Option<IDXGIAdapter3>,
        plan: MemoryPlan,
        state: Mutex<State>,
    }

    struct State {
        sampled: Option<Instant>,
        logged: Option<Instant>,
    }

    static MONITOR: OnceLock<Monitor> = OnceLock::new();

    /// The host's adapter for live usage (`None`: the query is not
    /// available) and the caps the budget plan comes from.
    pub(crate) fn init(adapter: Option<IDXGIAdapter3>, caps: &crate::caps::Caps) {
        let plan = crate::caps::memory_plan(caps);
        tracing::info!("video memory plan: {} MB ({:?})", plan.budget >> 20, plan.source);
        let _ = MONITOR.set(Monitor { adapter, plan, state: Mutex::new(State { sampled: None, logged: None }) });
    }

    /// Local-segment (budget, usage) of the adapter, if it answers.
    fn query(adapter: &IDXGIAdapter3) -> Option<(u64, u64)> {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: a live adapter and an out structure.
        unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }
            .ok()
            .map(|()| (info.Budget, info.CurrentUsage))
    }

    /// Non-local (GTT / shared system memory) (budget, usage) of the adapter.
    fn query_non_local(adapter: &IDXGIAdapter3) -> Option<(u64, u64)> {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: a live adapter and an out structure.
        unsafe { adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut info) }
            .ok()
            .map(|()| (info.Budget, info.CurrentUsage))
    }

    /// Host physical memory `(available, total)` via `GlobalMemoryStatusEx`.
    fn query_host_ram() -> (u64, u64) {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut s = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: properly sized out struct.
        if unsafe { GlobalMemoryStatusEx(&mut s) } != 0 {
            (s.ullAvailPhys, s.ullTotalPhys)
        } else {
            (0, 0)
        }
    }

    /// Live dual-pool memory pressure across VRAM, GTT/non-local, and host RAM.
    pub(crate) fn pressure() -> Pressure {
        let Some(monitor) = MONITOR.get() else {
            return Pressure { demote_vram_to_ram_ok: true, ..Pressure::default() };
        };
        let asked = monitor.adapter.as_ref().and_then(query);
        let (local_budget, local_usage) = resolve(asked, monitor.plan, crate::resource::resident_bytes());
        let (nl_budget, nl_usage) = monitor.adapter.as_ref().and_then(query_non_local).unwrap_or((0, 0));
        let (host_avail, host_total) = query_host_ram();
        governor_decide(local_budget, local_usage, nl_budget, nl_usage, host_avail, host_total)
    }

    /// Whether new streamed textures should clamp mip 0 under high VRAM pressure.
    pub(crate) fn clamp_mip0() -> bool {
        pressure().clamp_mip0
    }

    /// [`has_room`] now, from the adapter's live figures (else the plan's
    /// budget against the host textures resident). Before [`init`] (tests
    /// without a device): room.
    pub(crate) fn room() -> bool {
        let Some(monitor) = MONITOR.get() else {
            return true;
        };
        let asked = monitor.adapter.as_ref().and_then(query);
        let (budget, usage) = resolve(asked, monitor.plan, crate::resource::resident_bytes());
        has_room(budget, usage)
    }

    /// [`has_room_for_read`] now, from the same figures as [`room`] and the
    /// host textures lowered.
    pub(crate) fn room_for_read() -> bool {
        let Some(monitor) = MONITOR.get() else {
            return true;
        };
        let asked = monitor.adapter.as_ref().and_then(query);
        let own = crate::resource::resident_bytes();
        let (budget, usage) = resolve(asked, monitor.plan, own);
        has_room_for_read(budget, usage, own, crate::resource::lowered_bytes())
    }

    /// [`has_room_for_copy`] now for `size` bytes, from the same figures
    /// as [`room_for_read`].
    pub(crate) fn room_for_copy(size: u64) -> bool {
        let Some(monitor) = MONITOR.get() else {
            return true;
        };
        let asked = monitor.adapter.as_ref().and_then(query);
        let own = crate::resource::resident_bytes();
        let (budget, usage) = resolve(asked, monitor.plan, own);
        has_room_for_copy(budget, usage, own, crate::resource::lowered_bytes(), size)
    }

    /// At most every [`SAMPLE_MS`]: samples budget and usage, logs them at
    /// most every [`LOG_MS`], and returns what to lower given `own` bytes
    /// of host textures resident, `lowest` of them at the lowest priority
    /// already ([`counted`]), `lowered` of those by lowering (logged).
    /// `None` between samples.
    pub(crate) fn tick(own: u64, lowest: u64, lowered: u64) -> Option<Decision> {
        let monitor = MONITOR.get()?;
        let now = Instant::now();
        let mut state = monitor.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sampled.is_some_and(|t| now.duration_since(t).as_millis() < u128::from(SAMPLE_MS)) {
            return None;
        }
        state.sampled = Some(now);
        let asked = monitor.adapter.as_ref().and_then(query);
        let (budget, usage) = resolve(asked, monitor.plan, own);
        let decision = decide(budget, counted(asked.is_some(), usage, lowest));
        if state.logged.is_none_or(|t| now.duration_since(t).as_millis() >= u128::from(LOG_MS)) {
            state.logged = Some(now);
            // System memory the driver holds for our GPU objects (upload
            // heaps, what it moved out of video memory): part of the
            // process's private memory that no owner of `crate::ledger` names.
            let system = monitor.adapter.as_ref().map_or(0, |a| {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                // SAFETY: a live adapter and an out structure.
                unsafe { a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut info) }
                    .map_or(0, |()| info.CurrentUsage)
            });
            tracing::info!(
                "video memory: {:.0} MB used of a {:.0} MB budget ({}), host textures resident {:.0} MB ({:.0} MB at the lowest priority, {:.0} MB of them lowered), lowering {:.0} MB; system memory the GPU uses {:.0} MB",
                usage as f64 / 1e6,
                budget as f64 / 1e6,
                if asked.is_some() { "DXGI" } else { "query failed: caps plan" },
                own as f64 / 1e6,
                lowest as f64 / 1e6,
                lowered as f64 / 1e6,
                decision.free as f64 / 1e6,
                system as f64 / 1e6,
            );
        }
        Some(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    /// Fake adapters: (dedicated, shared), budget the OS gives (about 90%
    /// of dedicated; half the shared memory for an integrated GPU).
    /// (Multiples of 100 bytes: shares in percent are exact.)
    const MATRIX: [(&str, u64); 5] = [
        ("integrated", GB / 100 * 100),
        ("2 GB", 2 * GB * 9 / 10 / 100 * 100),
        ("4 GB", 4 * GB * 9 / 10 / 100 * 100),
        ("8 GB", 8 * GB * 9 / 10 / 100 * 100),
        ("24 GB", 24 * GB * 9 / 10 / 100 * 100),
    ];

    #[test]
    fn read_textures_may_be_made_past_the_start_line_until_their_own() {
        for (name, budget) in MATRIX {
            let at = |pct: u64| budget / 100 * pct;
            assert!(!has_room(budget, at(START_PCT)), "{name}");
            assert!(has_room_for_read(budget, at(START_PCT), at(START_PCT), 0), "{name}");
            assert!(has_room_for_read(budget, at(READ_PCT - 1), at(50), 0), "{name}");
            assert!(!has_room_for_read(budget, at(READ_PCT), at(50), 0), "{name}");
        }
        assert!(!has_room_for_read(0, 0, 0, 0), "a zero budget is full");
    }

    #[test]
    fn copies_take_video_memory_past_the_start_line_but_leave_read_textures_room() {
        for (name, budget) in MATRIX {
            let at = |pct: u64| budget / 100 * pct;
            assert!(!has_room(budget, at(START_PCT)), "{name}");
            assert!(has_room_for_copy(budget, at(START_PCT), at(50), 0, at(COPY_PCT - START_PCT - 1)), "{name}");
            assert!(!has_room_for_copy(budget, at(START_PCT), at(50), 0, at(COPY_PCT - START_PCT)), "{name}: its own size counts");
            assert!(has_room_for_read(budget, at(COPY_PCT), at(50), 0), "{name}: read textures past the copies' line");
            // Lowered textures give way to copies, by no more than they take.
            assert!(has_room_for_copy(budget, at(95), at(60), at(20), 0), "{name}");
            assert!(!has_room_for_copy(budget, at(95), at(60), at(5), 0), "{name}: too little lowered");
            // Host textures alone held past the line: no room, whatever the query says.
            assert!(!has_room_for_copy(budget, at(10), at(COPY_PCT), 0, 0), "{name}");
        }
        assert!(!has_room_for_copy(0, 0, 0, 0, 0), "a zero budget is full");
    }

    #[test]
    fn lowered_textures_do_not_hold_back_read_ones_but_made_ones_count() {
        for (name, budget) in MATRIX {
            let at = |pct: u64| budget / 100 * pct;
            // A third of what is resident lowered: room past the line on usage.
            assert!(has_room_for_read(budget, at(READ_PCT), at(80), at(30)), "{name}");
            assert!(!has_room_for_read(budget, at(95), at(90), 0), "{name}: nothing lowered");
            assert!(has_room_for_read(budget, at(105), at(90), at(20)), "{name}: past the budget by less than the lowered");
            assert!(!has_room_for_read(budget, at(115), at(90), at(20)), "{name}: by more");
            // Read textures made count (they are not lowered): the line closes.
            let mut usage = at(80);
            let mut own = at(70);
            let lowered = at(20);
            while has_room_for_read(budget, usage, own, lowered) {
                usage += at(1);
                own += at(1);
                assert!(usage < at(200), "{name}: the line never closed");
            }
            assert!(usage - lowered >= at(READ_PCT), "{name}");
            // Lowered bytes moved out (not in the queried usage) do not open
            // it: what is resident is counted from the host's own textures.
            assert!(!has_room_for_read(budget, at(60), at(100), at(10)), "{name}: moved out");
        }
    }

    #[test]
    fn nothing_is_lowered_below_the_start_line() {
        for (name, budget) in MATRIX {
            let usage = budget * (START_PCT - 1) / 100;
            assert_eq!(decide(budget, usage).free, 0, "{name}");
            assert_eq!(decide(budget, 0).free, 0, "{name}");
        }
    }

    #[test]
    fn lowering_frees_down_to_the_target_share_of_each_budget() {
        for (name, budget) in MATRIX {
            for pct in [START_PCT, 80, HIGH_PCT, 90, CRITICAL_PCT, 100, 120] {
                let usage = budget * pct / 100;
                let d = decide(budget, usage);
                // What is left is the target share, whatever the card.
                let left = usage - d.free;
                assert_eq!(left, budget * TARGET_PCT / 100, "{name} at {pct}%");
            }
        }
    }

    #[test]
    fn idle_time_shrinks_as_usage_nears_the_budget() {
        for (name, budget) in MATRIX {
            let idle = |pct: u64| decide(budget, budget * pct / 100).idle_ms;
            assert_eq!(idle(START_PCT), IDLE_MS, "{name}");
            assert_eq!(idle(HIGH_PCT), IDLE_HIGH_MS, "{name}");
            assert_eq!(idle(CRITICAL_PCT), IDLE_CRITICAL_MS, "{name}");
            assert!(idle(START_PCT) > idle(HIGH_PCT) && idle(HIGH_PCT) > idle(CRITICAL_PCT), "{name}");
        }
    }

    #[test]
    fn the_policy_scales_with_the_budget_not_with_a_size() {
        // The same share of any budget gives the same share to free.
        let share = |budget: u64| decide(budget, budget * 90 / 100).free as f64 / budget as f64;
        for (_, budget) in MATRIX {
            assert!((share(budget) - 0.20).abs() < 1e-6);
        }
        // The same absolute usage is pressure on a small card only.
        assert_eq!(decide(24 * GB * 9 / 10, 2 * GB).free, 0);
        assert!(decide(2 * GB * 9 / 10, 2 * GB).free > 0);
    }

    #[test]
    fn a_zero_budget_lowers_what_it_can_without_overflow() {
        let d = decide(0, 100);
        assert_eq!(d.free, 100);
        assert_eq!(d.idle_ms, IDLE_CRITICAL_MS);
        assert_eq!(decide(u64::MAX, u64::MAX).idle_ms, IDLE_CRITICAL_MS);
        assert_eq!(decide(0, 0).free, 0);
    }

    #[test]
    fn a_failed_query_falls_back_to_the_plan_then_to_a_default() {
        use crate::caps::{BudgetSource, Caps, FALLBACK_BUDGET, MemoryCaps, memory_plan};
        let caps = |uma, budget, dedicated, shared| Caps {
            uma,
            memory: MemoryCaps { budget, dedicated, shared },
            ..Caps::unknown()
        };
        let own = 3 * GB;
        // Fake adapters: small VRAM, UMA with a tiny dedicated window,
        // large VRAM with a probe-time budget, discrete (the 2060 SUPER
        // class) with no budget, nothing known.
        let small = memory_plan(&caps(Some(false), None, 2 * GB, 16 * GB));
        let uma = memory_plan(&caps(Some(true), None, GB / 8, 16 * GB));
        let large = memory_plan(&caps(Some(false), Some(21 * GB), 24 * GB, 64 * GB));
        let discrete = memory_plan(&caps(Some(false), None, 8 * GB, 16 * GB));
        let nothing = memory_plan(&Caps::unknown());
        assert_eq!([small.budget, uma.budget, large.budget], [2 * GB, 8 * GB, 21 * GB]);
        // As the old adapter fallback: dedicated size on a discrete card.
        assert_eq!(discrete.budget, 8 * GB);
        assert_eq!((nothing.budget, nothing.source), (FALLBACK_BUDGET, BudgetSource::Fallback));
        for plan in [small, uma, large, discrete, nothing] {
            // The live query wins.
            assert_eq!(resolve(Some((7 * GB, 5 * GB)), plan, own), (7 * GB, 5 * GB));
            // Failed or empty: the plan's budget, the host's own bytes.
            assert_eq!(resolve(None, plan, own), (plan.budget, own));
            assert_eq!(resolve(Some((0, 5 * GB)), plan, own), (plan.budget, own));
        }
        // The policy still works on the fallback: 3 GB of 4 GB is pressure.
        let (budget, usage) = resolve(None, nothing, own);
        assert!(decide(budget, usage).free > 0);
        // Bytes already at the lowest priority count only without the query:
        // the adapter's usage leaves out what the memory manager moved out.
        assert_eq!(counted(false, usage, usage / 2), usage - usage / 2);
        assert_eq!(counted(true, usage, usage / 2), usage);
        assert_eq!(counted(false, 1, 2), 0);
        assert_eq!(decide(budget, 2 * GB).free, 0);
        // A small card is under pressure at the same own bytes, a large one not.
        assert!(decide(small.budget, own).free > 0);
        assert_eq!(decide(large.budget, own).free, 0);
    }

    #[test]
    fn the_longest_idle_go_first_until_enough_is_freed() {
        let d = Decision { free: 250, idle_ms: 100 };
        // (key, idle ms, bytes)
        let c = [(1, 500, 100), (2, 50, 1000), (3, 900, 100), (4, 300, 100), (5, 200, 100)];
        // 2 has not been idle long enough; 3, 1 and 4 free 300 >= 250.
        assert_eq!(pick(d, &c), [3, 1, 4]);
        assert!(pick(Decision { free: 0, idle_ms: 0 }, &c).is_empty());
        // Not enough idle ones: all of them go, no more.
        assert_eq!(pick(Decision { free: 10_000, idle_ms: 400 }, &c), [3, 1]);
    }

    #[test]
    fn dual_pool_governor_tracks_local_non_local_and_host_ram() {
        // Healthy: plenty of VRAM, GTT, and host RAM.
        let p = governor_decide(8 * GB, 4 * GB, 8 * GB, 3 * GB, 8 * GB, 16 * GB);
        assert!(!p.shed_sparse_tiles && !p.clamp_mip0 && p.demote_vram_to_ram_ok && !p.discard_disk_lazy);

        // Warm (78%): below HIGH_PCT (85%), keep growing the sparse pool without thrashing.
        let p = governor_decide(8 * GB, 6_400 * (1 << 20), 8 * GB, 3 * GB, 8 * GB, 16 * GB);
        assert!(!p.shed_sparse_tiles && !p.clamp_mip0 && p.demote_vram_to_ram_ok && !p.discard_disk_lazy);

        // VRAM high (87% >= HIGH_PCT, < READ_PCT): shed sparse tiles, keep mip 0, demotion still safe.
        let p = governor_decide(8 * GB, 7 * GB, 8 * GB, 3 * GB, 8 * GB, 16 * GB);
        assert!(p.shed_sparse_tiles && !p.clamp_mip0 && p.demote_vram_to_ram_ok && !p.discard_disk_lazy);

        // VRAM critical (92% >= READ_PCT) and GTT tight (87%): shed tiles, clamp mip 0, stop demoting, discard clean DiskLazy.
        let p = governor_decide(8 * GB, 7_500 * (1 << 20), 8 * GB, 7 * GB, 8 * GB, 16 * GB);
        assert!(p.shed_sparse_tiles && p.clamp_mip0 && !p.demote_vram_to_ram_ok && p.discard_disk_lazy);

        // Host RAM low (< 1/8 available): stop demoting VRAM->RAM and discard clean DiskLazy pages.
        let p = governor_decide(8 * GB, 4 * GB, 8 * GB, 2 * GB, GB, 16 * GB);
        assert!(p.host_ram_low && !p.demote_vram_to_ram_ok && p.discard_disk_lazy);
    }
}
